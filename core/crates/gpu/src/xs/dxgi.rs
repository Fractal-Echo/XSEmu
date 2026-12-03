//! The console's DXGI view of the device, which titles reach by asking the device for
//! `IDXGIDevice`: the device, its adapter (the console's GPU: a Series S with its title memory),
//! the adapter's one output (the console's display) and the factory. Titles walk device → adapter
//! → output and hand the output to the frame interval and frame event methods. Every object holds
//! the device and finds the others through it, so they live as long as it does.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

use super::abi::{
    Guid, IID_DXGI_ADAPTER, IID_DXGI_ADAPTER1, IID_DXGI_ADAPTER2, IID_DXGI_FACTORY, IID_DXGI_FACTORY1, IID_DXGI_FACTORY2, IID_IUNKNOWN,
    Iface,
};
use super::com::{
    Class, Com, ComPtr, DXGI_ERROR_MORE_DATA, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_UNSUPPORTED, E_INVALIDARG, E_NOINTERFACE, Hresult, S_OK,
    Unknown,
};
use super::device::Device;

/// The display mode the console's output reports: 1080p at 60 Hz.
pub const WIDTH: u32 = 1920;
pub const HEIGHT: u32 = 1080;
pub const REFRESH_HZ: u32 = 60;

const DXGI_ERROR_INVALID_CALL: Hresult = 0x887a_0001_u32 as i32;

/// The adapter's name, as the console's GPU.
pub const ADAPTER_NAME: &str = "Xbox Series S GPU";
const AMD: u32 = 0x1002;
/// The title's share of the console's memory, which is shared between CPU and GPU (the Series S
/// profile's, as `xmem` budgets it).
pub const TITLE_MEMORY: u64 = 7_998 << 20;

/// `IDXGIDevice2`: the device's DXGI side.
pub struct DxgiDevice {
    device: ComPtr<Device>,
    adapter: OnceLock<ComPtr<DxgiAdapter>>,
    priority: AtomicI32,
    latency: AtomicU32,
}

impl DxgiDevice {
    pub fn new(device: ComPtr<Device>) -> DxgiDevice {
        DxgiDevice { device, adapter: OnceLock::new(), priority: AtomicI32::new(0), latency: AtomicU32::new(3) }
    }

    pub fn adapter(&self) -> ComPtr<DxgiAdapter> {
        self.adapter
            .get_or_init(|| ComPtr::new(DxgiAdapter { device: self.device.clone(), output: OnceLock::new(), factory: OnceLock::new() }))
            .clone()
    }
}

/// The device's adapter, through its DXGI view.
fn adapter_of(device: &ComPtr<Device>) -> ComPtr<DxgiAdapter> {
    device.inner.dxgi(device).inner.adapter()
}

/// Writes `object` to the title's out pointer when it answers `iid`.
///
/// # Safety
/// `iid` is null or a GUID; `out` is null or writable.
unsafe fn answer(object: Unknown, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    // SAFETY: the caller's contract.
    unsafe { object.query(iid, out) }
}

fn adapter_iid(iid: &Guid) -> bool {
    [IID_DXGI_ADAPTER, IID_DXGI_ADAPTER1, IID_DXGI_ADAPTER2].contains(iid)
}

impl Class for DxgiDevice {
    const IFACE: Iface = Iface::DxgiDevice;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![
            ("GetParent", device_parent as *const () as usize),
            ("GetAdapter", get_adapter as *const () as usize),
            ("QueryResourceResidency", residency as *const () as usize),
            ("SetGPUThreadPriority", set_priority as *const () as usize),
            ("GetGPUThreadPriority", get_priority as *const () as usize),
            ("SetMaximumFrameLatency", set_latency as *const () as usize),
            ("GetMaximumFrameLatency", get_latency as *const () as usize),
            ("OfferResources", offer as *const () as usize),
            ("ReclaimResources", reclaim as *const () as usize),
        ]
    }

    /// The D3D12 device's interfaces and `IUnknown`: the DXGI view is the device, so asking it for
    /// them gives the device back.
    fn other(me: &ComPtr<Self>, iid: &Guid) -> Option<Unknown> {
        (*iid == IID_IUNKNOWN || Iface::Device.layout().iids.contains(iid)).then(|| me.inner.device.clone().into())
    }
}

