//! Starting a title's images: implicit thread-local storage, then the start-up calls Windows would
//! make for an image it loaded itself.
//!
//! A title's code reads its `thread_local` data through the thread's TLS array
//! (`gs:[0x58]`, the TEB's `ThreadLocalStoragePointer`), at the index the loader wrote into the
//! image. The host's loader never saw the title's images, so the kernel hands them indices of its
//! own, from [`FIRST_INDEX`] up, far past the few the host gives its own DLLs, and gives every
//! thread that runs title code a longer array: the host's entries first, unchanged, then a block
//! per title image, filled from that image's template.
//!
//! The array is laid out the way the host's loader lays out its own (on Windows a counted header in
//! front, see [`Layout`]), so the loader frees it when the thread ends and, since its count already
//! covers the title's indices, has no reason to rebuild it when a host DLL with TLS loads later.
//! That last part still needs a check on Windows with such a DLL. The title's blocks are charged
//! to `title.heap` and freed as the thread ends.

use std::sync::Mutex;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{
    GetProcessHeap, HEAP_ZERO_MEMORY, HeapAlloc, HeapFree, HeapSize, PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect,
};
use windows::core::{s, w};
use xsemu_loader::Tls;
use xsemu_telemetry::{Charge, Domain, Owner, charge};

/// The first TLS index the kernel gives a title image.
pub const FIRST_INDEX: u32 = 128;
const DLL_PROCESS_ATTACH: u32 = 1;
/// The offset of `ThreadLocalStoragePointer` in the x64 TEB.
const TEB_TLS_ARRAY: usize = 0x58;

/// One mapped title image, as start-up needs it.
#[derive(Clone, Debug)]
pub struct Image {
    pub name: String,
    pub base: u64,
    pub entry: Option<u64>,
    pub tls: Option<Tls>,
    pub dll: bool,
}

/// A title image's TLS: its index and its template, by address.
struct Block {
    index: u32,
    template: u64,
    len: usize,
    zero_fill: usize,
}

static BLOCKS: Mutex<Vec<Block>> = Mutex::new(Vec::new());

fn blocks() -> std::sync::MutexGuard<'static, Vec<Block>> {
    BLOCKS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Gives each image with a TLS directory its index, written where the image asks for it, and
/// keeps its template for the threads to come.
pub fn assign_tls(images: &[Image]) -> std::io::Result<()> {
    let mut blocks = blocks();
    for tls in images.iter().filter_map(|i| i.tls.as_ref().map(|t| (i.base, t))) {
        let (base, tls) = tls;
        let index = FIRST_INDEX + blocks.len() as u32;
        write_u32(base + u64::from(tls.index_rva), index)?;
        blocks.push(Block {
            index,
            template: base + u64::from(tls.raw_data.start),
            len: (tls.raw_data.end - tls.raw_data.start) as usize,
            zero_fill: tls.zero_fill as usize,
        });
    }
    Ok(())
}

/// Writes `value` into a mapped image, whatever the page's protection.
fn write_u32(at: u64, value: u32) -> std::io::Result<()> {
    let p = at as *mut u32;
    let mut old = PAGE_PROTECTION_FLAGS(0);
    // SAFETY: `at` is inside a mapped title image (the loader checked the RVA); the page is made
    // writable for the write and its protection put back.
    unsafe {
        VirtualProtect(p.cast(), 4, PAGE_READWRITE, &mut old)?;
        p.write_unaligned(value);
        VirtualProtect(p.cast(), 4, old, &mut old)?;
    }
    Ok(())
}

fn teb() -> *mut u8 {
    let teb: *mut u8;
    // SAFETY: reads the TEB's self pointer from gs:[0x30], as NtCurrentTeb does on x64.
    unsafe { std::arch::asm!("mov {}, gs:[0x30]", out(reg) teb, options(nostack, readonly, preserves_flags)) };
    teb
}

/// How the host lays out a thread's TLS array. Windows puts a 16-byte header in front of it whose
/// first u32 is the entry count (the rest isn't ours to rely on). When the thread ends, its loader
/// frees every non-null slot below that count, then the allocation at `array - 16`; measured on the
/// PC, Windows 10 IoT Enterprise build 26300. Wine allocates the bare array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Headed,
    Bare,
}

