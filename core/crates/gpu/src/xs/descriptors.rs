//! Descriptor heaps and the views written into them. On the console a descriptor is bytes in
//! memory at a plain pointer (the CPU handle), in the console's sizes, and titles copy and even
//! write them themselves. So a console heap is title memory, and a view is a record the Core
//! writes into it: what resource and which view. The host view is made from the record when a
//! list uses it, and cached on the resource.
//!
//! Render target and depth views are done here. Constant buffer, shader resource, unordered access
//! and sampler views are the console's own descriptors instead, written by the device from
//! [`super::views`].

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_UNKNOWN};
use xsemu_memory::title_alloc::{self, ALLOCATOR_D3D, MemoryType, Pages};
use xsemu_memory::{PAGE, Protect, Region};
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use super::abi::Iface;
use super::com::{Class, Com, ComPtr, Unknown};
use super::device::{DESCRIPTOR_SIZES, Device};
use super::heaps::Bindless;
use super::resource::{Chunk, Held, Resource};

pub const RTV: u32 = 2;
pub const DSV: u32 = 3;

const MAGIC: u32 = u32::from_le_bytes(*b"XSvw");

/// What the Core writes at a render target or depth view's handle (64 bytes, inside the console's
/// 112 and 128). Position-independent, so a title's byte copy of it stays valid.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewRecord {
    magic: u32,
    pub kind: u32,
    pub resource: u64,
    pub serial: u64,
    pub has_desc: u32,
    _pad: u32,
    /// The view description as given (24 bytes for both view kinds).
    pub desc: [u8; 24],
}

impl ViewRecord {
    pub fn new(kind: u32, resource: u64, serial: u64, desc: Option<[u8; 24]>) -> ViewRecord {
        ViewRecord { magic: MAGIC, kind, resource, serial, has_desc: desc.is_some() as u32, _pad: 0, desc: desc.unwrap_or([0; 24]) }
    }

    /// # Safety
    /// `at` points to a descriptor of `kind`'s console size.
    pub unsafe fn write(&self, at: u64) {
        // SAFETY: the caller's contract; a record is smaller than either descriptor size.
        unsafe { std::ptr::write_unaligned(at as *mut ViewRecord, *self) }
    }

    /// Whether this record is a null view (no resource): commands through it do nothing.
    pub fn is_null(&self) -> bool {
        self.resource == 0
    }

    /// The record at a handle, if one of ours of `kind` is there.
    ///
    /// # Safety
    /// `at` points to a readable descriptor of `kind`'s console size.
    pub unsafe fn read(at: u64, kind: u32) -> Option<ViewRecord> {
        // SAFETY: the caller's contract.
        let r = unsafe { std::ptr::read_unaligned(at as *const ViewRecord) };
        (r.magic == MAGIC && r.kind == kind).then_some(r)
    }
}

/// A host CPU descriptor the Core made for a view: its slot in [`HostViews`].
#[derive(Clone, Copy, Debug)]
pub struct HostView {
    kind: u32,
    slot: u32,
    pub handle: D3D12_CPU_DESCRIPTOR_HANDLE,
}

const PER_HEAP: u32 = 256;

struct Slots {
    heaps: Vec<(ID3D12DescriptorHeap, Charge)>,
    free: Vec<u32>,
    next: u32,
    stride: u32,
}

/// Host render target and depth views, in growing non-shader-visible heaps of 256.
pub struct HostViews {
    rtv: Mutex<Slots>,
    dsv: Mutex<Slots>,
    /// Null render target views, one per description.
    null_rtvs: Mutex<Vec<([u8; 24], D3D12_CPU_DESCRIPTOR_HANDLE)>>,
}

// SAFETY: descriptor heaps are free-threaded; the slots are mutex-guarded.
unsafe impl Send for HostViews {}
// SAFETY: as above.
unsafe impl Sync for HostViews {}