fn dev<'a>(p: *mut Com<DxgiDevice>) -> &'a DxgiDevice {
    // SAFETY: the table only reaches these functions through our DXGI devices.
    unsafe { &(*p).inner }
}

/// `GetParent(iid, out)`: the adapter.
unsafe extern "system" fn device_parent(p: *mut Com<DxgiDevice>, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        // SAFETY: the title's IID, or null.
        match unsafe { iid.as_ref() } {
            // SAFETY: the title's IID and out pointer.
            Some(i) if adapter_iid(i) => unsafe { answer(dev(p).adapter().into(), iid, out) },
            _ => E_NOINTERFACE,
        }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIDevice::GetParent", || {
        format!("p = {:?}, iid = {:?}, out = {:?}", p, (!iid.is_null()).then(|| unsafe { iid.read_unaligned() }), out)
    })
}

unsafe extern "system" fn get_adapter(p: *mut Com<DxgiDevice>, out: *mut *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        // SAFETY: the title's out pointer.
        unsafe { answer(dev(p).adapter().into(), &IID_DXGI_ADAPTER, out) }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIDevice::GetAdapter", || format!("p = {:?}, out = {:?}", p, out))
}

/// `QueryResourceResidency(resources, status, count)`: title memory is always resident.
unsafe extern "system" fn residency(_p: *mut Com<DxgiDevice>, resources: *const *mut c_void, status: *mut u32, count: u32) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if count > 0 && (resources.is_null() || status.is_null()) {
            return E_INVALIDARG;
        }
        for i in 0..count as usize {
            // SAFETY: the title's array of `count` entries.
            unsafe { *status.add(i) = DXGI_RESIDENCY_FULLY_RESIDENT.0 as u32 };
        }
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIDevice::QueryResourceResidency", || {
        format!("p = {:?}, resources = {:?}, status = {:?}, count = {:?}", _p, resources, status, count)
    })
}

unsafe extern "system" fn set_priority(p: *mut Com<DxgiDevice>, priority: i32) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if !(-7..=7).contains(&priority) {
            return E_INVALIDARG;
        }
        dev(p).priority.store(priority, Ordering::Relaxed);
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIDevice::SetGPUThreadPriority", || format!("p = {:?}, priority = {:?}", p, priority))
}

unsafe extern "system" fn get_priority(p: *mut Com<DxgiDevice>, out: *mut i32) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if out.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: the title's out pointer.
        unsafe { *out = dev(p).priority.load(Ordering::Relaxed) };
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIDevice::GetGPUThreadPriority", || format!("p = {:?}, out = {:?}", p, out))
}

/// `SetMaximumFrameLatency(frames)`: 0 is the default, 3; at most 16.
unsafe extern "system" fn set_latency(p: *mut Com<DxgiDevice>, frames: u32) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if frames > 16 {
            return DXGI_ERROR_INVALID_CALL;
        }
        dev(p).latency.store(if frames == 0 { 3 } else { frames }, Ordering::Relaxed);
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIDevice::SetMaximumFrameLatency", || format!("p = {:?}, frames = {:?}", p, frames))
}

unsafe extern "system" fn get_latency(p: *mut Com<DxgiDevice>, out: *mut u32) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if out.is_null() {
            return DXGI_ERROR_INVALID_CALL;
        }
        // SAFETY: the title's out pointer.
        unsafe { *out = dev(p).latency.load(Ordering::Relaxed) };
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIDevice::GetMaximumFrameLatency", || format!("p = {:?}, out = {:?}", p, out))
}