const HEADER: usize = 16;

fn layout() -> Layout {
    // SAFETY: looks up an export of ntdll, which every process has loaded.
    let wine = unsafe { GetModuleHandleW(w!("ntdll.dll")).ok().and_then(|m| GetProcAddress(m, s!("wine_get_version"))) };
    if wine.is_some() { Layout::Bare } else { Layout::Headed }
}

/// The title's TLS memory on one thread: the array and its blocks, with their charge. The blocks
/// are freed when the thread ends, and their slots cleared, since the host's loader frees what is
/// left in the array after the thread's TLS destructors ran. The array is the host loader's to free
/// once it is installed; before that, this value frees it.
struct Prepared {
    heap: HANDLE,
    allocation: *mut u8,
    array: *mut u64,
    installed: bool,
    blocks: Vec<(u32, *mut core::ffi::c_void)>,
    charge: Charge,
}

impl Drop for Prepared {
    fn drop(&mut self) {
        for &(index, block) in &self.blocks {
            // SAFETY: each block came from this heap in `prepare_thread` and is freed once, as the
            // thread ends and no title code runs on it any more; its slot is cleared after.
            unsafe {
                let _ = HeapFree(self.heap, Default::default(), Some(block));
                *self.array.add(index as usize) = 0;
            }
        }
        if !self.installed {
            // SAFETY: the array was never installed in the TEB, so nothing else refers to it.
            let _ = unsafe { HeapFree(self.heap, Default::default(), Some(self.allocation.cast())) };
        }
    }
}

thread_local! {
    static PREPARED: std::cell::RefCell<Option<Prepared>> = const { std::cell::RefCell::new(None) };
}

/// Gives the calling thread a TLS block for every title image, keeping the host's own entries. The
/// new array is laid out the way the host's loader expects, which frees it when the thread ends.
/// Preparing a thread twice changes nothing.
pub fn prepare_thread() -> std::io::Result<()> {
    if PREPARED.with_borrow(Option::is_some) {
        return Ok(());
    }
    let blocks = blocks();
    let layout = layout();
    // SAFETY: the process heap is this process's; every pointer below comes from it or from the
    // TEB of the calling thread, which only this thread changes.
    let prepared = unsafe {
        let heap = GetProcessHeap()?;
        let slot = teb().add(TEB_TLS_ARRAY).cast::<*mut u64>();
        let host = *slot;
        let host_len = match (host.is_null(), layout) {
            (true, _) => 0,
            (false, Layout::Headed) => *host.cast::<u8>().sub(HEADER).cast::<u32>() as usize,
            (false, Layout::Bare) => match HeapSize(heap, Default::default(), host.cast()) {
                usize::MAX => return Err(std::io::Error::other("the host's TLS array isn't on the process heap")),
                bytes => bytes / 8,
            },
        };
        if host_len > FIRST_INDEX as usize {
            return Err(std::io::Error::other(format!("the host has {host_len} TLS entries, past the title's first index")));
        }
        let len = FIRST_INDEX as usize + blocks.len();
        let header = if layout == Layout::Headed { HEADER } else { 0 };
        let allocation = HeapAlloc(heap, HEAP_ZERO_MEMORY, header + len * 8).cast::<u8>();
        if allocation.is_null() {
            return Err(std::io::Error::other("allocating a TLS array"));
        }
        let array = allocation.add(header).cast::<u64>();
        let mut p = Prepared {
            heap,
            allocation,
            array,
            installed: false,
            blocks: Vec::with_capacity(blocks.len()),
            charge: charge(Owner::TitleHeap, Domain::Ram, (header + len * 8) as u64),
        };
        if layout == Layout::Headed {
            allocation.cast::<u32>().write(len as u32);
        }
        if host_len > 0 {
            std::ptr::copy_nonoverlapping(host, array, host_len);
        }
        for b in blocks.iter() {
            let size = (b.len + b.zero_fill).max(1);
            let block = HeapAlloc(heap, HEAP_ZERO_MEMORY, size);
            if block.is_null() {
                return Err(std::io::Error::other("allocating a TLS block"));
            }
            std::ptr::copy_nonoverlapping(b.template as *const u8, block.cast::<u8>(), b.len);
            *array.add(b.index as usize) = block as u64;
            p.blocks.push((b.index, block));
            let bytes = p.charge.bytes() + size as u64;
            p.charge.resize(bytes);
        }
        // The host's array stays allocated: its loader may still hold it, and it costs a few bytes.
        *slot = array;
        p.installed = true;
        p
    };
    PREPARED.set(Some(prepared));
    Ok(())
}

