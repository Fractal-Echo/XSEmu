//! Runs one compute shader on WARP and reads back what it wrote: the GPU half of the shader translator's dispatch
//! tests. The shader comes as our emitter writes it, an unsigned DXIL container; the host's validator (`dxil.dll`)
//! checks and signs it first.
//!
//! The root signature is what a translated test shader declares: parameter 0 a root CBV at `b0, space 0` holding the
//! user data, parameter 1 a root UAV at `u0, space 100`, a raw buffer the dispatch writes and the caller reads back.
//!
//! `XSEMU_WARP_DLL` names a `d3d10warp.dll` to use instead of the system's (it is loaded before the device, so D3D12
//! finds it already in the process); `XSEMU_DXIL_DLL` names the validator, else the newest Windows SDK's is used.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{CloseHandle, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D::Dxc::{
    CLSID_DxcValidator, DxcCreateInstanceProc, DxcValidatorFlags_InPlaceEdit, IDxcBlob, IDxcBlob_Impl, IDxcValidator,
};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4};
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::CreateEventW;
use windows::core::{GUID, HSTRING, Interface, PCSTR, w};
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::{Domain, Owner, charge};

use crate::d3d;

/// What the WARP device and the validator in use can do, and where they were loaded from.
#[derive(Clone, Debug)]
pub struct Caps {
    /// The highest shader model, as `0x66` for 6.6.
    pub shader_model: u32,
    /// `WaveLaneCountMin`, `WaveLaneCountMax`.
    pub wave_lanes: (u32, u32),
    pub warp: PathBuf,
    pub dxil: PathBuf,
}

/// The WARP device, its queue and the validator, made once per process.
pub struct Warp {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    validator: Mutex<IDxcValidator>,
    pub caps: Caps,
}

// SAFETY: D3D12 devices and queues are free-threaded; the validator is only used under its lock.
unsafe impl Send for Warp {}
// SAFETY: as above.
unsafe impl Sync for Warp {}