/// `OfferResources(count, resources, priority)`: nothing is reclaimed from title memory.
unsafe extern "system" fn offer(_p: *mut Com<DxgiDevice>, _count: u32, _resources: *const *mut c_void, _priority: u32) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult { S_OK })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIDevice::OfferResources", || {
        format!("p = {:?}, count = {:?}, resources = {:?}, priority = {:?}", _p, _count, _resources, _priority)
    })
}

/// `ReclaimResources(count, resources, discarded)`: nothing was discarded.
unsafe extern "system" fn reclaim(_p: *mut Com<DxgiDevice>, count: u32, _resources: *const *mut c_void, discarded: *mut i32) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if !discarded.is_null() {
            for i in 0..count as usize {
                // SAFETY: the title's array of `count` entries.
                unsafe { *discarded.add(i) = 0 };
            }
        }
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIDevice::ReclaimResources", || {
        format!("p = {:?}, count = {:?}, resources = {:?}, discarded = {:?}", _p, count, _resources, discarded)
    })
}

/// `IDXGIAdapter2`: the console's one GPU, with its one output and the factory it came from.
pub struct DxgiAdapter {
    device: ComPtr<Device>,
    output: OnceLock<ComPtr<DxgiOutput>>,
    factory: OnceLock<ComPtr<DxgiFactory>>,
}

impl Class for DxgiAdapter {
    const IFACE: Iface = Iface::DxgiAdapter;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![
            ("GetParent", adapter_parent as *const () as usize),
            ("EnumOutputs", enum_outputs as *const () as usize),
            ("GetDesc", adapter_desc as *const () as usize),
            ("CheckInterfaceSupport", interface_support as *const () as usize),
            ("GetDesc1", adapter_desc1 as *const () as usize),
            ("GetDesc2", adapter_desc2 as *const () as usize),
        ]
    }
}

fn adapter<'a>(p: *mut Com<DxgiAdapter>) -> &'a DxgiAdapter {
    // SAFETY: the table only reaches these functions through our adapters.
    unsafe { &(*p).inner }
}

/// `GetParent(iid, out)`: the factory.
unsafe extern "system" fn adapter_parent(p: *mut Com<DxgiAdapter>, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        let a = adapter(p);
        // SAFETY: the title's IID, or null.
        match unsafe { iid.as_ref() } {
            Some(i) if [IID_DXGI_FACTORY, IID_DXGI_FACTORY1, IID_DXGI_FACTORY2].contains(i) => {
                let f = a.factory.get_or_init(|| ComPtr::new(DxgiFactory { device: a.device.clone() })).clone();
                // SAFETY: the title's IID and out pointer.
                unsafe { answer(f.into(), iid, out) }
            }
            _ => E_NOINTERFACE,
        }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIAdapter::GetParent", || {
        format!("p = {:?}, iid = {:?}, out = {:?}", p, (!iid.is_null()).then(|| unsafe { iid.read_unaligned() }), out)
    })
}

/// `EnumOutputs(index, out)`: output 0 is the display; there is no other.
unsafe extern "system" fn enum_outputs(p: *mut Com<DxgiAdapter>, index: u32, out: *mut *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if out.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: the title's out pointer.
        unsafe { *out = std::ptr::null_mut() };
        if index != 0 {
            return DXGI_ERROR_NOT_FOUND;
        }
        let a = adapter(p);
        let output = a.output.get_or_init(|| ComPtr::new(DxgiOutput { device: a.device.clone() })).clone();
        // SAFETY: the title's out pointer.
        unsafe { *out = Unknown::from(output).into_raw() };
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIAdapter::EnumOutputs", || format!("p = {:?}, index = {:?}, out = {:?}", p, index, out))
}

