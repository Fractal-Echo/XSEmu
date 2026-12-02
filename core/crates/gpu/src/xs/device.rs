//! The console device (`ID3D12Device` in the console's order, up to Device11). It wraps the host
//! device; this file holds what a device is and the methods that only describe it. The creation
//! methods arrive with the classes they make.

use std::ffi::c_void;
use std::sync::Arc;

use windows::Win32::Graphics::Direct3D12::{D3D12_FEATURE, D3D12_FEATURE_D3D12_OPTIONS5};
use xsemu_memory::{Protect, Region};
use xsemu_telemetry::Owner;

use super::abi::{Guid, Iface};
use super::allocator::{Allocator, Kind, Pools};
use super::com::{Class, Com, ComPtr, E_INVALIDARG, E_OUTOFMEMORY, Hresult, S_OK, hand_out};
use super::entry::CreateDeviceParams;
use super::fence::Fence;
use super::list::{DmaList, GraphicsList};
use super::queue::{Queue, QueueDesc, QueueDescX};
use crate::device::Gpu;

/// Descriptor sizes on the console, by heap type: CBV/SRV/UAV, sampler, RTV, DSV, unbounded
/// sampler. Titles compute handles with them (and may assume them), so they are the console's,
/// whatever the host's are.
pub const DESCRIPTOR_SIZES: [u32; 5] = [32, 16, 112, 128, 16];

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
    pub lists: Pools,
    _null_constant_buffer: Region,
}

const _: () = assert!(size_of::<DeviceFields>() == 0x58 - 0x10);

impl Device {
    pub fn new(gpu: Arc<Gpu>, params: CreateDeviceParams, raytracing: bool) -> Result<Device, Hresult> {
        let null_cb = (|| {
            let mut r = Region::reserve(None, 0x10000, Owner::TitleGraphics)?;
            r.commit(0, 0x10000, Protect::ReadWrite)?;
            r.protect(0, 0x10000, Protect::Read)?;
            std::io::Result::Ok(r)
        })()
        .map_err(|_| E_OUTOFMEMORY)?;
        let mut reserved = [0; 16];
        reserved[0] = 1;
        Ok(Device {
            fields: DeviceFields { null_constant_buffer: null_cb.base(), reserved },
            gpu,
            params,
            raytracing,
            lists: Pools::default(),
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