impl HostViews {
    pub fn new(device: &ID3D12Device) -> HostViews {
        // SAFETY: plain queries.
        let stride = |t| unsafe { device.GetDescriptorHandleIncrementSize(t) };
        let slots = |t| Mutex::new(Slots { heaps: Vec::new(), free: Vec::new(), next: 0, stride: stride(t) });
        HostViews {
            rtv: slots(D3D12_DESCRIPTOR_HEAP_TYPE_RTV),
            dsv: slots(D3D12_DESCRIPTOR_HEAP_TYPE_DSV),
            null_rtvs: Mutex::new(Vec::new()),
        }
    }

    fn slots(&self, kind: u32) -> &Mutex<Slots> {
        if kind == RTV { &self.rtv } else { &self.dsv }
    }

    pub fn alloc(&self, device: &ID3D12Device, kind: u32) -> windows::core::Result<HostView> {
        let _scope = owner_scope(Owner::GpuObjects);
        let mut s = self.slots(kind).lock().unwrap_or_else(|e| e.into_inner());
        let slot = match s.free.pop() {
            Some(i) => i,
            None => {
                if s.next == s.heaps.len() as u32 * PER_HEAP {
                    let t = if kind == RTV { D3D12_DESCRIPTOR_HEAP_TYPE_RTV } else { D3D12_DESCRIPTOR_HEAP_TYPE_DSV };
                    // SAFETY: a valid device and description.
                    let heap: ID3D12DescriptorHeap = unsafe {
                        device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                            Type: t,
                            NumDescriptors: PER_HEAP,
                            ..Default::default()
                        })?
                    };
                    let c = charge(Owner::GpuDescriptors, Domain::Vram, u64::from(PER_HEAP * s.stride));
                    s.heaps.push((heap, c));
                }
                s.next += 1;
                s.next - 1
            }
        };
        let (heap, _) = &s.heaps[(slot / PER_HEAP) as usize];
        // SAFETY: a valid heap.
        let start = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
        let handle = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + ((slot % PER_HEAP) * s.stride) as usize };
        Ok(HostView { kind, slot, handle })
    }

    /// A host null render target view of the description `desc` (the PC's layout), or of a 2D RGBA8 target when the
    /// title gave none: an unused output slot that discards what's written to it. A format the host doesn't render to
    /// is the one its textures are stored in (`dxgi::rendered_as`), as the pipeline's is.
    pub fn null_rtv(&self, device: &ID3D12Device, desc: Option<[u8; 24]>) -> windows::core::Result<D3D12_CPU_DESCRIPTOR_HANDLE> {
        let _scope = owner_scope(Owner::GpuObjects);
        let mut key = [0u8; 24];
        key[..8].copy_from_slice(&[28u32.to_le_bytes(), 4u32.to_le_bytes()].concat());
        let mut key = desc.unwrap_or(key);
        let format = u32::from_le_bytes(key[..4].try_into().expect("4 bytes"));
        if let Some(host) = crate::formats::dxgi::rendered_as(format) {
            key[..4].copy_from_slice(&host.to_le_bytes());
        }
        let mut nulls = self.null_rtvs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, h)) = nulls.iter().find(|(k, _)| *k == key) {
            return Ok(*h);
        }
        let v = self.alloc(device, RTV)?;
        // SAFETY: a valid descriptor slot; the description is the view's own bytes, in the PC layout.
        unsafe {
            let d = std::ptr::read_unaligned(key.as_ptr().cast::<D3D12_RENDER_TARGET_VIEW_DESC>());
            device.CreateRenderTargetView(None, Some(&d), v.handle);
        }
        nulls.push((key, v.handle));
        Ok(v.handle)
    }

    pub fn free(&self, v: HostView) {
        let _scope = owner_scope(Owner::GpuObjects);
        self.slots(v.kind).lock().unwrap_or_else(|e| e.into_inner()).free.push(v.slot);
    }
}