/// The console GPU's description: an AMD GPU named as the Series S's, with no memory of its own
/// and the title's memory shared, under the host adapter's LUID (the device the Core made).
fn desc2(a: &DxgiAdapter) -> DXGI_ADAPTER_DESC2 {
    let mut name = [0u16; 128];
    for (d, s) in name.iter_mut().zip(ADAPTER_NAME.encode_utf16()) {
        *d = s;
    }
    DXGI_ADAPTER_DESC2 {
        Description: name,
        VendorId: AMD,
        SharedSystemMemory: TITLE_MEMORY as usize,
        AdapterLuid: a.device.inner.gpu.luid,
        GraphicsPreemptionGranularity: DXGI_GRAPHICS_PREEMPTION_DMA_BUFFER_BOUNDARY,
        ComputePreemptionGranularity: DXGI_COMPUTE_PREEMPTION_DMA_BUFFER_BOUNDARY,
        ..Default::default()
    }
}

unsafe extern "system" fn adapter_desc(p: *mut Com<DxgiAdapter>, out: *mut DXGI_ADAPTER_DESC) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if out.is_null() {
            return E_INVALIDARG;
        }
        let d = desc2(adapter(p));
        let desc = DXGI_ADAPTER_DESC {
            Description: d.Description,
            VendorId: d.VendorId,
            DeviceId: d.DeviceId,
            SubSysId: d.SubSysId,
            Revision: d.Revision,
            DedicatedVideoMemory: d.DedicatedVideoMemory,
            DedicatedSystemMemory: d.DedicatedSystemMemory,
            SharedSystemMemory: d.SharedSystemMemory,
            AdapterLuid: d.AdapterLuid,
        };
        // SAFETY: the title's out pointer.
        unsafe { *out = desc };
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIAdapter::GetDesc", || format!("p = {:?}, out = {:?}", p, out))
}

unsafe extern "system" fn adapter_desc1(p: *mut Com<DxgiAdapter>, out: *mut DXGI_ADAPTER_DESC1) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if out.is_null() {
            return E_INVALIDARG;
        }
        let d = desc2(adapter(p));
        let desc = DXGI_ADAPTER_DESC1 {
            Description: d.Description,
            VendorId: d.VendorId,
            DeviceId: d.DeviceId,
            SubSysId: d.SubSysId,
            Revision: d.Revision,
            DedicatedVideoMemory: d.DedicatedVideoMemory,
            DedicatedSystemMemory: d.DedicatedSystemMemory,
            SharedSystemMemory: d.SharedSystemMemory,
            AdapterLuid: d.AdapterLuid,
            Flags: d.Flags,
        };
        // SAFETY: the title's out pointer.
        unsafe { *out = desc };
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIAdapter::GetDesc1", || format!("p = {:?}, out = {:?}", p, out))
}

unsafe extern "system" fn adapter_desc2(p: *mut Com<DxgiAdapter>, out: *mut DXGI_ADAPTER_DESC2) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if out.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: the title's out pointer.
        unsafe { *out = desc2(adapter(p)) };
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIAdapter::GetDesc2", || format!("p = {:?}, out = {:?}", p, out))
}

/// `CheckInterfaceSupport(iid, version)`: as on the PC for a D3D12 adapter, no D3D10 interfaces.
unsafe extern "system" fn interface_support(_p: *mut Com<DxgiAdapter>, _iid: *const Guid, _version: *mut i64) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult { DXGI_ERROR_UNSUPPORTED })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIAdapter::CheckInterfaceSupport", || {
        format!("p = {:?}, iid = {:?}, version = {:?}", _p, (!_iid.is_null()).then(|| unsafe { _iid.read_unaligned() }), _version)
    })
}

/// `IDXGIOutput`: the console's display, one 1080p mode at 60 Hz, in the PC's slots and the
/// console's own three (`GetRefreshRate`, `GetAspectRatio`, `GetDisplayModeListX`).
pub struct DxgiOutput {
    device: ComPtr<Device>,
}

impl Class for DxgiOutput {
    const IFACE: Iface = Iface::DxgiOutput;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![
            ("GetParent", output_parent as *const () as usize),
            ("GetDesc", output_desc as *const () as usize),
            ("GetDisplayModeList", mode_list as *const () as usize),
            ("FindClosestMatchingMode", closest_mode as *const () as usize),
            ("WaitForVBlank", wait_vblank as *const () as usize),
            ("GetRefreshRate", refresh_rate as *const () as usize),
            ("GetAspectRatio", aspect_ratio as *const () as usize),
            ("GetDisplayModeListX", mode_list_x as *const () as usize),
        ]
    }
}

