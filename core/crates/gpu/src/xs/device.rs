//! The console device (`ID3D12Device` in the console's order, up to Device11). It wraps the host
//! device; this file holds what a device is and the methods that only describe it. The creation
//! methods arrive with the classes they make.

use std::ffi::c_void;
use std::sync::{Arc, Mutex, Weak};

use windows::Win32::Graphics::Direct3D12::*;
use xsemu_memory::{Protect, Region};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use super::abi::{Edition, Guid, Iface};
use super::allocator::{Allocator, Kind, Pools};
use super::com::{Class, Com, ComPtr, E_INVALIDARG, E_OUTOFMEMORY, Hresult, S_OK, hand_out};
use super::descriptors::{DSV, DescriptorHeap, HeapMemory, HostViews, RTV, write_view};
use super::entry::CreateDeviceParams;
use super::fence::Fence;
use super::frame::Frames;
use super::heaps::{Bindless, HEAP_DESCRIPTORS};
use super::list::{DmaList, GraphicsList};
use super::pacing::{EVENTS, ORIGIN};
use super::queue::{Queue, QueueDesc, QueueDescX};
use super::resource::{Chunks, Resource, host_desc, register};
use super::signature::RootSignature;
use super::views::{self, CbvDesc, SamplerDesc, SamplerDesc2, SamplerDescX, SrvDesc, UavDesc, Viewed};
use crate::device::Gpu;

/// Descriptor sizes on the console, by heap type: CBV/SRV/UAV, sampler, RTV, DSV, unbounded
/// sampler. Titles compute handles with them (and may assume them), so they are the console's,
/// whatever the host's are.
pub const DESCRIPTOR_SIZES: [u32; 5] = [32, 16, 112, 128, 16];
const _: () = {
    use xsemu_shader::binding::{RESOURCE_STRIDE, SAMPLER_STRIDE};
    assert!(DESCRIPTOR_SIZES[0] == RESOURCE_STRIDE && DESCRIPTOR_SIZES[1] == SAMPLER_STRIDE && DESCRIPTOR_SIZES[4] == SAMPLER_STRIDE);
};

/// The device's fields the title's inlined code reads, at +0x10 (the device object is 0x58 bytes).
#[repr(C)]
pub struct DeviceFields {
    /// Address of a zeroed constant buffer the title's inlined CBV writes use for a null view.
    pub null_constant_buffer: u64,
    /// The first byte is the out-of-line flag: non-zero sends a title built without
    /// `D3DCOMPILE_NO_DEBUG` through the table for CBV writes and descriptor copies.
    pub reserved: [u32; 16],
}

#[repr(C)]
pub struct Device {
    pub fields: DeviceFields,
    pub gpu: Arc<Gpu>,
    pub params: CreateDeviceParams,
    pub raytracing: bool,
    /// The table generation of the title's queues and lists.
    pub edition: Edition,
    pub lists: Pools,
    pub chunks: Chunks,
    pub views: HostViews,
    /// The bindless heap and the address directory translated shaders reach title memory through.
    pub bindless: Arc<Bindless>,
    pub frames: Frames,
    /// The shader-visible heaps whose mirrors follow their memory, synced before each submit.
    pub mirrored_heaps: Mutex<Vec<Weak<HeapMemory>>>,
    /// One sync at a time, from taking the stale slots to the last heap, so a submit on another
    /// queue waits until the mirror is current.
    syncing: Mutex<()>,
    _null_constant_buffer: Region,
}

const _: () = assert!(size_of::<DeviceFields>() == 0x58 - 0x10);

impl Device {
    /// Brings every mirrored heap's host descriptors up to date with what the title wrote into
    /// it, however it wrote it (the device's view methods, descriptor copies or its own stores),
    /// and with the resources its descriptors name.
    pub fn sync_descriptors(&self) {
        let _scope = owner_scope(Owner::TitleGraphics);
        let _one = self.syncing.lock().unwrap_or_else(|e| e.into_inner());
        let heaps: Vec<_> = {
            let mut list = self.mirrored_heaps.lock().unwrap_or_else(|e| e.into_inner());
            list.retain(|h| h.strong_count() > 0);
            list.iter().filter_map(Weak::upgrade).collect()
        };
        let stale = self.bindless.take_stale();
        let mut pages = Vec::new();
        for heap in heaps {
            heap.sync(&self.bindless, &stale, &mut pages);
        }
    }