/// The host view a console render target or depth view handle names, made on first use and kept
/// on the resource. `None` when the handle holds no view of ours or its resource is gone.
///
/// # Safety
/// `handle` points to a readable descriptor of `kind`'s console size.
pub unsafe fn host_view(handle: u64, kind: u32) -> Option<(ComPtr<Resource>, D3D12_CPU_DESCRIPTOR_HANDLE)> {
    let _scope = owner_scope(Owner::GpuObjects);
    // SAFETY: the caller's contract.
    let record = unsafe { ViewRecord::read(handle, kind) }?;
    let resource = Resource::live(record.resource, record.serial)?;
    let key = if record.has_desc != 0 { record.desc } else { [0xff; 24] };
    let r = &resource.inner;
    let mut views = r.views.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, _, v)) = views.iter().find(|(k, d, _)| *k == kind && *d == key) {
        let h = v.handle;
        drop(views);
        return Some((resource, h));
    }
    let gpu = &r.device.inner.gpu.device;
    let v = r.device.inner.views.alloc(gpu, kind).ok()?;
    // SAFETY: a valid resource and descriptor slot; the description is the view's own bytes, in
    // the PC layout both kinds share with the console.
    unsafe {
        if kind == RTV {
            let d = (record.has_desc != 0).then(|| std::ptr::read_unaligned(record.desc.as_ptr().cast::<D3D12_RENDER_TARGET_VIEW_DESC>()));
            let d = d.map(|d| D3D12_RENDER_TARGET_VIEW_DESC { Format: target_format(d.Format, &r.desc), ..d });
            gpu.CreateRenderTargetView(r.host(), d.as_ref().map(|d| d as *const _), v.handle);
        } else {
            let d = (record.has_desc != 0).then(|| std::ptr::read_unaligned(record.desc.as_ptr().cast::<D3D12_DEPTH_STENCIL_VIEW_DESC>()));
            let d = depth_view(d, &r.desc);
            gpu.CreateDepthStencilView(r.host(), Some(&d), v.handle);
        }
    }
    views.push((kind, key, v));
    let h = v.handle;
    drop(views);
    Some((resource, h))
}

/// A render target view's format: the host's for a view in the format of a texture stored in a wider one
/// ([`super::resource::rendered_as`]), else the title's.
fn target_format(view: DXGI_FORMAT, console: &D3D12_RESOURCE_DESC) -> DXGI_FORMAT {
    match super::resource::rendered_as(console) {
        Some(host) if view == console.Format => DXGI_FORMAT(host as i32),
        _ => view,
    }
}

