//! Fences. A console fence is a host fence: the title's signals reach it in queue order through
//! the queue's submit thread (`queue.rs`), so a value the title reads has passed on the host GPU.
//! Nothing moves a fence ahead of the host (CAPA-121).
//!
//! A fence's GPU address (`GetGpuAddressX`) is a word of memory the CPU reads, holding the fence's
//! completed value: titles spin on it and wait on it from lists. A thread of the Core's moves each
//! word when the host fence passes a value signalled on it, and a title's GPU write to the word
//! signals the host fence where the list reaches it (`commands.rs`). As on the console, the word is
//! taken from the title's allocator when the fence is made, as GPU-uncached graphics memory; words
//! of the Core's own when the allocator gives none.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::{D3D12_FENCE_FLAG_NONE, ID3D12Fence};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use xsemu_memory::title_alloc::{self, ALLOCATOR_D3D, MemoryType, Pages};
use xsemu_memory::{Protect, Region};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::thread::{Role, spawn};

use super::abi::Iface;
use super::com::{Class, Com, ComPtr, E_OUTOFMEMORY, Hresult, S_OK, Unknown};
use super::device::Device;

#[repr(C)]
pub struct Fence {
    pub host: ID3D12Fence,
    flags: u32,
    /// The fence's word: from the title's allocator when the fence was made, else one of the
    /// Core's once the title asked for its address.
    word: OnceLock<Option<u64>>,
    block: Option<title_alloc::Block>,
    device: ComPtr<Device>,
}

/// A fence word's attributes in `XMemAlloc`: 8 bytes of GPU-uncached graphics memory, aligned to 8.
fn word_attributes() -> u64 {
    title_alloc::attributes(0, Pages::K4, ALLOCATOR_D3D, 3, MemoryType::GraphicsGpuUncached, false)
}

impl Fence {
    pub fn new(device: ComPtr<Device>, initial: u64, flags: u32) -> windows::core::Result<Fence> {
        // SAFETY: a valid host device.
        let host = unsafe { device.inner.gpu.device.CreateFence(initial, D3D12_FENCE_FLAG_NONE)? };
        let word = OnceLock::new();
        let block = title_alloc::alloc(8, word_attributes());
        if let Some(block) = &block {
            words().adopt(block.base(), &host);
            let _ = word.set(Some(block.base()));
        }
        Ok(Fence { host, flags, word, block, device })
    }

    /// The title signalled `value` on the fence: its word follows once the host fence gets there.
    pub fn signalled(&self, value: u64) {
        if self.word.get().copied().flatten().is_some() {
            watch(&self.host, value);
        }
    }

    /// The word now, from the host fence: after a CPU signal. Under the words' lock, as every
    /// store of a word is, so a sample taken before can't land after it.
    fn refresh(&self) {
        if let Some(at) = self.word.get().copied().flatten() {
            let _fences = words().fences.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: a valid host fence; the word is ours.
            unsafe { store(at, self.host.GetCompletedValue()) };
        }
    }
}

impl Drop for Fence {
    fn drop(&mut self) {
        if let Some(at) = self.word.get().copied().flatten() {
            if self.block.is_some() {
                words().forget(at);
            } else {
                words().free(at);
            }
        }
    }
}

/// Words handed out per page of the Core's memory for them.
const WORDS_PER_REGION: usize = 0x10000 / 8;

/// Every fence word: the memory, the free ones, which fence each belongs to (whose lock every
/// store of a word holds), and the event host fences set when they pass a value the watcher should
/// see; without one, the watcher looks every millisecond.
struct Words {
    regions: Mutex<Vec<Region>>,
    free: Mutex<Vec<u64>>,
    fences: Mutex<HashMap<u64, ID3D12Fence>>,
    event: Option<HANDLE>,
}

// SAFETY: host fences are free-threaded; the event is a kernel handle.
unsafe impl Send for Words {}
// SAFETY: as above.
unsafe impl Sync for Words {}

fn words() -> &'static Words {
    static WORDS: OnceLock<Words> = OnceLock::new();
    WORDS.get_or_init(|| {
        // SAFETY: a plain auto-reset event, alive for the process.
        let event =
            unsafe { CreateEventW(None, false, false, None) }.inspect_err(|e| eprintln!("xsemu-core: d3d12_xs: fence words: {e}")).ok();
        let w = Words { regions: Mutex::new(Vec::new()), free: Mutex::new(Vec::new()), fences: Mutex::new(HashMap::new()), event };
        let raw = event.map(|e| e.0 as usize);
        let started = spawn("gpu.fence-words", Role::GpuComplete, move || {
            let _scope = owner_scope(Owner::GpuObjects);
            loop {
                match raw {
                    // SAFETY: the event lives for the process.
                    Some(e) => unsafe {
                        WaitForSingleObject(HANDLE(e as *mut c_void), 100);
                    },
                    None => std::thread::sleep(std::time::Duration::from_millis(1)),
                }
                words().update();
            }
        });
        if let Err(e) = started {
            eprintln!("xsemu-core: d3d12_xs: fence words won't move: {e}");
        }
        w
    })
}

/// Writes a fence word as the GPU would: whole.
///
/// # Safety
/// `at` is a word of [`Words`].
unsafe fn store(at: u64, value: u64) {
    // SAFETY: as the caller promises.
    unsafe { std::ptr::write_volatile(at as *mut u64, value) };
}

