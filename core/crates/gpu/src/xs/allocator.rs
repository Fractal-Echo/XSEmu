//! Command allocators, and the host command lists the title's lists record into.
//!
//! A console list records straight into a host list on the title's thread. The host list it
//! records into is a [`Segment`]: one stretch of the console list, closed at the list's `Close`
//! or at a kickoff. Segments come from a per-type pool on the device and go back when nothing
//! holds them, which is after the submit thread has handed them to the host queue (a host list
//! may be reset once executed). The pool keeps the host list objects alive across frames.
//!
//! An allocator also holds the root constant buffers its lists' dispatches bind (`b0` and `b1` of
//! the binding contract): upload memory that, like the host allocator's, lives until the title
//! resets the allocator, which it does once its fence says the GPU is done.

use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE, D3D12_COMMAND_LIST_TYPE_COMPUTE, D3D12_COMMAND_LIST_TYPE_COPY, D3D12_COMMAND_LIST_TYPE_DIRECT,
    D3D12_CONSTANT_BUFFER_DATA_PLACEMENT_ALIGNMENT, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ, ID3D12CommandAllocator,
    ID3D12Fence, ID3D12GraphicsCommandList, ID3D12Resource,
};
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use super::abi::Iface;
use super::com::{Class, Com, ComPtr, Hresult, S_OK, Unknown};
use super::device::Device;

/// The console's list and queue types the Core runs, and the host type each becomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Direct,
    Compute,
    /// The console's DMA engine (type 16), on a host copy queue.
    Dma,
}

impl Kind {
    /// The console's type value: 0, 2 or 16. The console has no copy lists (3); bundles (1) come
    /// with Phase 6.
    pub fn from_console(t: u32) -> Option<Kind> {
        match t {
            0 => Some(Kind::Direct),
            2 => Some(Kind::Compute),
            16 => Some(Kind::Dma),
            _ => None,
        }
    }

    pub fn console(self) -> u32 {
        match self {
            Kind::Direct => 0,
            Kind::Compute => 2,
            Kind::Dma => 16,
        }
    }

    pub fn host(self) -> D3D12_COMMAND_LIST_TYPE {
        match self {
            Kind::Direct => D3D12_COMMAND_LIST_TYPE_DIRECT,
            Kind::Compute => D3D12_COMMAND_LIST_TYPE_COMPUTE,
            Kind::Dma => D3D12_COMMAND_LIST_TYPE_COPY,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Direct => "direct",
            Kind::Compute => "compute",
            Kind::Dma => "dma",
        }
    }
}

/// Idle host lists, closed, one pool per [`Kind`].
#[derive(Default)]
pub struct Pools {
    free: [Mutex<Vec<ID3D12GraphicsCommandList>>; 3],
}

// SAFETY: host command lists are used by one thread at a time, which the pool's mutex and the
// segment's ownership guarantee; moving them between threads is allowed.
unsafe impl Send for Pools {}
// SAFETY: as above.
unsafe impl Sync for Pools {}

/// One stretch of a console list: a host list, recording or closed. It goes back to its pool on
/// drop, closed; a list that won't close is let go instead.
pub struct Segment {
    list: Option<ID3D12GraphicsCommandList>,
    /// What the queue waits for in title memory before it runs this segment.
    pub wait: Option<super::labels::Wait>,
    /// A fence the queue signals before it runs this segment: a title's GPU write to the fence's word.
    pub signal: Option<(ID3D12Fence, u64)>,
    recording: bool,
    kind: Kind,
    device: ComPtr<Device>,
}

// SAFETY: as for `Pools`: one user at a time, by ownership.
unsafe impl Send for Segment {}
// SAFETY: a closed segment is only read (handed to ExecuteCommandLists).
unsafe impl Sync for Segment {}

impl Segment {
    /// A host list from the pool, reset onto `allocator` and recording.
    pub fn open(device: &ComPtr<Device>, kind: Kind, allocator: &ID3D12CommandAllocator) -> windows::core::Result<Segment> {
        let pooled = device.inner.lists.free[kind as usize].lock().unwrap_or_else(|e| e.into_inner()).pop();
        let list = match pooled {
            Some(l) => {
                // SAFETY: a closed host list and an allocator of its type.
                unsafe { l.Reset(allocator, None)? };
                l
            }
            // SAFETY: a valid device and an allocator of this type; the list starts recording.
            None => unsafe { device.inner.gpu.device.CreateCommandList(0, kind.host(), allocator, None)? },
        };
        Ok(Segment { list: Some(list), wait: None, signal: None, recording: true, kind, device: device.clone() })
    }

    /// Ends recording.
    pub fn close(&mut self) -> windows::core::Result<()> {
        self.recording = false;
        // SAFETY: the segment's host list, recording until now.
        let r = unsafe { self.list().Close() };
        if r.is_err() {
            self.list = None;
        }
        r
    }

    pub fn list(&self) -> &ID3D12GraphicsCommandList {
        self.list.as_ref().expect("a segment holds its list until dropped or failed to close")
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        if self.recording && self.list.is_some() && self.close().is_err() {
            return;
        }
        if let Some(l) = self.list.take() {
            self.device.inner.lists.free[self.kind as usize].lock().unwrap_or_else(|e| e.into_inner()).push(l);
        }
    }
}

/// Bytes of upload memory an allocator takes at a time for root constants.
const CONSTANTS_CHUNK: u64 = 64 << 10;
const CONSTANTS_ALIGN: u64 = D3D12_CONSTANT_BUFFER_DATA_PLACEMENT_ALIGNMENT as u64;