/// A depth-stencil view's description, in the console resource's format where the title gave
/// none: the host makes depth resources typeless, and a typeless resource's views name a format. A depth format the
/// host lacks is the one its textures are stored in (`dxgi::host_depth`).
fn depth_view(given: Option<D3D12_DEPTH_STENCIL_VIEW_DESC>, console: &D3D12_RESOURCE_DESC) -> D3D12_DEPTH_STENCIL_VIEW_DESC {
    let host = |f: DXGI_FORMAT| DXGI_FORMAT(crate::formats::dxgi::host_depth(f.0 as u32) as i32);
    let format = host(console.Format);
    if let Some(d) = given {
        return D3D12_DEPTH_STENCIL_VIEW_DESC { Format: if d.Format == DXGI_FORMAT_UNKNOWN { format } else { host(d.Format) }, ..d };
    }
    let array = u32::from(console.DepthOrArraySize);
    let (dimension, anonymous) = match (console.Dimension, console.SampleDesc.Count > 1, array > 1) {
        (D3D12_RESOURCE_DIMENSION_TEXTURE1D, _, false) => {
            (D3D12_DSV_DIMENSION_TEXTURE1D, D3D12_DEPTH_STENCIL_VIEW_DESC_0 { Texture1D: D3D12_TEX1D_DSV { MipSlice: 0 } })
        }
        (D3D12_RESOURCE_DIMENSION_TEXTURE1D, _, true) => (
            D3D12_DSV_DIMENSION_TEXTURE1DARRAY,
            D3D12_DEPTH_STENCIL_VIEW_DESC_0 { Texture1DArray: D3D12_TEX1D_ARRAY_DSV { MipSlice: 0, FirstArraySlice: 0, ArraySize: array } },
        ),
        (_, true, false) => {
            (D3D12_DSV_DIMENSION_TEXTURE2DMS, D3D12_DEPTH_STENCIL_VIEW_DESC_0 { Texture2DMS: D3D12_TEX2DMS_DSV::default() })
        }
        (_, true, true) => (
            D3D12_DSV_DIMENSION_TEXTURE2DMSARRAY,
            D3D12_DEPTH_STENCIL_VIEW_DESC_0 { Texture2DMSArray: D3D12_TEX2DMS_ARRAY_DSV { FirstArraySlice: 0, ArraySize: array } },
        ),
        (_, false, false) => {
            (D3D12_DSV_DIMENSION_TEXTURE2D, D3D12_DEPTH_STENCIL_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_DSV { MipSlice: 0 } })
        }
        (_, false, true) => (
            D3D12_DSV_DIMENSION_TEXTURE2DARRAY,
            D3D12_DEPTH_STENCIL_VIEW_DESC_0 { Texture2DArray: D3D12_TEX2D_ARRAY_DSV { MipSlice: 0, FirstArraySlice: 0, ArraySize: array } },
        ),
    };
    D3D12_DEPTH_STENCIL_VIEW_DESC { Format: format, ViewDimension: dimension, Flags: D3D12_DSV_FLAG_NONE, Anonymous: anonymous }
}

/// A console descriptor heap: title memory of `count` descriptors at the console's size.
#[repr(C)]
pub struct DescriptorHeap {
    pub desc: D3D12_DESCRIPTOR_HEAP_DESC,
    /// A shader-visible heap's memory opened for the GPU and mapped in the address directory, so a
    /// translated program reads the descriptors a table names from the title's own bytes; before
    /// `memory`, so the host heap goes before the memory under it. Memory from a section keeps its
    /// pages in the directory through the [`Held`] guard.
    _reachable: Option<(Option<Held>, Arc<Chunk>)>,
    memory: Arc<HeapMemory>,
    device: ComPtr<Device>,
}

/// A heap's memory and, for a shader-visible CBV/SRV/UAV or sampler heap, the bytes its host
/// mirror was last made from. Titles write descriptors inline, so the mirror follows the memory:
/// the memory is watched for writes, and [`HeapMemory::sync`] re-mirrors the slots that changed.
pub struct HeapMemory {
    backing: Backing,
    /// The descriptors' bytes (a region of the Core's own is rounded up to 64 KiB).
    bytes: usize,
    stride: usize,
    sampler: bool,
    /// What the mirror was made from; none for a heap with no mirror.
    seen: Option<Mutex<Seen>>,
}

/// Where a heap's bytes are: from the title's allocator, as the console's d3d12 takes them, or in
/// a region of the Core's own when the title's allocator gives none (or none below 4 GiB for a
/// shader-visible heap).
enum Backing {
    Title(title_alloc::Block),
    /// Visible to the GPU while it lives when shader-visible, given back before the region.
    Own {
        _visible: Option<xsemu_memory::gpu_visible::Granted>,
        region: Region,
    },
}