    pub fn new(gpu: Arc<Gpu>, params: CreateDeviceParams, raytracing: bool, edition: Edition) -> Result<Device, Hresult> {
        let null_cb = (|| {
            let mut r = Region::reserve(None, 0x10000, Owner::TitleGraphics)?;
            r.commit(0, 0x10000, Protect::ReadWrite)?;
            r.protect(0, 0x10000, Protect::Read)?;
            std::io::Result::Ok(r)
        })()
        .map_err(|_| E_OUTOFMEMORY)?;
        let mut reserved = [0; 16];
        reserved[0] = 1;
        let views = HostViews::new(&gpu.device);
        let bindless = Arc::new(Bindless::new(&gpu.device, HEAP_DESCRIPTORS).map_err(|e| e.code().0)?);
        let frames = Frames::new().map_err(|e| e.code().0)?;
        Ok(Device {
            fields: DeviceFields { null_constant_buffer: null_cb.base(), reserved },
            gpu,
            params,
            raytracing,
            edition,
            lists: Pools::default(),
            chunks: Chunks::default(),
            views,
            bindless,
            frames,
            mirrored_heaps: Mutex::new(Vec::new()),
            syncing: Mutex::new(()),
            _null_constant_buffer: null_cb,
        })
    }
}

type This = *mut Com<Device>;

fn this<'a>(p: This) -> &'a Device {
    // SAFETY: the table only reaches these functions through our device objects.
    unsafe { &(*p).inner }
}

impl Class for Device {
    const IFACE: Iface = Iface::Device;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![
            ("GetNodeCount", get_node_count as *const () as usize),
            ("CheckFeatureSupport", check_feature_support as *const () as usize),
            ("GetDescriptorHandleIncrementSize", descriptor_size as *const () as usize),
            ("GetDeviceRemovedReason", removed_reason as *const () as usize),
            ("GetAdapterLuid", adapter_luid as *const () as usize),
            ("CreateCommandQueue", create_queue as *const () as usize),
            ("CreateCommandQueueX", create_queue_x as *const () as usize),
            ("CreateCommandAllocator", create_allocator as *const () as usize),
            ("CreateCommandList", create_list as *const () as usize),
            ("CreateCommandListX", create_list_x as *const () as usize),
            ("CreateCommandList1", create_list1 as *const () as usize),
            ("CreateFence", create_fence as *const () as usize),
            ("CreateCommittedResource", create_committed as *const () as usize),
            ("CreateCommittedResourceX", create_committed as *const () as usize),
            ("CreatePlacedResourceX", create_placed_x as *const () as usize),
            ("GetResourceAllocationInfo", allocation_info as *const () as usize),
            ("CreateDescriptorHeap", create_descriptor_heap as *const () as usize),
            ("CreateRootSignature", create_root_signature as *const () as usize),
            ("CreateRenderTargetView", create_rtv as *const () as usize),
            ("CreateDepthStencilView", create_dsv as *const () as usize),
            ("CreateConstantBufferView", create_cbv as *const () as usize),
            ("CreateShaderResourceView", create_srv as *const () as usize),
            ("CreateUnorderedAccessView", create_uav as *const () as usize),
            ("CreateSampler", create_sampler as *const () as usize),
            ("CreateSamplerX", create_sampler_x as *const () as usize),
            ("CreateSampler2", create_sampler2 as *const () as usize),
            ("CopyDescriptorsSimple", copy_descriptors_simple as *const () as usize),
            ("CopyDescriptors", copy_descriptors as *const () as usize),
            ("SetFrameIntervalX", set_frame_interval as *const () as usize),
            ("ScheduleFrameEventX", schedule_frame_event as *const () as usize),
            ("WaitFrameEventX", wait_frame_event as *const () as usize),
            ("GetFrameStatisticsX", frame_statistics as *const () as usize),
        ]
    }

    fn named(&self, name: &[u16]) {
        name_host(&self.gpu.device, name);
    }
}

/// Gives a host object the title's name, so PIX and debuggers show it.
pub(super) fn name_host<T: windows::core::Interface>(host: &T, name: &[u16]) {
    let mut z = name.to_vec();
    z.push(0);
    if let Ok(o) = host.cast::<windows::Win32::Graphics::Direct3D12::ID3D12Object>() {
        // SAFETY: a NUL-terminated name.
        let _ = unsafe { o.SetName(windows::core::PCWSTR(z.as_ptr())) };
    }
}