/// `GetParent(iid, out)`: the adapter.
unsafe extern "system" fn output_parent(p: *mut Com<DxgiOutput>, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        // SAFETY: the table only reaches this through our outputs.
        let device = unsafe { &(*p).inner.device };
        // SAFETY: the title's IID, or null.
        match unsafe { iid.as_ref() } {
            // SAFETY: the title's IID and out pointer.
            Some(i) if adapter_iid(i) => unsafe { answer(adapter_of(device).into(), iid, out) },
            _ => E_NOINTERFACE,
        }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIOutput::GetParent", || {
        format!("p = {:?}, iid = {:?}, out = {:?}", p, (!iid.is_null()).then(|| unsafe { iid.read_unaligned() }), out)
    })
}

unsafe extern "system" fn output_desc(_p: *mut Com<DxgiOutput>, out: *mut DXGI_OUTPUT_DESC) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if out.is_null() {
            return E_INVALIDARG;
        }
        let mut name = [0u16; 32];
        for (d, s) in name.iter_mut().zip(r"\\.\DISPLAY1".encode_utf16()) {
            *d = s;
        }
        let desc = DXGI_OUTPUT_DESC {
            DeviceName: name,
            DesktopCoordinates: RECT { left: 0, top: 0, right: WIDTH as i32, bottom: HEIGHT as i32 },
            AttachedToDesktop: true.into(),
            Rotation: DXGI_MODE_ROTATION_IDENTITY,
            Monitor: Default::default(),
        };
        // SAFETY: the title's out pointer.
        unsafe { *out = desc };
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIOutput::GetDesc", || format!("p = {:?}, out = {:?}", _p, out))
}

/// The display's mode, in `format`.
pub fn mode(format: DXGI_FORMAT) -> DXGI_MODE_DESC {
    DXGI_MODE_DESC {
        Width: WIDTH,
        Height: HEIGHT,
        RefreshRate: DXGI_RATIONAL { Numerator: REFRESH_HZ, Denominator: 1 },
        Format: format,
        ScanlineOrdering: DXGI_MODE_SCANLINE_ORDER_PROGRESSIVE,
        Scaling: DXGI_MODE_SCALING_UNSPECIFIED,
    }
}

/// The console's own mode description (`GetDisplayModeListX`): the PC's, then the mode's flags.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ConsoleMode {
    pub width: u32,
    pub height: u32,
    pub refresh: DXGI_RATIONAL,
    pub format: DXGI_FORMAT,
    pub scanline: DXGI_MODE_SCANLINE_ORDER,
    pub scaling: DXGI_MODE_SCALING,
    /// 0x1: variable refresh rate, which the Core's display doesn't have.
    pub flags: u32,
}

const _: () = assert!(std::mem::size_of::<ConsoleMode>() == 32);

/// The display's mode in the console's description.
pub fn console_mode(format: DXGI_FORMAT) -> ConsoleMode {
    let m = mode(format);
    ConsoleMode {
        width: m.Width,
        height: m.Height,
        refresh: m.RefreshRate,
        format: m.Format,
        scanline: m.ScanlineOrdering,
        scaling: m.Scaling,
        flags: 0,
    }
}

/// A mode list as both of the output's list methods write it: the count alone when `modes` is
/// null, else as many modes as fit, with DXGI_ERROR_MORE_DATA when not all do.
///
/// # Safety
/// `count` is null or the title's count, and `modes` null or an array of `*count` entries.
unsafe fn list<T>(count: *mut u32, modes: *mut T, all: &[T]) -> Hresult
where
    T: Copy,
{
    if count.is_null() {
        return DXGI_ERROR_INVALID_CALL;
    }
    let n = all.len() as u32;
    if modes.is_null() {
        // SAFETY: the caller's contract.
        unsafe { *count = n };
        return S_OK;
    }
    // SAFETY: as above.
    let room = unsafe { *count }.min(n);
    // SAFETY: as above: `room` entries fit.
    unsafe {
        std::ptr::copy_nonoverlapping(all.as_ptr(), modes, room as usize);
        *count = room;
    }
    if room < n { DXGI_ERROR_MORE_DATA } else { S_OK }
}

