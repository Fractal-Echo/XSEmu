//! Descriptor heaps and the views written into them. On the console a descriptor is bytes in
//! memory at a plain pointer (the CPU handle), in the console's sizes, and titles copy and even
//! write them themselves. So a console heap is title memory, and a view is a record the Core
//! writes into it: what resource and which view. The host view is made from the record when a
//! list uses it, and cached on the resource.
//!
//! Render target and depth views are done here. Constant buffer, shader resource, unordered access
//! and sampler views are the console's own descriptors instead, written by the device from
//! [`super::views`].

use std::ffi::c_void;
use std::sync::Mutex;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;
use xsemu_memory::{Protect, Region};
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use super::abi::Iface;
use super::com::{Class, Com, ComPtr, Unknown};
use super::device::{DESCRIPTOR_SIZES, Device};
use super::resource::Resource;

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
        HostViews { rtv: slots(D3D12_DESCRIPTOR_HEAP_TYPE_RTV), dsv: slots(D3D12_DESCRIPTOR_HEAP_TYPE_DSV) }
    }

    fn slots(&self, kind: u32) -> &Mutex<Slots> {
        if kind == RTV { &self.rtv } else { &self.dsv }
    }

    pub fn alloc(&self, device: &ID3D12Device, kind: u32) -> windows::core::Result<HostView> {
        let _scope = owner_scope(Owner::TitleGraphics);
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

    pub fn free(&self, v: HostView) {
        let _scope = owner_scope(Owner::TitleGraphics);
        self.slots(v.kind).lock().unwrap_or_else(|e| e.into_inner()).free.push(v.slot);
    }
}

/// The host view a console render target or depth view handle names, made on first use and kept
/// on the resource. `None` when the handle holds no view of ours or its resource is gone.
///
/// # Safety
/// `handle` points to a readable descriptor of `kind`'s console size.
pub unsafe fn host_view(handle: u64, kind: u32) -> Option<(ComPtr<Resource>, D3D12_CPU_DESCRIPTOR_HANDLE)> {
    let _scope = owner_scope(Owner::TitleGraphics);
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
            gpu.CreateRenderTargetView(&r.host, d.as_ref().map(|d| d as *const _), v.handle);
        } else {
            let d = (record.has_desc != 0).then(|| std::ptr::read_unaligned(record.desc.as_ptr().cast::<D3D12_DEPTH_STENCIL_VIEW_DESC>()));
            let d = depth_view(d, &r.desc);
            gpu.CreateDepthStencilView(&r.host, Some(&d), v.handle);
        }
    }
    views.push((kind, key, v));
    let h = v.handle;
    drop(views);
    Some((resource, h))
}

/// A depth-stencil view's description, in the console resource's format where the title gave
/// none: the host makes depth resources typeless, and a typeless resource's views name a format.
fn depth_view(given: Option<D3D12_DEPTH_STENCIL_VIEW_DESC>, console: &D3D12_RESOURCE_DESC) -> D3D12_DEPTH_STENCIL_VIEW_DESC {
    let format = console.Format;
    if let Some(d) = given {
        return D3D12_DEPTH_STENCIL_VIEW_DESC { Format: if d.Format == DXGI_FORMAT_UNKNOWN { format } else { d.Format }, ..d };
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
    memory: Region,
    device: ComPtr<Device>,
    /// Whether the heap has a range in the device's bindless heap.
    mirrored: bool,
}

/// Console heap types: CBV/SRV/UAV, sampler, and the unbounded sampler heap.
const CBV_SRV_UAV: i32 = 0;
const SAMPLER: i32 = 1;
const UNBOUNDED_SAMPLER: i32 = 4;

impl Drop for DescriptorHeap {
    fn drop(&mut self) {
        if self.mirrored {
            self.device.inner.bindless.remove_heap(self.memory.base(), self.desc.Type.0 != CBV_SRV_UAV);
        }
    }
}

impl DescriptorHeap {
    pub fn new(device: ComPtr<Device>, desc: D3D12_DESCRIPTOR_HEAP_DESC) -> std::io::Result<DescriptorHeap> {
        let stride = DESCRIPTOR_SIZES.get(desc.Type.0 as usize).copied().unwrap_or(0) as usize;
        if stride == 0 || desc.NumDescriptors == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        let len = (stride * desc.NumDescriptors as usize).next_multiple_of(0x10000);
        let mut memory = Region::reserve(None, len, Owner::TitleGraphics)?;
        memory.commit(0, len, Protect::ReadWrite)?;
        let shader_visible = desc.Flags.0 & D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE.0 != 0;
        let mirrored = shader_visible && matches!(desc.Type.0, CBV_SRV_UAV | SAMPLER | UNBOUNDED_SAMPLER);
        if mirrored {
            let sampler = desc.Type.0 != CBV_SRV_UAV;
            if device.inner.bindless.add_heap(memory.base(), desc.NumDescriptors, stride as u32, sampler).is_none() {
                return Err(std::io::Error::from(std::io::ErrorKind::OutOfMemory));
            }
        }
        Ok(DescriptorHeap { desc, memory, device, mirrored })
    }

    pub fn shader_visible(&self) -> bool {
        self.desc.Flags.0 & D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE.0 != 0
    }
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