impl Backing {
    /// `bytes` of descriptor memory: from the title's allocator, with the D3D allocator id and the
    /// descriptor heap object type, as the console's d3d12 asks, starting on a page, which write
    /// tracking reads by; a shader-visible heap's below 4 GiB, since the console names its tables
    /// by a 32-bit user SGPR. Else a region of the Core's own, committed, watched for writes when
    /// `mirrored`.
    fn new(bytes: usize, shader_visible: bool, mirrored: bool) -> std::io::Result<Backing> {
        let attributes = if shader_visible {
            title_alloc::attributes(DESCRIPTOR_HEAP_OBJECT, Pages::K64, ALLOCATOR_D3D, 16, MemoryType::GraphicsWriteCombine, true)
        } else {
            title_alloc::attributes(DESCRIPTOR_HEAP_OBJECT, Pages::K4, ALLOCATOR_D3D, 0, MemoryType::HeapCacheable, false)
        };
        if let Some(block) = title_alloc::alloc(bytes, attributes)
            && block.base().is_multiple_of(PAGE as u64)
            && (!shader_visible || block.base() + bytes as u64 <= 1 << 32)
        {
            return Ok(Backing::Title(block));
        }
        let len = bytes.next_multiple_of(0x10000);
        let mut region = if shader_visible {
            Region::reserve_below(u32::MAX.into(), len, Owner::TitleGraphics, mirrored).map_err(|e| {
                eprintln!("xsemu-core: d3d12_xs: no room below 4 GiB for a shader-visible descriptor heap of {len:#x} bytes: {e}");
                std::io::Error::from(std::io::ErrorKind::OutOfMemory)
            })?
        } else {
            Region::reserve(None, len, Owner::TitleGraphics)?
        };
        region.commit(0, len, Protect::ReadWrite)?;
        let visible = shader_visible.then(|| xsemu_memory::gpu_visible::grant(region.base()..region.base() + len as u64));
        Ok(Backing::Own { _visible: visible, region })
    }

    fn base(&self) -> u64 {
        match self {
            Backing::Title(block) => block.base(),
            Backing::Own { region, .. } => region.base(),
        }
    }
}

impl Drop for HeapMemory {
    fn drop(&mut self) {
        if let Backing::Title(block) = &self.backing
            && self.seen.is_some()
        {
            xsemu_memory::watch::disarm(block.base(), self.bytes as u64);
            Owed::get().remove(block.base(), self.bytes as u64);
        }
    }
}

/// The pages of watched title-memory heaps that another reader of the process-wide write watch
/// took first (texture fills take every written page at once): each heap's sync takes them from
/// here with its own.
struct Owed {
    /// Each watched heap's first page and end.
    heaps: BTreeMap<u64, u64>,
    pages: BTreeSet<u64>,
}

impl Owed {
    fn get() -> std::sync::MutexGuard<'static, Owed> {
        static OWED: Mutex<Owed> = Mutex::new(Owed { heaps: BTreeMap::new(), pages: BTreeSet::new() });
        OWED.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn pages(base: u64, bytes: u64) -> std::ops::Range<u64> {
        base & !(PAGE as u64 - 1)..base + bytes
    }

    fn add(&mut self, base: u64, bytes: u64) {
        let pages = Self::pages(base, bytes);
        self.heaps.insert(pages.start, pages.end);
    }

    fn remove(&mut self, base: u64, bytes: u64) {
        let pages = Self::pages(base, bytes);
        self.heaps.remove(&pages.start);
        let gone: Vec<u64> = self.pages.range(pages).copied().collect();
        for at in gone {
            self.pages.remove(&at);
        }
    }

    fn take(&mut self, base: u64, bytes: u64, into: &mut Vec<u64>) {
        let taken: Vec<u64> = self.pages.range(Self::pages(base, bytes)).copied().collect();
        for at in taken {
            self.pages.remove(&at);
            into.push(at);
        }
    }
}

/// Every page written under the write watch, for a reader that takes them all at once: those in a
/// watched heap are kept for its next sync, in the same step, so a sync that finds the watch
/// already drained waits here and finds them owed.
pub fn take_all_written() -> BTreeSet<u64> {
    let mut owed = Owed::get();
    let pages: BTreeSet<u64> = xsemu_memory::watch::take_all_written().into_iter().collect();
    let heaps: Vec<(u64, u64)> = owed.heaps.iter().map(|(&a, &b)| (a, b)).collect();
    for (start, end) in heaps {
        owed.pages.extend(pages.range(start..end));
    }
    pages
}