unsafe extern "system" fn get_node_count(_: This) -> u32 {
    1
}

/// `CheckFeatureSupport`: the host's answers, in the layouts the console shares with the PC, with
/// ray tracing reported absent while `gpu.raytracing` is off (docs/core/ARCHITECTURE.md, section 8).
unsafe extern "system" fn check_feature_support(p: This, feature: u32, data: *mut c_void, size: u32) -> Hresult {
    let d = this(p);
    // SAFETY: the title's buffer of `size` bytes.
    let r = unsafe { d.gpu.device.CheckFeatureSupport(D3D12_FEATURE(feature as i32), data, size) };
    if let Err(e) = r {
        return e.code().0;
    }
    if D3D12_FEATURE(feature as i32) == D3D12_FEATURE_D3D12_OPTIONS5 && !d.raytracing && size >= 12 {
        // SAFETY: the raytracing tier is the u32 at +8, inside the `size` bytes checked above.
        unsafe { *data.cast::<u8>().add(8).cast::<u32>() = 0 };
    }
    S_OK
}

unsafe extern "system" fn descriptor_size(_: This, kind: u32) -> u32 {
    DESCRIPTOR_SIZES.get(kind as usize).copied().unwrap_or(0)
}

unsafe extern "system" fn removed_reason(p: This) -> Hresult {
    // SAFETY: a valid host device.
    match unsafe { this(p).gpu.device.GetDeviceRemovedReason() } {
        Ok(()) => S_OK,
        Err(e) => e.code().0,
    }
}

/// An 8-byte struct return: in RAX, as a plain C function returns it.
unsafe extern "system" fn adapter_luid(p: This) -> u64 {
    let l = this(p).gpu.luid;
    u64::from(l.LowPart) | (l.HighPart as u32 as u64) << 32
}

/// A new reference to the device a method was called on, for the objects it makes.
fn me(p: This) -> ComPtr<Device> {
    // SAFETY: `p` is our live device.
    unsafe { ComPtr::from_title(p.cast()) }.expect("our device")
}

fn made<T: Class>(object: windows::core::Result<T>, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    match object {
        // SAFETY: the title's IID and out pointer.
        Ok(o) => unsafe { hand_out(o, iid, out) },
        Err(e) => e.code().0,
    }
}

unsafe extern "system" fn create_queue(p: This, desc: *const QueueDesc, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    // SAFETY: the title's description, or null.
    let Some(d) = (unsafe { desc.as_ref() }) else { return E_INVALIDARG };
    let Some(kind) = Kind::from_console(d.kind) else { return E_INVALIDARG };
    made(Queue::new(me(p), kind, d.flags, d.priority), iid, out)
}

unsafe extern "system" fn create_queue_x(p: This, desc: *const QueueDescX, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    // SAFETY: the title's description, or null.
    let Some(d) = (unsafe { desc.as_ref() }) else { return E_INVALIDARG };
    let Some(kind) = Kind::from_console(d.kind) else { return E_INVALIDARG };
    made(Queue::new(me(p), kind, d.flags, 0), iid, out)
}

unsafe extern "system" fn create_allocator(p: This, kind: u32, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    let Some(kind) = Kind::from_console(kind) else { return E_INVALIDARG };
    made(Allocator::new(me(p), kind), iid, out)
}

/// A list of `kind`, recording on `allocator` when there is one.
fn new_list(p: This, kind: u32, allocator: *mut c_void, pipeline: *mut c_void, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    let Some(kind) = Kind::from_console(kind) else { return E_INVALIDARG };
    if !pipeline.is_null() {
        return E_INVALIDARG;
    }
    let device = me(p);
    let allocator = if allocator.is_null() {
        None
    } else {
        // SAFETY: the title's allocator pointer.
        match unsafe { ComPtr::<Allocator>::from_title(allocator) } {
            Some(a) => Some(a),
            None => return E_INVALIDARG,
        }
    };
    let start = |rec: &super::list::Recorder| allocator.map_or(S_OK, |a| rec.reset(a));
    // SAFETY: the title's IID and out pointer.
    unsafe {
        if kind == Kind::Dma {
            let l = DmaList::new(device);
            let hr = start(&l.rec);
            if hr < 0 { hr } else { hand_out(l, iid, out) }
        } else {
            let l = GraphicsList::new(device, kind);
            let hr = start(&l.rec);
            if hr < 0 { hr } else { hand_out(l, iid, out) }
        }
    }
}