/// The process's WARP runner: an error when WARP can't run shader model 6.6 with 32-lane waves or there's no validator.
pub fn warp() -> Result<&'static Warp, String> {
    static WARP: OnceLock<Result<Warp, String>> = OnceLock::new();
    WARP.get_or_init(|| {
        let _scope = owner_scope(Owner::GpuStaging);
        Warp::new()
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// Signs `container`, dispatches `groups` with `user_data` at `b0` and an `out_bytes` raw buffer, zero-filled, at
/// `u0, space 100`, and returns that buffer's dwords.
pub fn run_compute(container: &[u8], user_data: &[u32], out_bytes: usize, groups: [u32; 3]) -> Result<Vec<u32>, String> {
    warp()?.run(container, user_data, out_bytes, groups)
}

impl Warp {
    fn new() -> Result<Warp, String> {
        let warp_dll = std::env::var_os("XSEMU_WARP_DLL").map(PathBuf::from);
        if let Some(path) = &warp_dll {
            // SAFETY: loads a DLL the caller named; it stays loaded for the process.
            unsafe { LoadLibraryW(&HSTRING::from(path.as_os_str())) }.map_err(|e| format!("{}: {e}", path.display()))?;
        }
        // SAFETY: plain factory creation and WARP enumeration.
        let adapter: IDXGIAdapter1 = unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).map_err(|e| format!("DXGI: {e}"))?;
            factory.EnumWarpAdapter().map_err(|e| format!("no WARP adapter: {e}"))?
        };
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: a valid adapter and out pointer.
        unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device) }.map_err(|e| format!("WARP device: {e}"))?;
        let device = device.ok_or("WARP device: none")?;
        let warp = module_path(w!("d3d10warp.dll")).ok_or("d3d10warp.dll isn't loaded after creating the WARP device")?;
        if let Some(asked) = &warp_dll
            && !same_file(asked, &warp)
        {
            return Err(format!("XSEMU_WARP_DLL is {} but D3D12 loaded {}", asked.display(), warp.display()));
        }
        let shader_model = shader_model(&device);
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
        // SAFETY: the matching structure and size.
        unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS1, (&raw mut options).cast(), size_of_val(&options) as u32) }
            .map_err(|e| format!("OPTIONS1: {e}"))?;
        let wave_lanes = (options.WaveLaneCountMin, options.WaveLaneCountMax);
        if shader_model < 0x66 || !(wave_lanes.0..=wave_lanes.1).contains(&32) {
            return Err(format!(
                "WARP at {} has shader model {:x}, wave lanes {}..={}; the dispatch tests need 66 and 32 lanes",
                warp.display(),
                shader_model,
                wave_lanes.0,
                wave_lanes.1
            ));
        }
        let queue_desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_COMPUTE, ..Default::default() };
        // SAFETY: a valid device and description.
        let queue: ID3D12CommandQueue = unsafe { device.CreateCommandQueue(&queue_desc) }.map_err(|e| format!("queue: {e}"))?;
        let (validator, dxil) = validator()?;
        Ok(Warp { device, queue, validator: Mutex::new(validator), caps: Caps { shader_model, wave_lanes, warp, dxil } })
    }

    /// [`run_compute`] on this device.
    pub fn run(&self, container: &[u8], user_data: &[u32], out_bytes: usize, groups: [u32; 3]) -> Result<Vec<u32>, String> {
        let _scope = owner_scope(Owner::GpuStaging);
        let validator = self.validator.lock().map_err(|_| "the validator's lock is poisoned")?;
        let signed = sign(&validator, container)?;
        self.dispatch(&signed, user_data, out_bytes, groups).map_err(|e| format!("dispatch: {e}"))
    }

    fn dispatch(&self, shader: &[u8], user_data: &[u32], out_bytes: usize, groups: [u32; 3]) -> windows::core::Result<Vec<u32>> {
        let device = &self.device;
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
                Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 } },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 100 } },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let root = d3d::root_signature(
            device,
            &D3D12_ROOT_SIGNATURE_DESC { NumParameters: params.len() as u32, pParameters: params.as_ptr(), ..Default::default() },
        )?;
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            // SAFETY: a bitwise copy of the interface pointer without AddRef, used while `root` is alive and never dropped.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: shader.as_ptr().cast(), BytecodeLength: shader.len() },
            ..Default::default()
        };
        // SAFETY: a valid description whose pointers outlive the call.
        let pso: ID3D12PipelineState = unsafe { device.CreateComputePipelineState(&desc)? };

        let cb_bytes = (user_data.len() * 4).next_multiple_of(256).max(256) as u64;
        let out_len = (out_bytes.next_multiple_of(4).max(4)) as u64;
        let _charges = [charge(Owner::GpuStaging, Domain::Ram, cb_bytes + out_len), charge(Owner::GpuBuffers, Domain::Vram, out_len)];
        let constants = d3d::buffer(device, D3D12_HEAP_TYPE_UPLOAD, cb_bytes, D3D12_RESOURCE_STATE_GENERIC_READ)?;
        // SAFETY: an upload buffer of `cb_bytes`, written before the dispatch and unmapped after.
        unsafe {
            let mut at: *mut c_void = std::ptr::null_mut();
            constants.Map(0, None, Some(&mut at))?;
            std::ptr::write_bytes(at.cast::<u8>(), 0, cb_bytes as usize);
            std::ptr::copy_nonoverlapping(user_data.as_ptr(), at.cast::<u32>(), user_data.len());
            constants.Unmap(0, None);
        }
        let out_desc = D3D12_RESOURCE_DESC { Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, ..d3d::buffer_desc(out_len) };
        let mut out: Option<ID3D12Resource> = None;
        // SAFETY: valid descriptions and out pointer; a committed resource without CREATE_NOT_ZEROED starts zeroed.
        unsafe {
            device.CreateCommittedResource(
                &d3d::heap(D3D12_HEAP_TYPE_DEFAULT),
                D3D12_HEAP_FLAG_NONE,
                &out_desc,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                None,
                &mut out,
            )?
        };
        let out = out.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        let readback = d3d::buffer(device, D3D12_HEAP_TYPE_READBACK, out_len, D3D12_RESOURCE_STATE_COPY_DEST)?;

        // SAFETY: every object is valid; once the list is submitted, nothing it uses is released before the fence
        // reaches 1, and a failed wait leaks them instead.
        unsafe {
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, &allocator, &pso)?;
            list.SetComputeRootSignature(&root);
            list.SetComputeRootConstantBufferView(0, constants.GetGPUVirtualAddress());
            list.SetComputeRootUnorderedAccessView(1, out.GetGPUVirtualAddress());
            list.Dispatch(groups[0], groups[1], groups[2]);
            list.ResourceBarrier(&[d3d::transition(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            list.CopyBufferRegion(&readback, 0, &out, 0, out_len);
            list.Close()?;
            let submitted: ID3D12CommandList = list.cast()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let event = CreateEventW(None, false, false, None)?;
            self.queue.ExecuteCommandLists(&[Some(submitted)]);
            let waited = self.queue.Signal(&fence, 1).and_then(|()| d3d::wait(&fence, 1, event));
            let _ = CloseHandle(event);
            if let Err(e) = waited {
                std::mem::forget((allocator, list, root, pso, constants, out, readback, fence));
                return Err(e);
            }
            device.GetDeviceRemovedReason()?;
            let mut at: *mut c_void = std::ptr::null_mut();
            readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: out_len as usize }), Some(&mut at))?;
            let words = std::slice::from_raw_parts(at.cast::<u32>(), out_bytes / 4).to_vec();
            readback.Unmap(0, Some(&D3D12_RANGE::default()));
            Ok(words)
        }
    }
}

