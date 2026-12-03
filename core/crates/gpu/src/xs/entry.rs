//! The `d3d12_xs` entry points a title calls: device creation and the virtual-memory
//! configuration that may come before it. One console device per process, as on the console;
//! it lives on the host device the Core presents with ([`install`]), so the title's resources
//! reach the swap chain without crossing devices.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use super::Export;
use super::abi::{Edition, Guid, IID_DEVICE11};
use super::com::{ComPtr, E_FAIL, E_INVALIDARG, E_POINTER, Hresult, S_OK};
use super::device::Device;
use super::signature;
use crate::device::Gpu;

/// The device-creation parameters (0x50 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CreateDeviceParams {
    pub version: u32,
    pub process_debug_flags: u32,
    pub graphics_queue_ring_bytes: u32,
    pub offchip_tessellation_buffer: u64,
    pub graphics_scratch_bytes: u32,
    pub compute_scratch_bytes: u32,
    pub disable_geometry_shader_allocations: i32,
    pub disable_tessellation_shader_allocations: i32,
    pub disable_dxr: i32,
    pub disable_automatic_dpbb_break_batch_events: i32,
    pub dxr_stack_buffer: u64,
    pub dxr_stack_buffer_override_bytes: u32,
    pub create_device_flags: u32,
    pub auto_hdr_paper_white_nits: u32,
    pub disable_automatic_command_segment_chaining: i32,
    pub amplification_indirect_args_bytes: u32,
    pub amplification_payload_bytes: u32,
}

const _: () = {
    assert!(size_of::<CreateDeviceParams>() == 0x50);
    assert!(std::mem::offset_of!(CreateDeviceParams, offchip_tessellation_buffer) == 0x10);
    assert!(std::mem::offset_of!(CreateDeviceParams, dxr_stack_buffer) == 0x30);
    assert!(std::mem::offset_of!(CreateDeviceParams, create_device_flags) == 0x3c);
    assert!(std::mem::offset_of!(CreateDeviceParams, amplification_payload_bytes) == 0x4c);
};

/// The SDK major version this layer speaks: every 2.x title passes `2 << 16 | minor`.
const SDK_MAJOR: u32 = 2;

/// `D3D12ConfigureVirtualMemoryX`'s in/out block (0x20 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VirtualMemoryConfig {
    pub flags: u32,
    pub page_table_4mb_pages: u32,
    pub frame_buffer_preserve_bytes: u32,
    pub min_valid_address: u64,
    pub max_valid_address: u64,
}

const _: () = assert!(size_of::<VirtualMemoryConfig>() == 0x20 && std::mem::offset_of!(VirtualMemoryConfig, min_valid_address) == 0x10);

/// The console's graphics address window: from 2 GiB, and the end the GDK's PC runtime answered on
/// the user's PC (captain Drive, reports/ORACLE-d3d12x.md, row O1), whatever the flags.
pub const MIN_GRAPHICS_ADDRESS: u64 = 0x8000_0000;
pub const MAX_GRAPHICS_ADDRESS: u64 = 0x100_0000_0000;

struct Host {
    gpu: Arc<Gpu>,
    raytracing: bool,
}

static HOST: Mutex<Option<Host>> = Mutex::new(None);
static DEVICE: Mutex<Option<ComPtr<Device>>> = Mutex::new(None);

/// The GXDK edition the title was built with; 0 while unknown.
static TITLE_GDK: AtomicU32 = AtomicU32::new(0);

/// The GXDK edition of the title's executable (from its `.xbld` section, read with
/// [`Edition::gdk_of_xbld`]), which picks the generation of the queue and list tables. Called
/// before the title creates its device; a title that never says gets the 261000 tables.
pub fn set_title_gdk(edition: u32) {
    TITLE_GDK.store(edition, Ordering::Release);
}

/// The tables a device asked for as `iid` serves: a title that asks for `ID3D12Device11` was
/// built with a GDK that has the markers; otherwise its GXDK edition decides.
fn edition_for(iid: Option<&Guid>, gdk: u32) -> Edition {
    match (iid, gdk) {
        (Some(i), _) if *i == IID_DEVICE11 => Edition::Marked,
        (_, 0) => Edition::Marked,
        (_, gdk) => Edition::of_gdk(gdk),
    }
}

/// The host device the console device is made on, and the `gpu.raytracing` setting (a restart
/// setting, so read once). Without it, device creation makes a host device of its own.
pub fn install(gpu: Arc<Gpu>, raytracing: bool) {
    *HOST.lock().unwrap_or_else(|e| e.into_inner()) = Some(Host { gpu, raytracing });
}

