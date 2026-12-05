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
//!
//! And it holds the memory its lists' `AllocateFromCommandAllocatorX` hands the title: as on the console, one address
//! the title writes with the CPU and gives the GPU (a root view, a table), living until the allocator is reset. It
//! is title memory, from the title's allocator as the console's d3d12 takes its own (else a region of the Core's),
//! under a buffer placed on it, so shaders reach it through the address directory and commands through the resource
//! registry, like any buffer a title places on its memory.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE, D3D12_COMMAND_LIST_TYPE_COMPUTE, D3D12_COMMAND_LIST_TYPE_COPY, D3D12_COMMAND_LIST_TYPE_DIRECT,
    D3D12_CONSTANT_BUFFER_DATA_PLACEMENT_ALIGNMENT, D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT, D3D12_HEAP_FLAG_NONE,
    D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_UPLOAD, D3D12_QUERY_HEAP_DESC, D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP,
    D3D12_QUERY_HEAP_TYPE_TIMESTAMP, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12CommandAllocator, ID3D12Fence,
    ID3D12GraphicsCommandList, ID3D12QueryHeap, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::ranges::{Span, span};
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use super::abi::Iface;
use super::bindless::loose_length;
use super::com::{Class, Com, ComPtr, Hresult, S_OK, Unknown};
use super::device::Device;
use super::heaps::LooseTable;
use super::resource::{Held, Resource, register};
use super::rootsig::TableSpan;
use xsemu_memory::title_alloc::{self, ALLOCATOR_D3D, MemoryType, Pages};
use xsemu_memory::{Protect, Region};
use xsemu_shader::binding::RESOURCE_STRIDE;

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

    /// A queue's type: a list's, or the PC's copy type (3), whose queues take DMA lists.
    pub fn of_queue(t: u32) -> Option<Kind> {
        if t == 3 { Some(Kind::Dma) } else { Kind::from_console(t) }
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
    _span: Span,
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
                let _scope = owner_scope(Owner::GpuObjects);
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
                let _charge = charge(Owner::GpuStaging, Domain::Ram, CONSTANTS_CHUNK);
                self.chunks.push(Chunk { buffer, _span: span(at as u64, CONSTANTS_CHUNK), at: at.cast(), gpu, _charge });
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

/// Timestamp queries per heap of [`Stamps`].
const STAMPS: u32 = 256;

/// The host timestamp queries an allocator's lists end for the title's timestamp writes: heaps of
/// [`STAMPS`], used in order and again after a reset.
#[derive(Default)]
struct Stamps {
    heaps: Vec<ID3D12QueryHeap>,
    used: u32,
}

/// The size of the buffers an allocator's lists gather indirect arguments into.
pub const GATHER_CHUNK: u64 = 256 << 10;

/// An allocator's gather buffers: chunks kept across resets, handed out in turn from `next`, and larger ones of their
/// own, dropped at each reset.
#[derive(Default)]
struct Gather {
    chunks: Vec<(ID3D12Resource, Charge)>,
    next: usize,
    large: Vec<(ID3D12Resource, Charge)>,
}

impl Gather {
    fn rewind(&mut self) {
        self.next = 0;
        self.large.clear();
    }
}

/// Bytes an allocator takes at a time for [`Allocator::allocate`].
pub const BLOCKS_CHUNK: u64 = 64 << 10;
const PAGE64K: u64 = 64 << 10;

/// Memory for [`Allocator::allocate`]: chunks kept across resets, handed out in order from `chunk` at its byte `used`,
/// and larger ones of their own, dropped at each reset.
#[derive(Default)]
struct Blocks {
    chunks: Vec<Placed>,
    chunk: usize,
    used: u64,
    large: Vec<Placed>,
}

impl Blocks {
    /// The address of `size` bytes at a multiple of `align` (a power of two), taken from the chunks in turn, a new
    /// chunk when none has room, or memory of its own when one chunk couldn't hold it.
    fn take(&mut self, device: &ComPtr<Device>, size: u64, align: u64) -> windows::core::Result<u64> {
        let over = align.saturating_sub(PAGE64K);
        if size + over > BLOCKS_CHUNK {
            let p = Placed::new(device, (size + over).next_multiple_of(PAGE64K))?;
            let at = p.base().next_multiple_of(align);
            self.large.push(p);
            return Ok(at);
        }
        loop {
            if self.chunk == self.chunks.len() {
                self.chunks.push(Placed::new(device, BLOCKS_CHUNK)?);
                self.used = 0;
            }
            let base = self.chunks[self.chunk].base();
            let at = (base + self.used).next_multiple_of(align);
            if at + size <= base + BLOCKS_CHUNK {
                self.used = at + size - base;
                return Ok(at);
            }
            self.chunk += 1;
            self.used = 0;
        }
    }

    fn rewind(&mut self) {
        self.chunk = 0;
        self.used = 0;
        self.large.clear();
    }
}

/// A buffer placed on the `bytes` of title memory at `base` and registered.
fn place(device: &ComPtr<Device>, base: u64, bytes: u64) -> windows::core::Result<ComPtr<Resource>> {
    if !base.is_multiple_of(PAGE64K) {
        return Err(windows::core::Error::new(windows::core::HRESULT(super::com::E_INVALIDARG), "memory not on a 64 KiB page"));
    }
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let buffer = ComPtr::new(Resource::placed_at(device.clone(), base, desc, super::states::GENERIC_READ, None)?);
    if !register(&buffer) {
        return Err(windows::core::Error::new(
            windows::core::HRESULT(super::com::E_OUTOFMEMORY),
            "the bindless heap or the GPU address directory is full",
        ));
    }
    Ok(buffer)
}

/// Title memory the allocator hands out: from the title's allocator, under the D3D allocator id, write-combined, on a
/// 64 KiB page, as the console's d3d12 takes its memory; else a committed region of the Core's own. A buffer is placed
/// on all of it and registered, so the directory and the registry know it; dropped before its memory.
struct Placed {
    buffer: ComPtr<Resource>,
    _memory: Memory,
}

enum Memory {
    Title { _block: title_alloc::Block },
    Own { _visible: xsemu_memory::gpu_visible::Granted, _region: Region },
}

impl Placed {
    /// `bytes` (a multiple of 64 KiB) of title memory with a buffer on it: the title's allocator's when a buffer can be
    /// placed there, else the Core's own, named once with why.
    fn new(device: &ComPtr<Device>, bytes: u64) -> windows::core::Result<Placed> {
        let attributes = title_alloc::attributes(0, Pages::K64, ALLOCATOR_D3D, 16, MemoryType::GraphicsWriteCombine, false);
        if let Some(block) = title_alloc::alloc(bytes as usize, attributes) {
            match place(device, block.base(), bytes) {
                Ok(buffer) => return Ok(Placed { buffer, _memory: Memory::Title { _block: block } }),
                Err(e) => super::failures::noted(
                    "AllocateFromCommandAllocatorX (title memory a buffer can't be placed on: the Core's own instead)",
                    || format!("{bytes:#x} bytes at {:#x}: {e}", block.base()),
                ),
            }
        }
        let mut region = Region::reserve(None, bytes as usize, Owner::TitleGraphics)?;
        region.commit(0, bytes as usize, Protect::ReadWrite)?;
        let visible = xsemu_memory::gpu_visible::grant(region.base()..region.base() + bytes);
        let buffer = place(device, region.base(), bytes)?;
        Ok(Placed { buffer, _memory: Memory::Own { _visible: visible, _region: region } })
    }

    fn base(&self) -> u64 {
        self.buffer.inner.address
    }
}

#[derive(Default)]
struct Loose {
    newest: HashMap<(u64, bool), LooseTable>,
    replaced: Vec<LooseTable>,
    /// The title pages of each resource table's descriptors, by its address: the bytes held in the GPU address
    /// directory, so programs can read the table's descriptors from memory, and the title memory they are on.
    pages: HashMap<u64, (u64, Option<Held>, Arc<super::resource::Chunk>)>,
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
    /// GPU buffers its lists copy indirect arguments into ([`Allocator::gather_chunk`]).
    gather: Mutex<Gather>,
    stamps: Mutex<Stamps>,
    /// Its lists' draws and dispatches timed under `gpu.time_calls`, read at each reset.
    pub calls: Mutex<super::call_times::Timed>,
    /// Its lists' reads of the dword `gpu.probe` watches, read at each reset.
    pub probes: Mutex<super::probe::Probes>,
    /// What its lists' `AllocateFromCommandAllocatorX` hands out.
    blocks: Mutex<Blocks>,
    /// Descriptor tables outside the shader-visible heaps its lists bound: the newest by address and kind, and the
    /// ones they replaced, which lists recorded before may still read; all given back when the title resets it.
    loose: Mutex<Loose>,
    /// The descriptors of the UAV clears its lists recorded ([`super::heaps::ClearViews::pair`]) and the host resources
    /// they view, which may be retired before the lists run: given back and let go when the title resets it.
    clears: Mutex<Vec<(u32, ID3D12Resource)>>,
    /// The typed views its lists' binds read V#s through ([`super::heaps::Bindless::typed_view`]), each made once per
    /// buffer, first element, count and format: its descriptor and the buffer it views, given back at the reset.
    views: Mutex<HashMap<ViewKey, (u32, ID3D12Resource)>>,
}

/// A typed view by what it is: its buffer (by address), first element, elements and DXGI format.
type ViewKey = (usize, u64, u32, i32);

impl Drop for Allocator {
    fn drop(&mut self) {
        self.free_loose();
        self.free_clears();
    }
}

impl Allocator {
    pub fn hold(&self, chunk: Arc<super::resource::Chunk>) {
        let _scope = owner_scope(Owner::GpuObjects);
        self.held.lock().unwrap_or_else(|e| e.into_inner()).push(chunk);
    }

    /// The first remap index of the descriptor table at `start`, outside every shader-visible heap, that `span`
    /// describes. Mirrored the first time one of its lists binds it since the allocator was reset, and again into a
    /// fresh range when a later bind finds it longer, its bytes changed or a resource made or released since; the
    /// range it replaces stays until the reset, for the lists already recorded. `None` when it can't be mirrored.
    pub fn loose_table(&self, start: u64, span: TableSpan) -> Option<u32> {
        let _scope = owner_scope(Owner::GpuDescriptors);
        let bindless = &self.device.inner.bindless;
        let count = loose_length(span);
        let mut loose = self.loose.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = loose.newest.get(&(start, span.sampler))
            && bindless.loose_current(t, start, count)
        {
            return Some(t.base);
        }
        let t = bindless.loose_table(start, count, span.sampler)?;
        if !span.sampler {
            self.hold_pages(&mut loose, start, u64::from(t.count) * u64::from(RESOURCE_STRIDE));
        }
        let base = t.base;
        if let Some(old) = loose.newest.insert((start, span.sampler), t) {
            loose.replaced.push(old);
        }
        Some(base)
    }

    /// Keeps the `bytes` of title memory at `start`, a loose resource table, in the GPU address directory until the
    /// reset, unless as many of them are held already.
    fn hold_pages(&self, loose: &mut Loose, start: u64, bytes: u64) {
        if bytes == 0 || loose.pages.get(&start).is_some_and(|&(held, ..)| held >= bytes) {
            return;
        }
        let d = &self.device.inner;
        match d.chunks.open(&d.gpu.device, &d.bindless, start, bytes).and_then(|(chunk, into)| Ok((chunk.hold(start, bytes, into)?, chunk)))
        {
            Ok((held, chunk)) => _ = loose.pages.insert(start, (bytes, held, chunk)),
            Err(e) => {
                _ = super::failures::failed(e.code().0, "a loose descriptor table's pages in the GPU address directory", || {
                    format!("table at {start:#x}, {bytes:#x} bytes: {e}")
                })
            }
        }
    }

    /// Holds a UAV clear's descriptors and the resource they view until the reset.
    pub fn hold_clear(&self, pair: u32, resource: ID3D12Resource) {
        self.clears.lock().unwrap_or_else(|e| e.into_inner()).push((pair, resource));
    }

    fn free_clears(&self) {
        let clears = std::mem::take(&mut *self.clears.lock().unwrap_or_else(|e| e.into_inner()));
        let views = std::mem::take(&mut *self.views.lock().unwrap_or_else(|e| e.into_inner()));
        let pairs: Vec<u32> = clears.into_iter().map(|(pair, _)| pair).chain(views.into_values().map(|(pair, _)| pair)).collect();
        if !pairs.is_empty() {
            self.device.inner.bindless.free_clears(pairs);
        }
    }

    /// The `ResourceDescriptorHeap` index of the typed UAV `view` describes, made the first time one of its lists binds
    /// it since the reset and held until then. `None` when the descriptor pool is full.
    pub fn typed_view(&self, view: &super::heaps::TypedViewDesc) -> Option<u32> {
        let _scope = owner_scope(Owner::GpuDescriptors);
        // SAFETY: a buffer view's description.
        let b = unsafe { view.desc.Anonymous.Buffer };
        let key = (windows::core::Interface::as_raw(&view.resource) as usize, b.FirstElement, b.NumElements, view.desc.Format.0);
        let bindless = &self.device.inner.bindless;
        let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        let pair = match views.get(&key) {
            Some(&(pair, _)) => pair,
            None => {
                let pair = bindless.make_typed_view(view)?;
                views.insert(key, (pair, view.resource.clone()));
                pair
            }
        };
        Some(pair + bindless.uav_offset)
    }

    fn free_loose(&self) {
        let loose = std::mem::take(&mut *self.loose.lock().unwrap_or_else(|e| e.into_inner()));
        for t in loose.newest.into_values().chain(loose.replaced) {
            self.device.inner.bindless.free_loose(&t);
        }
    }

    pub fn new(device: ComPtr<Device>, kind: Kind) -> windows::core::Result<Allocator> {
        // SAFETY: a valid device and type.
        let host = unsafe { device.inner.gpu.device.CreateCommandAllocator(kind.host())? };
        Ok(Allocator {
            host,
            kind,
            device,
            constants: Mutex::default(),
            held: Mutex::default(),
            gather: Mutex::default(),
            stamps: Mutex::default(),
            calls: Mutex::default(),
            probes: Mutex::default(),
            blocks: Mutex::default(),
            loose: Mutex::default(),
            clears: Mutex::default(),
            views: Mutex::default(),
        })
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

    /// [`Allocator::constants`] for one part, `b1`, with where it sits in CPU memory too: `(gpu, cpu)`, so a submit
    /// can rewrite its known runs in place ([`super::heaps::KnownCheck`]).
    pub fn bindings(&self, part: &[u32]) -> windows::core::Result<(u64, usize)> {
        let mut c = self.constants.lock().unwrap_or_else(|e| e.into_inner());
        let (chunk, offset) = c.push(&self.device, part)?;
        Ok((chunk.gpu + offset, chunk.at as usize + offset as usize))
    }

    /// Places `data` (at most 64 KiB) in upload memory that lives until the allocator is reset: the
    /// buffer and the offset, for a copy to read.
    pub fn staged(&self, data: &[u32]) -> windows::core::Result<(ID3D12Resource, u64)> {
        let mut c = self.constants.lock().unwrap_or_else(|e| e.into_inner());
        let (chunk, offset) = c.push(&self.device, data)?;
        Ok((chunk.buffer.clone(), offset))
    }

    /// A GPU buffer of at least `bytes`, for one host list segment alone to copy indirect arguments into until the
    /// allocator is reset: a [`GATHER_CHUNK`] kept across resets, or one of its own for more. It is in `COMMON` (new,
    /// or decayed when the GPU finished the list that last used it) and allows unordered access.
    pub fn gather_chunk(&self, bytes: u64) -> windows::core::Result<(ID3D12Resource, u64)> {
        let mut g = self.gather.lock().unwrap_or_else(|e| e.into_inner());
        if bytes <= GATHER_CHUNK {
            if let Some((buffer, _)) = g.chunks.get(g.next) {
                let buffer = buffer.clone();
                g.next += 1;
                return Ok((buffer, GATHER_CHUNK));
            }
            let (buffer, held) = self.gather_buffer(GATHER_CHUNK)?;
            g.chunks.push((buffer.clone(), held));
            g.next = g.chunks.len();
            return Ok((buffer, GATHER_CHUNK));
        }
        let size = bytes.next_multiple_of(D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64);
        let (buffer, held) = self.gather_buffer(size)?;
        g.large.push((buffer.clone(), held));
        Ok((buffer, size))
    }

    fn gather_buffer(&self, size: u64) -> windows::core::Result<(ID3D12Resource, Charge)> {
        let _scope = owner_scope(Owner::GpuObjects);
        let desc = D3D12_RESOURCE_DESC { Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, ..crate::d3d::buffer_desc(size) };
        let mut out: Option<ID3D12Resource> = None;
        // SAFETY: valid descriptions and out pointer.
        unsafe {
            self.device.inner.gpu.device.CreateCommittedResource(
                &crate::d3d::heap(D3D12_HEAP_TYPE_DEFAULT),
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut out,
            )?
        };
        let buffer = out.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        Ok((buffer, charge(Owner::GpuObjects, Domain::Vram, size)))
    }

    /// `size` bytes at a multiple of `align` (a power of two) that the title writes and the GPU reads at the same
    /// address until the allocator is reset: its address.
    pub fn allocate(&self, size: u64, align: u64) -> windows::core::Result<u64> {
        let _scope = owner_scope(Owner::GpuObjects);
        self.blocks.lock().unwrap_or_else(|e| e.into_inner()).take(&self.device, size, align)
    }

    /// A timestamp query of its own until the allocator is reset: its heap and index.
    pub fn stamp(&self) -> windows::core::Result<(ID3D12QueryHeap, u32)> {
        let _scope = owner_scope(Owner::GpuObjects);
        let mut s = self.stamps.lock().unwrap_or_else(|e| e.into_inner());
        let (heap, index) = ((s.used / STAMPS) as usize, s.used % STAMPS);
        if heap == s.heaps.len() {
            let gpu = &self.device.inner.gpu.device;
            let kind = if self.kind == Kind::Dma {
                if !super::timing::copy_queue_timestamps(gpu) {
                    return Err(windows::core::Error::new(
                        windows::core::HRESULT(super::com::E_NOTIMPL),
                        "the host has no timestamps on copy queues",
                    ));
                }
                D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP
            } else {
                D3D12_QUERY_HEAP_TYPE_TIMESTAMP
            };
            let mut h: Option<ID3D12QueryHeap> = None;
            // SAFETY: a valid device and description.
            unsafe { gpu.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: kind, Count: STAMPS, NodeMask: 0 }, &mut h)? };
            s.heaps.push(h.ok_or_else(|| windows::core::Error::from(windows::core::HRESULT(super::com::E_FAIL)))?);
        }
        s.used += 1;
        Ok((s.heaps[heap].clone(), index))
    }
}