/// `GetDisplayModeList(format, flags, count, modes)`: the one mode, in the format asked for.
unsafe extern "system" fn mode_list(
    _p: *mut Com<DxgiOutput>,
    format: DXGI_FORMAT,
    _flags: u32,
    count: *mut u32,
    modes: *mut DXGI_MODE_DESC,
) -> Hresult {
    // SAFETY: the title's count and array.
    let hr = unsafe { list(count, modes, &[mode(format)]) };
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIOutput::GetDisplayModeList", || {
        format!("p = {:?}, format = {:?}, flags = {:?}, count = {:?}, modes = {:?}", _p, format, _flags, count, modes)
    })
}

/// `GetDisplayModeListX(format, flags, count, modes)`: the console's form of `GetDisplayModeList`,
/// with each mode's flags.
unsafe extern "system" fn mode_list_x(
    _p: *mut Com<DxgiOutput>,
    format: DXGI_FORMAT,
    _flags: u32,
    count: *mut u32,
    modes: *mut ConsoleMode,
) -> Hresult {
    // SAFETY: the title's count and array.
    let hr = unsafe { list(count, modes, &[console_mode(format)]) };
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIOutput::GetDisplayModeListX", || {
        format!("p = {:?}, format = {:?}, flags = {:?}, count = {:?}, modes = {:?}", _p, format, _flags, count, modes)
    })
}

/// `GetRefreshRate(out)`: the display's current refresh rate.
unsafe extern "system" fn refresh_rate(_p: *mut Com<DxgiOutput>, out: *mut DXGI_RATIONAL) -> Hresult {
    if out.is_null() {
        return super::failures::failed(E_INVALIDARG, "IDXGIOutput::GetRefreshRate", || format!("p = {_p:?}, out = {out:?}"));
    }
    // SAFETY: the title's out pointer.
    unsafe { *out = DXGI_RATIONAL { Numerator: REFRESH_HZ, Denominator: 1 } };
    S_OK
}

/// `GetAspectRatio(out)`: the display's picture aspect, the mode's own (16:9).
unsafe extern "system" fn aspect_ratio(_p: *mut Com<DxgiOutput>, out: *mut DXGI_RATIONAL) -> Hresult {
    if out.is_null() {
        return super::failures::failed(E_INVALIDARG, "IDXGIOutput::GetAspectRatio", || format!("p = {_p:?}, out = {out:?}"));
    }
    let g = gcd(WIDTH, HEIGHT);
    // SAFETY: the title's out pointer.
    unsafe { *out = DXGI_RATIONAL { Numerator: WIDTH / g, Denominator: HEIGHT / g } };
    S_OK
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// `FindClosestMatchingMode(match, closest, device)`: the one mode, in the format asked for or
/// RGBA8 when none is.
unsafe extern "system" fn closest_mode(
    _p: *mut Com<DxgiOutput>,
    wanted: *const DXGI_MODE_DESC,
    closest: *mut DXGI_MODE_DESC,
    _device: *mut c_void,
) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if wanted.is_null() || closest.is_null() {
            return DXGI_ERROR_INVALID_CALL;
        }
        // SAFETY: the title's description.
        let format = match unsafe { (*wanted).Format } {
            DXGI_FORMAT_UNKNOWN => DXGI_FORMAT_R8G8B8A8_UNORM,
            f => f,
        };
        // SAFETY: the title's out pointer.
        unsafe { *closest = mode(format) };
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIOutput::FindClosestMatchingMode", || {
        format!(
            "p = {:?}, wanted = {:?}, closest = {:?}, device = {:?}",
            _p,
            (!wanted.is_null()).then(|| unsafe { wanted.read_unaligned() }),
            closest,
            _device
        )
    })
}