/// The title's device, once it made one.
pub fn device() -> Option<ComPtr<Device>> {
    DEVICE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub(super) fn functions() -> Vec<Export> {
    let f = |name, address: usize| Export { module: "d3d12_xs", name, address: address as u64 };
    vec![
        f("D3D12XboxCreateDevice", create_device as *const () as usize),
        f("D3D12ConfigureVirtualMemoryX", configure_virtual_memory as *const () as usize),
        f("D3D12SerializeRootSignature", signature::serialize as *const () as usize),
        f("D3D12SerializeVersionedRootSignature", signature::serialize_versioned as *const () as usize),
        f("D3D12CreateRootSignatureDeserializer", signature::create_deserializer as *const () as usize),
        f("D3D12CreateVersionedRootSignatureDeserializer", signature::create_versioned_deserializer as *const () as usize),
    ]
}

/// `D3D12XboxCreateDevice(adapter, params, riid, out)`. The adapter is ignored: the console has
/// one GPU, and the Core's is the host's.
unsafe extern "system" fn create_device(
    _adapter: *mut c_void,
    params: *const CreateDeviceParams,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if params.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: the title's parameter block, checked above.
        let params = unsafe { *params };
        if params.version >> 16 != SDK_MAJOR {
            eprintln!("xsemu-core: d3d12_xs device asked for SDK version {:#x}; this layer speaks {SDK_MAJOR}.x", params.version);
            return E_INVALIDARG;
        }
        let mut device = DEVICE.lock().unwrap_or_else(|e| e.into_inner());
        if device.is_none() {
            let mut host = HOST.lock().unwrap_or_else(|e| e.into_inner());
            if host.is_none() {
                match Gpu::new(false) {
                    Ok(gpu) => *host = Some(Host { gpu, raytracing: false }),
                    Err(e) => return e.code().0,
                }
            }
            let h = host.as_ref().expect("set above");
            // SAFETY: the title's IID, or null.
            let edition = edition_for(unsafe { iid.as_ref() }, TITLE_GDK.load(Ordering::Acquire));
            match Device::new(h.gpu.clone(), params, h.raytracing, edition) {
                Ok(d) => *device = Some(ComPtr::new(d)),
                Err(hr) => return hr,
            }
        }
        let d = device.as_ref().expect("set above");
        if out.is_null() {
            // The PC's convention: a null out pointer asks whether the device could be made.
            return S_OK;
        }
        if iid.is_null() {
            return E_POINTER;
        }
        // SAFETY: the title's IID and out pointer, checked above.
        unsafe { d.query(iid, out) }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "d3d12_xs::D3D12XboxCreateDevice", || {
        format!(
            "adapter = {:?}, params = {:?}, iid = {:?}, out = {:?}",
            _adapter,
            (!params.is_null()).then(|| unsafe { params.read_unaligned() }),
            (!iid.is_null()).then(|| unsafe { iid.read_unaligned() }),
            out
        )
    })
}