type Callback = unsafe extern "system" fn(base: u64, reason: u32, reserved: usize) -> i32;

/// Runs what Windows runs when a process starts, in `images` order (each DLL after the DLLs it
/// imports from): a DLL's TLS callbacks then its `DllMain`, and the executable's TLS callbacks.
/// The executable's entry point isn't called here.
pub fn attach(images: &[Image]) -> Result<(), String> {
    for image in images {
        let callbacks = image.tls.iter().flat_map(|t| &t.callbacks);
        for &rva in callbacks {
            // SAFETY: the address is a TLS callback of a mapped, bound title image.
            unsafe { call(image.base + u64::from(rva), image.base) };
        }
        if let (true, Some(entry)) = (image.dll, image.entry) {
            // SAFETY: the entry point of a mapped, bound title DLL, called as DllMain.
            if unsafe { call(entry, image.base) } == 0 {
                return Err(format!("{}: DllMain refused to start (returned FALSE)", image.name));
            }
        }
    }
    Ok(())
}

unsafe fn call(address: u64, base: u64) -> i32 {
    // SAFETY: the caller passes the address of a function with the TLS callback / DllMain shape.
    let f: Callback = unsafe { std::mem::transmute(address as usize) };
    // SAFETY: as above.
    unsafe { f(base, DLL_PROCESS_ATTACH, 0) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Binder, Exports, Name, Route, TitleDlls};

    #[test]
    fn a_shipped_dll_gets_its_tls_and_its_start_up_calls() {
        let dir = std::env::temp_dir().join(format!("xsemu-start-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("first.dll"), xsemu_loader::testpe::Builder::sample().build()).unwrap();
        let b = Binder::new(Exports::default(), TitleDlls::mapped(&dir).unwrap(), crate::host::lookup, Box::new(|_| 0xdead));
        let Route::Title(entry) = b.route("first.dll", Name::Name("Entry")) else { panic!("{:?}", b.title().loaded()) };
        std::fs::remove_dir_all(&dir).unwrap();
        let images = b.title().images();
        assert_eq!(images.len(), 1);
        let base = images[0].base;
        assert_eq!((images[0].entry, images[0].dll), (Some(entry), true));

        assign_tls(&images).unwrap();
        let index = FIRST_INDEX + (blocks().len() as u32 - 1);
        // SAFETY: the sample's TLS index slot, in its writable .data.
        assert_eq!(unsafe { *((base + 0x2100) as *const u32) }, index);

        let read = xsemu_telemetry::thread::spawn("test-title", xsemu_telemetry::thread::Role::Title, move || {
            prepare_thread().unwrap();
            // SAFETY: the sample's TLS reader, on a thread prepared for it.
            let f: unsafe extern "system" fn() -> u32 = unsafe { std::mem::transmute((base + 0x1040) as usize) };
            // SAFETY: as above.
            let before = unsafe { f() };
            // A host DLL with implicit TLS of its own (on Windows), loaded after the thread was
            // prepared: the host's loader gives it an index below the title's.
            assert!(crate::host::lookup("wtsapi32.dll", Name::Name("WTSFreeMemory")).is_some());
            if layout() == Layout::Headed {
                let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
                let file = std::fs::read(system.join("wtsapi32.dll")).unwrap();
                let pe = xsemu_loader::Pe::parse(&file).unwrap();
                assert!(pe.dir(xsemu_loader::Dir::Tls).is_some(), "wtsapi32.dll has TLS of its own on Windows");
            }
            // SAFETY: as above.
            (before, unsafe { f() })
        })
        .unwrap();
        assert_eq!(read.join().unwrap(), (0x0707_0707, 0x0707_0707), "the block holds the image's template, after a host TLS load too");

        attach(&images).unwrap();
        let counter = |rva: u64| unsafe { *((base + rva) as *const u32) };
        assert_eq!((counter(0x2108), counter(0x210c)), (1, 1), "one TLS callback and one DllMain call");
    }
}