/// The object type the console's d3d12 gives a descriptor heap's memory in `XMemAlloc`'s
/// attributes: titles' hooks test it to hand a heap a block of their own.
const DESCRIPTOR_HEAP_OBJECT: u16 = 4;

/// A mirrored heap's bytes as its mirror last saw them, and which slots it has mirrored at all: a
/// slot the title first writes with bytes that happen to be the starting zeros is still new.
struct Seen {
    bytes: Vec<u8>,
    mirrored: Vec<u64>,
}

impl Seen {
    fn new(bytes: usize, slots: usize) -> Seen {
        Seen { bytes: vec![0; bytes], mirrored: vec![0; slots.div_ceil(64)] }
    }

    /// Marks slot `i` mirrored; whether it already was.
    fn mark(&mut self, i: usize) -> bool {
        let (word, bit) = (i / 64, 1u64 << (i % 64));
        let was = self.mirrored[word] & bit != 0;
        self.mirrored[word] |= bit;
        was
    }
}

/// Console heap types: CBV/SRV/UAV, sampler, and the unbounded sampler heap.
const CBV_SRV_UAV: i32 = 0;
const SAMPLER: i32 = 1;
const UNBOUNDED_SAMPLER: i32 = 4;

impl Drop for DescriptorHeap {
    fn drop(&mut self) {
        if let Some(seen) = &self.memory.seen {
            // Under the lock, so a sync in flight can't mirror into a range that's handed on.
            let _seen = seen.lock().unwrap_or_else(|e| e.into_inner());
            self.device.inner.bindless.remove_heap(self.memory.base(), self.memory.sampler);
        }
    }
}

impl DescriptorHeap {
    pub fn new(device: ComPtr<Device>, desc: D3D12_DESCRIPTOR_HEAP_DESC) -> std::io::Result<DescriptorHeap> {
        let _scope = owner_scope(Owner::GpuObjects);
        let stride = DESCRIPTOR_SIZES.get(desc.Type.0 as usize).copied().unwrap_or(0) as usize;
        if stride == 0 || desc.NumDescriptors == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        let bytes = stride * desc.NumDescriptors as usize;
        let shader_visible = desc.Flags.0 & D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE.0 != 0;
        let mirrored = shader_visible && matches!(desc.Type.0, CBV_SRV_UAV | SAMPLER | UNBOUNDED_SAMPLER);
        let backing = Backing::new(bytes, shader_visible, mirrored)?;
        let sampler = desc.Type.0 != CBV_SRV_UAV;
        if mirrored && device.inner.bindless.add_heap(backing.base(), desc.NumDescriptors, stride as u32, sampler).is_none() {
            return Err(std::io::Error::from(std::io::ErrorKind::OutOfMemory));
        }
        let memory = Arc::new(HeapMemory {
            backing,
            bytes,
            stride,
            sampler,
            seen: mirrored.then(|| Mutex::new(Seen::new(bytes, desc.NumDescriptors as usize))),
        });
        let _reachable = if shader_visible {
            let d = &device.inner;
            let (base, len) = (memory.base(), memory.bytes as u64);
            d.chunks
                .open(&d.gpu.device, &d.bindless, base, len)
                .and_then(|(chunk, into)| Ok((chunk.hold(base, len, into)?, chunk)))
                .inspect_err(|e| {
                    eprintln!(
                        "xsemu-core: d3d12_xs: a shader-visible descriptor heap at {:#x} isn't reachable by address, so programs read its tables as zeros: {e}",
                        memory.base()
                    )
                })
                .ok()
        } else {
            None
        };
        // Opening the memory for the GPU can mark its pages written; the title hasn't been given the
        // heap yet, so whatever is marked now isn't its. A title block is watched from here on.
        if mirrored {
            match &memory.backing {
                Backing::Title(block) => {
                    Owed::get().add(block.base(), memory.bytes as u64);
                    xsemu_memory::watch::arm(block.base(), memory.bytes as u64);
                }
                Backing::Own { .. } => {
                    if let Err(e) = memory.take_written(&mut Vec::new()) {
                        eprintln!("xsemu-core: d3d12_xs: a new descriptor heap's written pages: {e}");
                    }
                }
            }
            // Only now do submits sync it: one on another thread before would mirror every slot from those pages.
            device.inner.mirrored_heaps.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(&memory));
        }
        Ok(DescriptorHeap { desc, _reachable, memory, device })
    }

    /// The heap's first descriptor's address, its handle for the CPU and (shader visible) the GPU.
    pub fn start(&self) -> u64 {
        self.memory.base()
    }

    pub fn is_sampler(&self) -> bool {
        self.desc.Type.0 != CBV_SRV_UAV
    }

    pub fn shader_visible(&self) -> bool {
        self.desc.Flags.0 & D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE.0 != 0
    }
}