unsafe extern "system" fn create_list(
    p: This,
    _node_mask: u32,
    kind: u32,
    allocator: *mut c_void,
    pipeline: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    new_list(p, kind, allocator, pipeline, iid, out)
}

/// `CreateCommandListX`'s description: type, console list flags, node mask, barrier batch size.
#[repr(C)]
pub struct ListDescX {
    pub kind: u32,
    pub flags: u32,
    pub node_mask: u32,
    pub barrier_batch: u32,
}

unsafe extern "system" fn create_list_x(
    p: This,
    desc: *const ListDescX,
    allocator: *mut c_void,
    pipeline: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    // SAFETY: the title's description, or null.
    let Some(d) = (unsafe { desc.as_ref() }) else { return E_INVALIDARG };
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    new_list(p, d.kind, allocator, pipeline, iid, out)
}

/// `CreateCommandList1`: a list made closed, with no allocator yet.
unsafe extern "system" fn create_list1(
    p: This,
    _node_mask: u32,
    kind: u32,
    _flags: u32,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    new_list(p, kind, std::ptr::null_mut(), std::ptr::null_mut(), iid, out)
}

unsafe extern "system" fn create_fence(p: This, initial: u64, flags: u32, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    made(Fence::new(me(p), initial, flags), iid, out)
}

fn hand_resource(r: windows::core::Result<Resource>, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    match r {
        Ok(r) => {
            let r = ComPtr::new(r);
            if !register(&r) {
                return E_OUTOFMEMORY;
            }
            if out.is_null() {
                return super::com::S_FALSE;
            }
            // SAFETY: the title's IID and out pointer.
            unsafe { r.query(iid, out) }
        }
        Err(e) => {
            eprintln!("xsemu-core: d3d12_xs: resource creation failed: {e}");
            e.code().0
        }
    }
}

/// `CreateCommittedResource` and `CreateCommittedResourceX`: the same shape; the console's 0x40-byte
/// description starts with the PC's 0x38 bytes (its DCC options sit in the PC's tail padding and
/// are the console's own).
unsafe extern "system" fn create_committed(
    p: This,
    heap: *const D3D12_HEAP_PROPERTIES,
    heap_flags: u32,
    desc: *const D3D12_RESOURCE_DESC,
    state: u32,
    clear: *const D3D12_CLEAR_VALUE,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    // SAFETY: the title's descriptions, or null.
    let (Some(heap), Some(desc)) = (unsafe { heap.as_ref() }, unsafe { desc.as_ref() }) else { return E_INVALIDARG };
    // SAFETY: as above.
    let clear = unsafe { clear.as_ref() };
    hand_resource(Resource::committed(me(p), *heap, D3D12_HEAP_FLAGS(heap_flags as i32), *desc, state, clear), iid, out)
}

/// `CreatePlacedResourceX(address, desc, state, clear, iid, out)`: a resource at a title address.
unsafe extern "system" fn create_placed_x(
    p: This,
    address: u64,
    desc: *const D3D12_RESOURCE_DESC,
    state: u32,
    clear: *const D3D12_CLEAR_VALUE,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    // SAFETY: the title's description, or null.
    let Some(desc) = (unsafe { desc.as_ref() }) else { return E_INVALIDARG };
    if address == 0 {
        return E_INVALIDARG;
    }
    // SAFETY: as above.
    let clear = unsafe { clear.as_ref() };
    hand_resource(Resource::placed_at(me(p), address, *desc, state, clear), iid, out)
}

/// `GetResourceAllocationInfo`, a 16-byte struct return: the caller's buffer comes first, then the
/// device (the C rule). The host's sizes, until the console's tiling arrives (Phase 7).
unsafe extern "system" fn allocation_info(
    ret: *mut D3D12_RESOURCE_ALLOCATION_INFO,
    p: This,
    _visible: u32,
    count: u32,
    descs: *const D3D12_RESOURCE_DESC,
) -> *mut D3D12_RESOURCE_ALLOCATION_INFO {
    let host: Vec<D3D12_RESOURCE_DESC> = if descs.is_null() {
        Vec::new()
    } else {
        // SAFETY: the title's array of `count` descriptions.
        unsafe { std::slice::from_raw_parts(descs, count as usize) }
            .iter()
            .map(|d| host_desc(d, true, |f| this(p).bindless.typed_uav(f)))
            .collect()
    };
    // SAFETY: a valid device; the caller's return buffer.
    unsafe {
        *ret = this(p).gpu.device.GetResourceAllocationInfo(0, &host);
    }
    ret
}