impl Words {
    fn take(&self, fence: &ID3D12Fence) -> Option<u64> {
        let _scope = owner_scope(Owner::GpuObjects);
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        if free.is_empty() {
            let mut region = Region::reserve(None, 0x10000, Owner::GpuObjects).ok()?;
            region.commit(0, 0x10000, Protect::ReadWrite).ok()?;
            let base = region.base();
            free.extend((0..WORDS_PER_REGION as u64).rev().map(|i| base + 8 * i));
            self.regions.lock().unwrap_or_else(|e| e.into_inner()).push(region);
        }
        let at = free.pop()?;
        self.adopt(at, fence);
        Some(at)
    }

    /// Makes the word at `at` follow `fence`; title memory is committed first, since the watcher
    /// writes it from outside the fault path.
    fn adopt(&self, at: u64, fence: &ID3D12Fence) {
        let _scope = owner_scope(Owner::GpuObjects);
        xsemu_memory::commit::range(at, 8);
        let mut fences = self.fences.lock().unwrap_or_else(|e| e.into_inner());
        fences.insert(at, fence.clone());
        // SAFETY: a valid fence; a word of ours or the title's allocator gave for this fence.
        unsafe { store(at, fence.GetCompletedValue()) };
    }

    /// Stops moving the word at `at`.
    fn forget(&self, at: u64) {
        let _scope = owner_scope(Owner::GpuObjects);
        self.fences.lock().unwrap_or_else(|e| e.into_inner()).remove(&at);
    }

    fn free(&self, at: u64) {
        self.forget(at);
        self.free.lock().unwrap_or_else(|e| e.into_inner()).push(at);
    }

    /// Each word to its fence's completed value.
    fn update(&self) {
        let fences = self.fences.lock().unwrap_or_else(|e| e.into_inner());
        for (&at, f) in fences.iter() {
            // SAFETY: a valid fence; a word of ours.
            unsafe { store(at, f.GetCompletedValue()) };
        }
    }
}

/// Moves the word of `fence` once the host fence passes `value`.
pub fn watch(fence: &ID3D12Fence, value: u64) {
    // A null event would make the call wait for the value here: without an event the watcher
    // looks on its own.
    if let Some(event) = words().event {
        // SAFETY: a valid fence and the watcher's event, alive for the process.
        let _ = unsafe { fence.SetEventOnCompletion(value, event) };
    }
}

/// The host fence whose word is at `address`, for a title's GPU write to it.
pub fn at_word(address: u64) -> Option<ID3D12Fence> {
    words().fences.lock().unwrap_or_else(|e| e.into_inner()).get(&address).cloned()
}

type This = *mut Com<Fence>;

fn this<'a>(p: This) -> &'a Fence {
    // SAFETY: the table only reaches these functions through our fences.
    unsafe { &(*p).inner }
}

impl Class for Fence {
    const IFACE: Iface = Iface::Fence;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![
            ("GetCompletedValue", completed as *const () as usize),
            ("SetEventOnCompletion", set_event as *const () as usize),
            ("Signal", signal as *const () as usize),
            ("GetCreationFlags", creation_flags as *const () as usize),
            ("GetGpuAddressX", gpu_address as *const () as usize),
        ]
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.device.clone().into())
    }

    fn named(&self, name: &[u16]) {
        super::device::name_host(&self.host, name);
    }
}

/// Signals a title's fence from the CPU, as its `Signal` method does: for the Core's other modules
/// that complete work for the title (DirectStorage). False when `raw` isn't one of the Core's fences.
///
/// # Safety
/// `raw` is null or points to a live COM object, which stays alive during the call.
pub unsafe fn signal_from_cpu(raw: *mut c_void, value: u64) -> bool {
    // SAFETY: as the caller promises; `downcast` checks the object is a fence of ours.
    unsafe { super::com::downcast::<Fence>(raw) }.is_some_and(|f| {
        // SAFETY: a valid host fence.
        let ok = unsafe { f.inner.host.Signal(value) }.is_ok();
        f.inner.refresh();
        ok
    })
}

unsafe extern "system" fn completed(p: This) -> u64 {
    // SAFETY: a valid host fence.
    unsafe { this(p).host.GetCompletedValue() }
}

/// With a null event the call blocks until the value is reached, as on the PC.
unsafe extern "system" fn set_event(p: This, value: u64, event: *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        // SAFETY: the title's event handle (a host handle) or null.
        match unsafe { this(p).host.SetEventOnCompletion(value, HANDLE(event)) } {
            Ok(()) => {
                super::activity::add(super::activity::Count::FenceEvent, 1);
                S_OK
            }
            Err(e) => e.code().0,
        }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "ID3D12Fence::SetEventOnCompletion", || format!("p = {:?}, value = {:?}, event = {:?}", p, value, event))
}

/// A CPU signal goes straight to the host fence.
unsafe extern "system" fn signal(p: This, value: u64) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        // SAFETY: a valid host fence.
        let r = unsafe { this(p).host.Signal(value) };
        this(p).refresh();
        match r {
            Ok(()) => S_OK,
            Err(e) => e.code().0,
        }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "ID3D12Fence::Signal", || format!("p = {:?}, value = {:?}", p, value))
}

unsafe extern "system" fn creation_flags(p: This) -> u32 {
    this(p).flags
}

/// `GetGpuAddressX`: the fence's word, made at the first call when the title's allocator gave none;
/// 0 when the Core has no memory for it.
unsafe extern "system" fn gpu_address(p: This) -> u64 {
    let f = this(p);
    let at = *f.word.get_or_init(|| words().take(&f.host));
    if at.is_none() {
        super::failures::failed(E_OUTOFMEMORY, "ID3D12Fence::GetGpuAddressX", || "no memory for the fence's word".into());
    }
    at.unwrap_or(0)
}