impl HeapMemory {
    /// Brings the host mirror up to date: the `stale` slots in this heap whatever their bytes, and
    /// the slots the title changed since the last sync, found on the pages written since then and
    /// compared with what the mirror was made from. Holding the heap's lock throughout, so the heap
    /// can't go while it's synced.
    pub fn sync(&self, bindless: &Bindless, stale: &[u64], pages: &mut Vec<u64>) {
        let Some(seen) = &self.seen else { return };
        let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
        let base = self.base();
        let slots = base..base + self.bytes as u64;
        let first = stale.partition_point(|&a| a < slots.start);
        let started = super::activity::on().then(std::time::Instant::now);
        for &address in stale[first..].iter().take_while(|&&a| a < slots.end) {
            let start = (address - base) as usize;
            if start.is_multiple_of(self.stride) {
                let mut now = [0u8; 32];
                let now = &mut now[..self.stride];
                // SAFETY: a slot of this heap, read as below.
                unsafe { std::ptr::copy_nonoverlapping(address as *const u8, now.as_mut_ptr(), now.len()) };
                self.mirror(bindless, address, now);
                seen.mark(start / self.stride);
                seen.bytes[start..start + self.stride].copy_from_slice(now);
            }
        }
        if let Some(started) = started {
            super::activity::add(super::activity::Count::SyncStaleNs, started.elapsed().as_nanos() as u64);
        }
        pages.clear();
        if let Err(e) = super::activity::timed(super::activity::Count::SyncTakeNs, || self.take_written(pages)) {
            eprintln!("xsemu-core: d3d12_xs: a descriptor heap's written pages: {e}");
            return;
        }
        let started = super::activity::on().then(std::time::Instant::now);
        let mut now = [0u8; PAGE];
        for &page in pages.iter() {
            let start = (page - base) as usize;
            if start >= self.bytes {
                continue;
            }
            let end = (start + PAGE).min(self.bytes);
            let now = &mut now[..end - start];
            // SAFETY: committed bytes of this heap. The title may be writing them as they're read;
            // its write marks the page again, so the next sync reads it once more.
            unsafe { std::ptr::copy_nonoverlapping(page as *const u8, now.as_mut_ptr(), now.len()) };
            for offset in (0..now.len()).step_by(self.stride) {
                let slot = &now[offset..offset + self.stride];
                let fresh = !seen.mark((start + offset) / self.stride);
                if fresh || slot != &seen.bytes[start + offset..start + offset + self.stride] {
                    super::activity::add(super::activity::Count::SlotsWritten, 1);
                    if !self.sampler && super::activity::on() {
                        let w = words(slot);
                        if super::translate::holds_image(&w) {
                            super::activity::image_slot_written(&w);
                        }
                    }
                    self.mirror(bindless, page + offset as u64, slot);
                }
            }
            seen.bytes[start..end].copy_from_slice(now);
        }
        if let Some(started) = started {
            super::activity::add(super::activity::Count::SyncPagesNs, started.elapsed().as_nanos() as u64);
        }
    }