unsafe extern "system" fn create_descriptor_heap(
    p: This,
    desc: *const D3D12_DESCRIPTOR_HEAP_DESC,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    // SAFETY: the title's description, or null.
    let Some(desc) = (unsafe { desc.as_ref() }) else { return E_INVALIDARG };
    match DescriptorHeap::new(me(p), *desc) {
        // SAFETY: the title's IID and out pointer.
        Ok(h) => unsafe { hand_out(h, iid, out) },
        Err(e) if e.kind() == std::io::ErrorKind::OutOfMemory => E_OUTOFMEMORY,
        Err(_) => E_INVALIDARG,
    }
}

/// `CreateRootSignature(node mask, blob, size, iid, out)`.
unsafe extern "system" fn create_root_signature(
    p: This,
    _node_mask: u32,
    blob: *const c_void,
    size: usize,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    // SAFETY: the title's blob of `size` bytes.
    match unsafe { RootSignature::new(me(p), blob, size) } {
        // SAFETY: the title's IID and out pointer.
        Some(s) => unsafe { hand_out(s, iid, out) },
        None => E_INVALIDARG,
    }
}

unsafe extern "system" fn create_rtv(_: This, resource: *mut c_void, desc: *const c_void, handle: u64) {
    // SAFETY: the title's arguments, in the method's shape.
    unsafe { write_view(RTV, resource, desc, handle) }
}

unsafe extern "system" fn create_dsv(_: This, resource: *mut c_void, desc: *const c_void, handle: u64) {
    // SAFETY: as above.
    unsafe { write_view(DSV, resource, desc, handle) }
}

/// The resource a view names, if it is ours.
///
/// # Safety
/// `resource` is null or a live object.
unsafe fn viewed(resource: *mut c_void, what: &str) -> Option<Viewed> {
    // SAFETY: the caller's contract.
    let r = unsafe { super::com::downcast::<Resource>(resource) };
    if r.is_none() && !resource.is_null() {
        eprintln!("xsemu-core: d3d12_xs: a {what} of no resource of ours; the descriptor is a null view");
    }
    r.map(|r| r.inner.viewed())
}

/// The title's description at `desc`, or none.
///
/// # Safety
/// `desc` is null or points to a `T`.
unsafe fn read_desc<T: Copy>(desc: *const T) -> Option<T> {
    // SAFETY: the caller's contract; titles needn't align what they pass.
    (!desc.is_null()).then(|| unsafe { desc.read_unaligned() })
}

/// Writes a console descriptor at the title's handle, a plain pointer into the heap's memory.
///
/// # Safety
/// `handle` is 0 or points to a writable descriptor at least `T`'s size.
unsafe fn put<T: Copy>(handle: u64, d: T) {
    if handle != 0 {
        // SAFETY: the caller's contract.
        unsafe { std::ptr::write_unaligned(handle as *mut T, d) };
    }
}

/// `CreateConstantBufferView`: the 16 bytes a retail title's inlined version writes.
unsafe extern "system" fn create_cbv(p: This, desc: *const CbvDesc, handle: u64) {
    // SAFETY: the title's arguments, in the method's shape.
    unsafe { put(handle, views::cbv(read_desc(desc).as_ref(), this(p).fields.null_constant_buffer)) }
}

unsafe extern "system" fn create_srv(_p: This, resource: *mut c_void, desc: *const SrvDesc, handle: u64) {
    // SAFETY: as above.
    unsafe { put(handle, views::srv(viewed(resource, "shader resource view").as_ref(), read_desc(desc).as_ref())) }
}

unsafe extern "system" fn create_uav(_p: This, resource: *mut c_void, _counter: *mut c_void, desc: *const UavDesc, handle: u64) {
    // SAFETY: as above.
    unsafe { put(handle, views::uav(viewed(resource, "unordered access view").as_ref(), read_desc(desc).as_ref())) }
}

unsafe extern "system" fn create_sampler(_p: This, desc: *const SamplerDesc, handle: u64) {
    // SAFETY: as above.
    if let Some(d) = unsafe { read_desc(desc) } {
        // SAFETY: as above.
        unsafe { put(handle, views::sampler(&d)) }
    }
}