/// `WaitForVBlank()`: until the display's next refresh, on a 60 Hz clock from the first wait.
unsafe extern "system" fn wait_vblank(_p: *mut Com<DxgiOutput>) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        static START: OnceLock<Instant> = OnceLock::new();
        let start = *START.get_or_init(Instant::now);
        let period = Duration::from_nanos(1_000_000_000 / u64::from(REFRESH_HZ));
        let since = start.elapsed();
        let next = period * (since.as_nanos() / period.as_nanos() + 1) as u32;
        std::thread::sleep(next.saturating_sub(since));
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIOutput::WaitForVBlank", || format!("p = {:?}", _p))
}

/// `IDXGIFactory2`: the factory the adapter came from, which enumerates it. Swap chains are the
/// PC's way to present; console titles present with `PresentX`, so those slots stay traps.
pub struct DxgiFactory {
    device: ComPtr<Device>,
}

impl Class for DxgiFactory {
    const IFACE: Iface = Iface::DxgiFactory;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![
            ("GetParent", factory_parent as *const () as usize),
            ("EnumAdapters", enum_adapters as *const () as usize),
            ("EnumAdapters1", enum_adapters as *const () as usize),
            ("MakeWindowAssociation", window_association as *const () as usize),
            ("GetWindowAssociation", get_window_association as *const () as usize),
            ("IsCurrent", is_current as *const () as usize),
            ("IsWindowedStereoEnabled", stereo as *const () as usize),
        ]
    }
}

/// `GetParent`: a factory has none.
unsafe extern "system" fn factory_parent(_p: *mut Com<DxgiFactory>, _iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if !out.is_null() {
            // SAFETY: the title's out pointer.
            unsafe { *out = std::ptr::null_mut() };
        }
        E_NOINTERFACE
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIFactory::GetParent", || {
        format!("p = {:?}, iid = {:?}, out = {:?}", _p, (!_iid.is_null()).then(|| unsafe { _iid.read_unaligned() }), out)
    })
}

/// `EnumAdapters(index, out)` and `EnumAdapters1`: adapter 0 is the console's GPU.
unsafe extern "system" fn enum_adapters(p: *mut Com<DxgiFactory>, index: u32, out: *mut *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if out.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: the title's out pointer.
        unsafe { *out = std::ptr::null_mut() };
        if index != 0 {
            return DXGI_ERROR_NOT_FOUND;
        }
        // SAFETY: the table only reaches this through our factories.
        let device = unsafe { &(*p).inner.device };
        // SAFETY: the title's out pointer.
        unsafe { *out = Unknown::from(adapter_of(device)).into_raw() };
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIFactory::EnumAdapters/EnumAdapters1", || format!("p = {:?}, index = {:?}, out = {:?}", p, index, out))
}

/// `MakeWindowAssociation(window, flags)`: the console has no windows to associate.
unsafe extern "system" fn window_association(_p: *mut Com<DxgiFactory>, _window: *mut c_void, _flags: u32) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult { S_OK })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIFactory::MakeWindowAssociation", || {
        format!("p = {:?}, window = {:?}, flags = {:?}", _p, _window, _flags)
    })
}

unsafe extern "system" fn get_window_association(_p: *mut Com<DxgiFactory>, out: *mut *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if out.is_null() {
            return DXGI_ERROR_INVALID_CALL;
        }
        // SAFETY: the title's out pointer.
        unsafe { *out = std::ptr::null_mut() };
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "IDXGIFactory::GetWindowAssociation", || format!("p = {:?}, out = {:?}", _p, out))
}

/// `IsCurrent()`: the console's adapters never change.
unsafe extern "system" fn is_current(_p: *mut Com<DxgiFactory>) -> i32 {
    1
}

unsafe extern "system" fn stereo(_p: *mut Com<DxgiFactory>) -> i32 {
    0
}