/// `D3D12ConfigureVirtualMemoryX(config)`: only before the device exists. Writes the console's
/// graphics address window back.
unsafe extern "system" fn configure_virtual_memory(config: *mut VirtualMemoryConfig) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if config.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: the title's block, checked above.
        let config = unsafe { &mut *config };
        config.min_valid_address = MIN_GRAPHICS_ADDRESS;
        config.max_valid_address = MAX_GRAPHICS_ADDRESS;
        if DEVICE.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            return E_FAIL;
        }
        if config.page_table_4mb_pages > 33 {
            return E_INVALIDARG;
        }
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "d3d12_xs::D3D12ConfigureVirtualMemoryX", || {
        format!("config = {:?}", (!config.is_null()).then(|| unsafe { config.read_unaligned() }))
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::xs::abi::{IID_DEVICE, IID_DEVICE8, IID_GRAPHICS_COMMAND_LIST};
    use crate::xs::com::{E_NOINTERFACE, Unknown};

    /// The D3D12 debug layer under the test device, with `XSEMU_D3D12_DEBUG` set (Windows CI): the
    /// runtime checks every call the Core makes, and [`assert_no_debug_errors`] fails a test on any
    /// error or corruption it reported. The tests share one device, so an error may surface in a
    /// test other than the one that caused it; the message names the call.
    mod debug_layer {
        use std::sync::Mutex;

        use windows::Win32::Graphics::Direct3D12::*;
        use windows::core::Interface;

        pub(super) struct Queue(pub(super) ID3D12InfoQueue);
        // SAFETY: the info queue is free-threaded; it's used under the mutex.
        unsafe impl Send for Queue {}

        pub(super) static QUEUE: Mutex<Option<Queue>> = Mutex::new(None);

        pub(super) fn enable() {
            let mut debug: Option<ID3D12Debug> = None;
            // SAFETY: a plain query; the layer applies to devices made after it.
            match unsafe { D3D12GetDebugInterface(&mut debug) } {
                // SAFETY: a valid debug interface.
                Ok(()) => unsafe { debug.expect("given on success").EnableDebugLayer() },
                Err(e) => panic!("XSEMU_D3D12_DEBUG is set, but the D3D12 debug layer isn't installed: {e}"),
            }
        }

        pub(super) fn watch(device: &ID3D12Device) {
            let queue: ID3D12InfoQueue = device.cast().expect("a device made under the debug layer has an info queue");
            let mut severities = [D3D12_MESSAGE_SEVERITY_CORRUPTION, D3D12_MESSAGE_SEVERITY_ERROR];
            let filter = D3D12_INFO_QUEUE_FILTER {
                AllowList: D3D12_INFO_QUEUE_FILTER_DESC {
                    NumSeverities: severities.len() as u32,
                    pSeverityList: severities.as_mut_ptr(),
                    ..Default::default()
                },
                ..Default::default()
            };
            // SAFETY: a valid filter for the call.
            unsafe { queue.PushStorageFilter(&filter) }.expect("the storage filter is taken");
            *QUEUE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Queue(queue));
        }

        /// The errors the debug layer stored since the last call, cleared.
        pub(super) fn take() -> Vec<String> {
            let guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            let Some(Queue(queue)) = guard.as_ref() else { return Vec::new() };
            // SAFETY: reads of the queue's own messages into buffers of the sizes it gives.
            unsafe {
                let out = (0..queue.GetNumStoredMessages())
                    .filter_map(|i| {
                        let mut len = 0;
                        queue.GetMessage(i, None, &mut len).ok()?;
                        let mut bytes = vec![0u64; len.div_ceil(8)];
                        let message = bytes.as_mut_ptr().cast::<D3D12_MESSAGE>();
                        queue.GetMessage(i, Some(message), &mut len).ok()?;
                        let m = &*message;
                        let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength.saturating_sub(1));
                        Some(format!("{:?} {}: {}", m.Severity, m.ID.0, String::from_utf8_lossy(text)))
                    })
                    .collect();
                queue.ClearStoredMessages();
                out
            }
        }
    }

    /// Fails the test on any error the D3D12 debug layer reported (with `XSEMU_D3D12_DEBUG`);
    /// nothing without it.
    pub(crate) fn assert_no_debug_errors() {
        let errors = debug_layer::take();
        assert!(errors.is_empty(), "the D3D12 debug layer reported:\n{}", errors.join("\n"));
    }

    /// Prints SKIPPED with `why`, for a test this host can't run; fails the test instead where
    /// `XSEMU_REQUIRE_WARP` is set (Windows CI), so a skip there never passes as a run.
    pub(crate) fn skip(why: &str) {
        assert!(std::env::var_os("XSEMU_REQUIRE_WARP").is_none(), "XSEMU_REQUIRE_WARP is set, but this host can't run the test: {why}");
        println!("SKIPPED: {why}");
    }

    /// The console device as a title gets it, through the export: on WARP (`XSEMU_WARP_DLL`'s when
    /// set, as for the dispatch tests), or on the adapter there is when WARP isn't (Wine). `None`,
    /// after [`skip`], on a machine with neither.
    pub(crate) fn title_device() -> Option<Unknown> {
        {
            let mut host = HOST.lock().unwrap_or_else(|e| e.into_inner());
            if host.is_none() {
                if let Some(path) = std::env::var_os("XSEMU_WARP_DLL") {
                    use windows::Win32::System::LibraryLoader::LoadLibraryW;
                    // SAFETY: loads the WARP the tests were given before any device, so D3D12 takes
                    // it; it stays loaded for the process.
                    if let Err(e) = unsafe { LoadLibraryW(&windows::core::HSTRING::from(path.as_os_str())) } {
                        panic!("XSEMU_WARP_DLL ({}) doesn't load: {e}", path.to_string_lossy());
                    }
                }
                let debug = std::env::var_os("XSEMU_D3D12_DEBUG").is_some();
                if debug {
                    debug_layer::enable();
                }
                match Gpu::new(true).or_else(|_| Gpu::new(false)) {
                    Ok(gpu) => {
                        if debug {
                            debug_layer::watch(&gpu.device);
                        }
                        *host = Some(Host { gpu, raytracing: false })
                    }
                    Err(e) => {
                        skip(&format!("no D3D12 adapter ({e})"));
                        return None;
                    }
                }
            }
        }
        let create = functions().iter().find(|e| e.name == "D3D12XboxCreateDevice").unwrap().address;
        // SAFETY: the export's own signature.
        let create: unsafe extern "system" fn(*mut c_void, *const CreateDeviceParams, *const Guid, *mut *mut c_void) -> Hresult =
            unsafe { std::mem::transmute(create as usize) };
        let params = CreateDeviceParams { version: 0x0002_0004, graphics_queue_ring_bytes: u32::MAX, ..Default::default() };
        let mut out = std::ptr::null_mut();
        // SAFETY: valid parameters and out pointer.
        assert_eq!(unsafe { create(std::ptr::null_mut(), &params, &IID_DEVICE, &mut out) }, S_OK);
        // SAFETY: the reference the export gave.
        unsafe { Unknown::from_raw(out) }
    }

    /// A console device of its own on the same host device, for a test whose assertions need
    /// the device's heaps to itself while other tests run in parallel on the shared one.
    pub(crate) fn private_device() -> Option<Unknown> {
        title_device()?;
        let gpu = HOST.lock().unwrap_or_else(|e| e.into_inner()).as_ref().expect("made above").gpu.clone();
        let params = CreateDeviceParams { version: 0x0002_0004, graphics_queue_ring_bytes: u32::MAX, ..Default::default() };
        let device = ComPtr::new(Device::new(gpu, params, false, Edition::Marked).ok()?);
        Some(device.into())
    }

    /// The host device the title's device is made on.
    pub(crate) fn host_device() -> Option<windows::Win32::Graphics::Direct3D12::ID3D12Device> {
        title_device()?;
        Some(HOST.lock().unwrap_or_else(|e| e.into_inner()).as_ref().expect("made above").gpu.device.clone())
    }

    /// A console device of its own (not the title's) whose queues and lists use `edition`'s tables.
    pub(crate) fn device_in(edition: Edition) -> Option<Unknown> {
        title_device()?;
        let gpu = HOST.lock().unwrap_or_else(|e| e.into_inner()).as_ref().expect("made above").gpu.clone();
        let params = CreateDeviceParams { version: 0x0002_0004, ..Default::default() };
        Some(ComPtr::new(Device::new(gpu, params, false, edition).ok()?).into())
    }

    #[test]
    fn device11_or_a_marked_gdk_gets_the_marked_tables() {
        assert_eq!(edition_for(Some(&IID_DEVICE11), 0), Edition::Marked);
        assert_eq!(edition_for(Some(&IID_DEVICE11), 241000), Edition::Marked);
        assert_eq!(edition_for(Some(&IID_DEVICE), 241000), Edition::Unmarked);
        assert_eq!(edition_for(Some(&IID_DEVICE), 261000), Edition::Marked);
        assert_eq!(edition_for(Some(&IID_DEVICE), 0), Edition::Marked, "an edition nobody told us is the 261000 one");
        assert_eq!(edition_for(None, 241000), Edition::Unmarked);
    }

    #[test]
    fn the_device_answers_its_console_iids_and_is_one_per_process() {
        let Some(d) = title_device() else { return };
        let again = title_device().unwrap();
        assert_eq!(d.as_raw(), again.as_raw());
        let mut out = std::ptr::null_mut();
        assert_eq!(unsafe { d.query(&IID_DEVICE8, &mut out) }, S_OK);
        assert_eq!(out, d.as_raw());
        // SAFETY: the reference QueryInterface gave.
        drop(unsafe { Unknown::from_raw(out) });
        assert_eq!(unsafe { d.query(&IID_GRAPHICS_COMMAND_LIST, &mut out) }, E_NOINTERFACE);
        assert!(out.is_null());
    }

    #[test]
    fn virtual_memory_is_configured_only_before_the_device() {
        let mut c = VirtualMemoryConfig { flags: 1, page_table_4mb_pages: 3, ..Default::default() };
        // SAFETY: a valid block.
        let before = unsafe { configure_virtual_memory(&mut c) };
        assert_eq!((c.min_valid_address, c.max_valid_address), (MIN_GRAPHICS_ADDRESS, MAX_GRAPHICS_ADDRESS));
        let Some(_d) = title_device() else { return };
        let mut c = VirtualMemoryConfig::default();
        // SAFETY: a valid block.
        assert_eq!(unsafe { configure_virtual_memory(&mut c) }, E_FAIL);
        assert_eq!(c.min_valid_address, MIN_GRAPHICS_ADDRESS);
        assert!(before == S_OK || before == E_FAIL, "another test may have made the device first");
        // SAFETY: null is refused.
        assert_eq!(unsafe { configure_virtual_memory(std::ptr::null_mut()) }, E_INVALIDARG);
    }
}