unsafe extern "system" fn create_sampler_x(_p: This, desc: *const SamplerDescX, handle: u64) {
    // SAFETY: as above.
    if let Some(d) = unsafe { read_desc(desc) } {
        // SAFETY: as above.
        unsafe { put(handle, views::sampler_x(&d)) }
    }
}

unsafe extern "system" fn create_sampler2(_p: This, desc: *const SamplerDesc2, handle: u64) {
    // SAFETY: as above.
    if let Some(d) = unsafe { read_desc(desc) } {
        // SAFETY: as above.
        unsafe { put(handle, views::sampler2(&d)) }
    }
}

/// Descriptors are bytes: copying them is copying bytes at the console's size, which is what a
/// title built for retail does inline anyway.
unsafe extern "system" fn copy_descriptors_simple(_p: This, count: u32, dst: u64, src: u64, kind: u32) {
    let size = DESCRIPTOR_SIZES.get(kind as usize).copied().unwrap_or(0) as usize;
    // SAFETY: the title's descriptor ranges of `count` entries; they may overlap.
    unsafe { std::ptr::copy(src as *const u8, dst as *mut u8, size * count as usize) };
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn copy_descriptors(
    _p: This,
    dst_ranges: u32,
    dst_starts: *const u64,
    dst_sizes: *const u32,
    src_ranges: u32,
    src_starts: *const u64,
    src_sizes: *const u32,
    kind: u32,
) {
    let size = DESCRIPTOR_SIZES.get(kind as usize).copied().unwrap_or(0) as u64;
    let expand = |n: u32, starts: *const u64, sizes: *const u32| -> Vec<u64> {
        let mut v = Vec::new();
        for i in 0..n as usize {
            // SAFETY: the title's arrays of `n` entries; a null sizes array means ranges of one.
            let (start, len) = unsafe { (*starts.add(i), if sizes.is_null() { 1 } else { *sizes.add(i) }) };
            v.extend((0..u64::from(len)).map(|j| start + j * size));
        }
        v
    };
    let (dst, src) = (expand(dst_ranges, dst_starts, dst_sizes), expand(src_ranges, src_starts, src_sizes));
    for (d, s) in dst.iter().zip(&src) {
        // SAFETY: one descriptor each, in the title's heaps.
        unsafe { std::ptr::copy(*s as *const u8, *d as *mut u8, size as usize) };
    }
}

/// `SetFrameIntervalX(output, length_us, period, flags)`: S_FALSE, accepted for the next origin.
unsafe extern "system" fn set_frame_interval(p: This, _output: *mut c_void, length_us: u32, period: u32, flags: u32) -> Hresult {
    if this(p).frames.set_interval(length_us, period, flags) { super::com::S_FALSE } else { E_INVALIDARG }
}

/// `D3D12XBOX_SCHEDULE_FRAME_OBJECT_LIST` and the wait's, which adds where to write the index.
#[repr(C)]
struct Objects {
    count: u32,
    handles: *const usize,
    signalled: *mut u32,
}

/// The title's handles (at most 7), or none.
///
/// # Safety
/// `list` is null or the title's object list.
unsafe fn handles(list: *const Objects) -> Option<Vec<usize>> {
    // SAFETY: the caller's contract.
    let Some(l) = (unsafe { list.as_ref() }) else { return Some(Vec::new()) };
    if l.count > 7 || (l.count > 0 && l.handles.is_null()) {
        return None;
    }
    // SAFETY: an array of `count` handles.
    Some(if l.count == 0 { Vec::new() } else { unsafe { std::slice::from_raw_parts(l.handles, l.count as usize) }.to_vec() })
}

fn event(kind: u32) -> Option<usize> {
    (kind < EVENTS as u32).then_some(kind as usize)
}

/// `ScheduleFrameEventX(type, offset_us, objects, flags)`; flag 1 disables the event's signal.
unsafe extern "system" fn schedule_frame_event(p: This, kind: u32, offset_us: u32, objects: *const Objects, flags: u32) -> Hresult {
    let Some(e) = event(kind) else { return E_INVALIDARG };
    // SAFETY: the title's list (its third field isn't there in this shape and isn't read).
    let Some(h) = (unsafe { handles(objects) }) else { return E_INVALIDARG };
    this(p).frames.schedule(e, offset_us, flags & 1 == 0, h);
    S_OK
}

const SIGNALLED_NONE: u32 = 0xffff_ffff;
const SIGNALLED_PRIMARY: u32 = 0xffff_fffe;

/// `WaitFrameEventX(type, timeout_ms, objects, flags, token)`: S_OK when the event (or one of the
/// objects) signalled, S_FALSE on a timeout. An origin writes the new frame pipeline token.
unsafe extern "system" fn wait_frame_event(
    p: This,
    kind: u32,
    timeout_ms: u32,
    objects: *const Objects,
    flags: u32,
    token: *mut u64,
) -> Hresult {
    let Some(e) = event(kind) else { return E_INVALIDARG };
    // SAFETY: the title's list, or null.
    let Some(h) = (unsafe { handles(objects) }) else { return E_INVALIDARG };
    let (hr, value, index) = this(p).frames.wait(e, timeout_ms, &h, flags & 2 != 0);
    // SAFETY: the title's out pointers, either may be null.
    unsafe {
        if let Some(o) = objects.as_ref().and_then(|o| o.signalled.as_mut()) {
            *o = match (hr, index) {
                (S_OK, Some(i)) => i,
                (S_OK, None) => SIGNALLED_PRIMARY,
                _ => SIGNALLED_NONE,
            };
        }
        if let Some(t) = token.as_mut()
            && e == ORIGIN
            && index.is_none()
            && value != 0
        {
            *t = value;
        }
    }
    hr
}

/// `GetFrameStatisticsX(token, types, count, stats)`: the entries for that frame, 56 bytes each;
/// `count` is the room in, the entries written out. S_FALSE when there are none yet.
unsafe extern "system" fn frame_statistics(p: This, token: u64, types: u32, count: *mut u32, stats: *mut [u64; 7]) -> Hresult {
    // SAFETY: the title's count, or null.
    let Some(room) = (unsafe { count.as_mut() }) else { return E_INVALIDARG };
    let entries = this(p).frames.pacer(|pacer| pacer.statistics(token, types));
    let n = if stats.is_null() { entries.len() } else { entries.len().min(*room as usize) };
    for (i, e) in entries.iter().take(n).enumerate() {
        if !stats.is_null() {
            // SAFETY: the title's array of `room` entries.
            unsafe { *stats.add(i) = *e };
        }
    }
    *room = n as u32;
    if n == 0 { super::com::S_FALSE } else { S_OK }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xs::abi::DEVICE;
    use crate::xs::entry::tests::title_device;

    /// The function in the device's table slot named `method`, as a title would find it.
    fn slot<F: Copy>(d: *mut c_void, method: &str) -> F {
        let i = DEVICE.slot(method).unwrap();
        // SAFETY: an object's first field is its table; `F` is the method's shape.
        unsafe { std::mem::transmute_copy(&*(*d.cast::<*const usize>()).add(i)) }
    }

    #[test]
    fn a_title_reads_the_device_through_its_table() {
        let Some(d) = title_device() else { return };
        let raw = d.as_raw();
        let nodes: unsafe extern "system" fn(*mut c_void) -> u32 = slot(raw, "GetNodeCount");
        let size: unsafe extern "system" fn(*mut c_void, u32) -> u32 = slot(raw, "GetDescriptorHandleIncrementSize");
        let luid: unsafe extern "system" fn(*mut c_void) -> u64 = slot(raw, "GetAdapterLuid");
        let feature: unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> Hresult = slot(raw, "CheckFeatureSupport");
        // SAFETY: each call has the method's shape.
        unsafe {
            assert_eq!(nodes(raw), 1);
            assert_eq!([0, 1, 2, 3, 4].map(|t| size(raw, t)), DESCRIPTOR_SIZES);
            assert_ne!(luid(raw), 0);
            let mut options5 = [0xffu8; 12];
            assert_eq!(feature(raw, D3D12_FEATURE_D3D12_OPTIONS5.0 as u32, options5.as_mut_ptr().cast(), 12), S_OK);
            assert_eq!(&options5[8..12], &[0; 4], "ray tracing is off");
        }
        // SAFETY: the device object's fields at +0x10.
        let fields = unsafe { &*raw.cast::<u8>().add(0x10).cast::<DeviceFields>() };
        assert_eq!(fields.reserved[0] & 0xff, 1);
        // SAFETY: the null constant buffer is committed and readable.
        assert_eq!(unsafe { *(fields.null_constant_buffer as *const [u8; 16]) }, [0; 16]);
    }
}