/// An upload buffer mapped for its life.
struct Chunk {
    buffer: ID3D12Resource,
    at: *mut u8,
    gpu: u64,
    _charge: Charge,
}

/// Root constant buffers, handed out in order from chunks that are reused after a reset.
#[derive(Default)]
struct Constants {
    chunks: Vec<Chunk>,
    chunk: usize,
    used: u64,
}

// SAFETY: the mappings are written under the allocator's lock; D3D12 resources are free-threaded.
unsafe impl Send for Constants {}

impl Constants {
    /// Copies `data` to a fresh constant-buffer-aligned place; its chunk and offset there.
    fn push(&mut self, device: &ComPtr<Device>, data: &[u32]) -> windows::core::Result<(&Chunk, u64)> {
        let bytes = size_of_val(data) as u64;
        if self.chunks.get(self.chunk).is_none_or(|_| self.used + bytes > CONSTANTS_CHUNK) {
            if self.chunks.get(self.chunk).is_some() {
                self.chunk += 1;
                self.used = 0;
            }
            if self.chunk == self.chunks.len() {
                let _scope = owner_scope(Owner::TitleGraphics);
                let buffer = crate::d3d::buffer(
                    &device.inner.gpu.device,
                    D3D12_HEAP_TYPE_UPLOAD,
                    CONSTANTS_CHUNK,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                )?;
                let mut at = std::ptr::null_mut();
                // SAFETY: an upload buffer, mapped whole for its life.
                unsafe { buffer.Map(0, None, Some(&mut at))? };
                // SAFETY: a plain query.
                let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                let _charge = charge(Owner::TitleGraphics, Domain::Ram, CONSTANTS_CHUNK);
                self.chunks.push(Chunk { buffer, at: at.cast(), gpu, _charge });
            }
        }
        let c = &self.chunks[self.chunk];
        let offset = self.used;
        // SAFETY: `offset + bytes` is inside the chunk (no push is larger than a chunk), and the GPU reads none of
        // this memory until the list it is recorded in runs, after the allocator's last reset.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr().cast::<u8>(), c.at.add(offset as usize), bytes as usize) };
        self.used = (offset + bytes).next_multiple_of(CONSTANTS_ALIGN);
        Ok((c, offset))
    }

    fn rewind(&mut self) {
        self.chunk = 0;
        self.used = 0;
    }
}

#[repr(C)]
pub struct Allocator {
    pub host: ID3D12CommandAllocator,
    pub kind: Kind,
    device: ComPtr<Device>,
    constants: Mutex<Constants>,
    /// Title memory its lists' commands reach as a heap, open until the title resets it (when the
    /// GPU is done with them).
    held: Mutex<Vec<Arc<super::resource::Chunk>>>,
}

impl Allocator {
    pub fn hold(&self, chunk: Arc<super::resource::Chunk>) {
        let _scope = owner_scope(Owner::TitleGraphics);
        self.held.lock().unwrap_or_else(|e| e.into_inner()).push(chunk);
    }

    pub fn new(device: ComPtr<Device>, kind: Kind) -> windows::core::Result<Allocator> {
        // SAFETY: a valid device and type.
        let host = unsafe { device.inner.gpu.device.CreateCommandAllocator(kind.host())? };
        Ok(Allocator { host, kind, device, constants: Mutex::default(), held: Mutex::default() })
    }

    /// Places each of `parts` in upload memory that lives until the allocator is reset, at a constant buffer's
    /// alignment; their GPU addresses.
    pub fn constants<const N: usize>(&self, parts: [&[u32]; N]) -> windows::core::Result<[u64; N]> {
        let mut c = self.constants.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = [0; N];
        for (o, p) in out.iter_mut().zip(parts) {
            let (chunk, offset) = c.push(&self.device, p)?;
            *o = chunk.gpu + offset;
        }
        Ok(out)
    }

    /// Places `data` (at most 64 KiB) in upload memory that lives until the allocator is reset: the
    /// buffer and the offset, for a copy to read.
    pub fn staged(&self, data: &[u32]) -> windows::core::Result<(ID3D12Resource, u64)> {
        let mut c = self.constants.lock().unwrap_or_else(|e| e.into_inner());
        let (chunk, offset) = c.push(&self.device, data)?;
        Ok((chunk.buffer.clone(), offset))
    }
}

type This = *mut Com<Allocator>;

impl Class for Allocator {
    const IFACE: Iface = Iface::CommandAllocator;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![("Reset", reset as *const () as usize)]
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.device.clone().into())
    }

    fn named(&self, name: &[u16]) {
        super::device::name_host(&self.host, name);
    }
}

/// The title resets an allocator once its fence says the GPU is done with it. Title fences only
/// move after the host's, so the host allocator is free too.
unsafe extern "system" fn reset(p: This) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        // SAFETY: the table only reaches this through our allocators.
        match unsafe { (*p).inner.host.Reset() } {
            Ok(()) => {
                // SAFETY: as above.
                unsafe { (*p).inner.constants.lock().unwrap_or_else(|e| e.into_inner()).rewind() };
                // SAFETY: as above.
                unsafe { (*p).inner.held.lock().unwrap_or_else(|e| e.into_inner()).clear() };
                S_OK
            }
            Err(e) => e.code().0,
        }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "ID3D12CommandAllocator::Reset", || format!("p = {:?}", p))
}