    fn base(&self) -> u64 {
        self.backing.base()
    }

    /// Appends the pages written since the last time, as [`Region::take_written`].
    fn take_written(&self, pages: &mut Vec<u64>) -> std::io::Result<()> {
        match &self.backing {
            Backing::Title(block) => {
                pages.extend(xsemu_memory::watch::take_written(block.base(), self.bytes as u64));
                Owed::get().take(block.base(), self.bytes as u64, pages);
                pages.sort_unstable();
                pages.dedup();
                Ok(())
            }
            Backing::Own { region, .. } => region.take_written(pages),
        }
    }

    fn mirror(&self, bindless: &Bindless, address: u64, slot: &[u8]) {
        if self.sampler {
            bindless.mirror_sampler(address, &words(slot));
        } else {
            bindless.mirror(address, &words(slot));
        }
    }
}

/// A slot's bytes as the dwords of its descriptor.
fn words<const N: usize>(slot: &[u8]) -> [u32; N] {
    std::array::from_fn(|i| u32::from_le_bytes(slot[4 * i..4 * i + 4].try_into().unwrap()))
}

type This = *mut Com<DescriptorHeap>;

fn this<'a>(p: This) -> &'a DescriptorHeap {
    // SAFETY: the table only reaches these functions through our heaps.
    unsafe { &(*p).inner }
}

impl Class for DescriptorHeap {
    const IFACE: Iface = Iface::DescriptorHeap;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![
            ("GetDesc", get_desc as *const () as usize),
            ("GetCPUDescriptorHandleForHeapStart", cpu_start as *const () as usize),
            ("GetGPUDescriptorHandleForHeapStart", gpu_start as *const () as usize),
            ("GetSamplerBorderColorTableX", border_colors as *const () as usize),
        ]
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.device.clone().into())
    }
}

unsafe extern "system" fn get_desc(p: This, out: *mut D3D12_DESCRIPTOR_HEAP_DESC) {
    if !out.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *out = this(p).desc };
    }
}

/// 8-byte struct returns, in RAX: the handle is the heap's address, for the CPU and (shader
/// visible) the GPU alike.
unsafe extern "system" fn cpu_start(p: This) -> u64 {
    this(p).memory.base()
}

unsafe extern "system" fn gpu_start(p: This) -> u64 {
    let h = this(p);
    if h.shader_visible() { h.memory.base() } else { 0 }
}

/// The console's per-heap sampler border colour table: this heap has none, so samplers get the
/// standard border colours.
unsafe extern "system" fn border_colors(_: This) -> u32 {
    0
}

/// `CreateRenderTargetView` / `CreateDepthStencilView` on the device: writes the record.
///
/// # Safety
/// `resource` is null or a live object; `desc` is null or a view description; `handle` points to a
/// writable descriptor of `kind`'s console size.
pub unsafe fn write_view(kind: u32, resource: *mut c_void, desc: *const c_void, handle: u64) {
    // SAFETY: the caller's contract: 24 bytes of view description.
    let d = (!desc.is_null()).then(|| unsafe { std::ptr::read_unaligned(desc.cast::<[u8; 24]>()) });
    // SAFETY: the caller's contract.
    let record = match unsafe { super::com::downcast::<Resource>(resource) } {
        Some(r) => ViewRecord::new(kind, r as *const Com<Resource> as u64, r.inner.serial, d),
        None => {
            if !resource.is_null() {
                eprintln!(
                    "xsemu-core: d3d12_xs: a {} view of no resource of ours; the descriptor is a null view",
                    if kind == RTV { "render target" } else { "depth" }
                );
            }
            ViewRecord::new(kind, 0, 0, d)
        }
    };
    // SAFETY: the caller's contract.
    unsafe { record.write(handle) };
}