/// The highest shader model the device reports, as `0x66` for 6.6; 0 when it knows none of 6.0 to 6.9.
fn shader_model(device: &ID3D12Device) -> u32 {
    (D3D_SHADER_MODEL_6_0.0..=D3D_SHADER_MODEL_6_9.0)
        .rev()
        .find_map(|asked| {
            let mut data = D3D12_FEATURE_DATA_SHADER_MODEL { HighestShaderModel: D3D_SHADER_MODEL(asked) };
            // SAFETY: the matching structure and size; a runtime that doesn't know the model asked fails the query.
            unsafe { device.CheckFeatureSupport(D3D12_FEATURE_SHADER_MODEL, (&raw mut data).cast(), size_of_val(&data) as u32) }
                .ok()
                .map(|_| data.HighestShaderModel.0 as u32)
        })
        .unwrap_or(0)
}

fn module_path(name: windows::core::PCWSTR) -> Option<PathBuf> {
    // SAFETY: a lookup of a module already loaded.
    let module: HMODULE = unsafe { GetModuleHandleW(name) }.ok()?;
    let mut buf = [0u16; 1024];
    // SAFETY: a valid module and buffer.
    let len = unsafe { GetModuleFileNameW(Some(module), &mut buf) } as usize;
    (len > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len])))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// `dxil.dll`: `XSEMU_DXIL_DLL`, else the newest Windows SDK's.
fn dxil_path() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("XSEMU_DXIL_DLL") {
        return Ok(PathBuf::from(path));
    }
    let base = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"));
    let bin = base.join(r"Windows Kits\10\bin");
    let version = |name: &str| name.split('.').map(|p| p.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    let mut found: Vec<(Vec<u32>, PathBuf)> = std::fs::read_dir(&bin)
        .map_err(|e| format!("XSEMU_DXIL_DLL isn't set and {} can't be read: {e}", bin.display()))?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let dll = e.path().join(r"x64\dxil.dll");
            (name.starts_with("10.") && dll.is_file()).then(|| (version(&name), dll))
        })
        .collect();
    found.sort();
    found.pop().map(|(_, p)| p).ok_or_else(|| format!("XSEMU_DXIL_DLL isn't set and no SDK under {} has x64\\dxil.dll", bin.display()))
}

fn validator() -> Result<(IDxcValidator, PathBuf), String> {
    let path = dxil_path()?;
    // SAFETY: loads the validator; it stays loaded for the process, as the validator object needs.
    let module = unsafe { LoadLibraryW(&HSTRING::from(path.as_os_str())) }.map_err(|e| format!("{}: {e}", path.display()))?;
    // SAFETY: a valid module and a NUL-terminated name.
    let create = unsafe { GetProcAddress(module, PCSTR(c"DxcCreateInstance".as_ptr().cast())) }
        .ok_or_else(|| format!("{} has no DxcCreateInstance", path.display()))?;
    // SAFETY: DxcCreateInstance has this signature.
    let create: DxcCreateInstanceProc = unsafe { std::mem::transmute(create) };
    let create = create.ok_or("DxcCreateInstance is null")?;
    let mut out: *mut c_void = std::ptr::null_mut();
    // SAFETY: valid GUIDs and out pointer; on success `out` holds an owned IDxcValidator.
    let validator = unsafe {
        create(&CLSID_DxcValidator, &IDxcValidator::IID as *const GUID, &mut out).ok().map_err(|e| format!("DxcCreateInstance: {e}"))?;
        IDxcValidator::from_raw(out)
    };
    Ok((validator, path))
}

/// A blob over bytes the validator may rewrite in place.
#[windows_core::implement(IDxcBlob)]
struct Blob(UnsafeCell<Vec<u8>>);

impl IDxcBlob_Impl for Blob_Impl {
    fn GetBufferPointer(&self) -> *mut c_void {
        // SAFETY: the validator is the only user of the bytes while it holds the blob.
        unsafe { (*self.0.get()).as_mut_ptr().cast() }
    }

    fn GetBufferSize(&self) -> usize {
        // SAFETY: as above.
        unsafe { (*self.0.get()).len() }
    }
}

/// Validates `container` and returns it signed, or the validator's message.
fn sign(validator: &IDxcValidator, container: &[u8]) -> Result<Vec<u8>, String> {
    let blob: IDxcBlob = Blob(UnsafeCell::new(container.to_vec())).into();
    // SAFETY: a valid validator and blob.
    let result = unsafe { validator.Validate(&blob, DxcValidatorFlags_InPlaceEdit) }.map_err(|e| format!("Validate: {e}"))?;
    // SAFETY: a valid result.
    let status = unsafe { result.GetStatus() }.map_err(|e| format!("GetStatus: {e}"))?;
    if status.is_err() {
        // SAFETY: a valid result; the error blob holds text.
        let text = unsafe { result.GetErrorBuffer() }
            .map(|b| unsafe {
                String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned()
            })
            .unwrap_or_default();
        return Err(format!("dxil.dll refused the container ({status:?}): {}", text.trim_end_matches('\0').trim()));
    }
    // SAFETY: the blob is ours and alive.
    let signed = unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()).to_vec() };
    if signed.get(4..20).is_none_or(|digest| digest.iter().all(|b| *b == 0)) {
        return Err("dxil.dll validated the container but didn't sign it".into());
    }
    Ok(signed)
}