type This = *mut Com<Allocator>;

impl Class for Allocator {
    const IFACE: Iface = Iface::CommandAllocator;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![("Reset", reset as *const () as usize), ("SetAllocatorCallbackX", set_callback as *const () as usize)]
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.device.clone().into())
    }

    fn named(&self, name: &[u16]) {
        super::device::name_host(&self.host, name);
    }
}

/// `SetAllocatorCallbackX(callback, context)`: the console calls it as the allocator's memory
/// grows; the host's allocators grow on their own.
unsafe extern "system" fn set_callback(_: This, _callback: *const c_void, _context: u64) {}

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
                // SAFETY: as above.
                unsafe { (*p).inner.gather.lock().unwrap_or_else(|e| e.into_inner()).rewind() };
                // SAFETY: as above.
                unsafe { (*p).inner.free_loose() };
                // SAFETY: as above.
                unsafe { (*p).inner.free_clears() };
                // SAFETY: as above.
                unsafe { (*p).inner.stamps.lock().unwrap_or_else(|e| e.into_inner()).used = 0 };
                // SAFETY: as above.
                unsafe { (*p).inner.calls.lock().unwrap_or_else(|e| e.into_inner()).harvest() };
                // SAFETY: as above.
                unsafe {
                    let kind = format!("{:?}", (*p).inner.kind);
                    (*p).inner.probes.lock().unwrap_or_else(|e| e.into_inner()).harvest(&kind)
                };
                // SAFETY: as above.
                unsafe { (*p).inner.blocks.lock().unwrap_or_else(|e| e.into_inner()).rewind() };
                S_OK
            }
            Err(e) => e.code().0,
        }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "ID3D12CommandAllocator::Reset", || format!("p = {:?}", p))
}
