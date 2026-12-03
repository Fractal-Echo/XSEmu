//! Compute pipelines on the host: the console's pipeline state object, made from a title's container through
//! `compute.rs` against the binding contract's one root signature, and the graphics list's `SetPipelineState`,
//! `Dispatch` and `DispatchX`. Graphics pipelines and draws aren't built; their slots stay named traps.
//!
//! The host root signature (`b0` the user data, `b1` the `Bindings`, both root CBVs, with both descriptor heaps
//! directly indexed) is made once per device, when the first pipeline is. A pipeline keeps the title's root signature
//! as its identity; what binds is the program's own root layout.

use std::ffi::c_void;

use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use xsemu_shader::binding::{BINDINGS, SPACE, USER_DATA};
use xsemu_shader::container::native::RootParam;
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use super::abi::{Guid, Iface};
use super::com::{Class, Com, ComPtr, E_FAIL, E_INVALIDARG, E_NOTIMPL, Hresult, Unknown, hand_out};
use super::compute::{self, ComputeStream, dispatch_groups};
use super::device::{Device, name_host};
use super::failures::failed;
use super::list::GraphicsList;
use super::signature::RootSignature;

/// The host root signature's parameters: `b0` and `b1`.
pub const USER_DATA_PARAM: u32 = 0;
pub const BINDINGS_PARAM: u32 = 1;

/// The console's pipeline state object. Its first field is the 32-byte packet a title's inlined `SetPipelineState`
/// would copy, read only when the list's put buffer has room, which the Core's lists never have; it stays zero.
#[repr(C)]
pub struct PipelineState {
    packet: [u32; 8],
    pub host: ID3D12PipelineState,
    /// Where the program takes its root parameters, for the binder.
    pub layout: Vec<RootParam>,
    pub threads: [u32; 3],
    /// The program's code where it reads it; its address goes in `b0`.
    pub code: super::code::Code,
    /// The root slots the program reads images through.
    pub heap_slots: Vec<u32>,
    /// The title's root signature, kept as the pipeline's identity; `None` when it gave none.
    _root_signature: Option<ComPtr<RootSignature>>,
    device: ComPtr<Device>,
}

impl Class for PipelineState {
    const IFACE: Iface = Iface::PipelineState;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![("GetCachedBlob", get_cached_blob as *const () as usize)]
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.device.clone().into())
    }

    fn named(&self, name: &[u16]) {
        name_host(&self.host, name);
    }
}

/// The binding contract's host root signature, made the first time a device needs it.
pub fn host_root(device: &Device) -> Result<ID3D12RootSignature, Hresult> {
    device
        .compute_root
        .get_or_init(|| {
            let _scope = owner_scope(Owner::TitleGraphics);
            make_root(&device.gpu.device).map_err(|e| e.code().0)
        })
        .clone()
}

fn make_root(device: &ID3D12Device) -> windows::core::Result<ID3D12RootSignature> {
    let cbv = |register| D3D12_ROOT_PARAMETER1 {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                ShaderRegister: register,
                RegisterSpace: SPACE,
                Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let params = [cbv(USER_DATA), cbv(BINDINGS)];
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                    | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
                ..Default::default()
            },
        },
    };
    let mut blob: Option<ID3DBlob> = None;
    // SAFETY: a valid description and out pointer.
    unsafe { D3D12SerializeVersionedRootSignature(&desc, &mut blob, None)? };
    let blob = blob.ok_or_else(|| windows::core::Error::from_hresult(windows::core::HRESULT(E_FAIL)))?;
    // SAFETY: the blob holds the serialized signature.
    unsafe { device.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())) }
}

/// `D3D12_COMPUTE_PIPELINE_STATE_DESC`, the PC's layout, which the console shares.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ComputeDesc {
    pub root_signature: *mut c_void,
    pub cs: *const c_void,
    pub cs_bytes: usize,
    pub node_mask: u32,
    pub cached: *const c_void,
    pub cached_bytes: usize,
    pub flags: u32,
}

const _: () = assert!(size_of::<ComputeDesc>() == 56);

/// `D3D12_PIPELINE_STATE_STREAM_DESC`: the stream's size and its first subobject.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct StreamDesc {
    pub bytes: usize,
    pub stream: *const c_void,
}

/// Makes a compute pipeline from the title's root signature (or null) and container, handing it out as `iid`. A
/// refusal leaves its reason in `why`.
///
/// # Safety
/// `root` is null or a live COM object; `cs` points to `cs_bytes` readable bytes; `iid` and `out` are as for
/// [`hand_out`].
unsafe fn create(
    p: *mut Com<Device>,
    root: *mut c_void,
    cs: *const c_void,
    cs_bytes: usize,
    why: &mut String,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    let _scope = owner_scope(Owner::TitleGraphics);
    let root_signature = if root.is_null() {
        None
    } else {
        // SAFETY: the caller's contract.
        match unsafe { ComPtr::<RootSignature>::from_title(root) } {
            Some(r) => Some(r),
            None => {
                *why = "the root signature isn't one the Core made".into();
                return E_INVALIDARG;
            }
        }
    };
    if cs.is_null() || cs_bytes == 0 {
        *why = "no compute shader".into();
        return E_INVALIDARG;
    }
    // SAFETY: the caller's contract.
    let container = unsafe { std::slice::from_raw_parts(cs.cast::<u8>(), cs_bytes) };
    let program = match compute::prepare(container) {
        Ok(p) => p,
        Err(r) => {
            *why = r.why;
            return r.hr;
        }
    };
    // SAFETY: the table only reaches device methods through our devices.
    let Some(device) = (unsafe { ComPtr::<Device>::from_title(p.cast()) }) else { return E_INVALIDARG };
    let root = match host_root(&device.inner) {
        Ok(r) => r,
        Err(hr) => {
            *why = "the host refused the binding contract's root signature".into();
            return hr;
        }
    };
    let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        // SAFETY: a bitwise copy of the interface pointer without AddRef, used while `root` is alive and never dropped.
        pRootSignature: unsafe { std::mem::transmute_copy(&root) },
        CS: D3D12_SHADER_BYTECODE { pShaderBytecode: program.dxil.as_ptr().cast(), BytecodeLength: program.dxil.len() },
        ..Default::default()
    };
    // SAFETY: a valid description whose pointers outlive the call.
    let host: ID3D12PipelineState = match unsafe { device.inner.gpu.device.CreateComputePipelineState(&desc) } {
        Ok(h) => h,
        Err(e) => {
            *why = "the host refused the translated program".into();
            return e.code().0;
        }
    };
    let code = match device.inner.code.place(&device.inner.gpu.device, &device.inner.bindless, &program.code) {
        Ok(c) => c,
        Err(e) => {
            *why = "no memory the GPU reads for the program's code".into();
            return e.code().0;
        }
    };
    let pipeline = PipelineState {
        packet: [0; 8],
        host,
        layout: program.layout,
        threads: program.threads,
        code,
        heap_slots: program.heap_slots,
        _root_signature: root_signature,
        device,
    };
    // SAFETY: the caller's contract.
    unsafe { hand_out(pipeline, iid, out) }
}

/// The title's IID, for a failure's description.
fn iid_of(iid: *const Guid) -> Option<Guid> {
    // SAFETY: the title's IID, or null; read only to describe a failure.
    (!iid.is_null()).then(|| unsafe { iid.read_unaligned() })
}

/// The title's description, for a failure's description.
fn read<T: Copy>(desc: *const T) -> Option<T> {
    // SAFETY: as above.
    (!desc.is_null()).then(|| unsafe { desc.read_unaligned() })
}

/// `CreateComputePipelineState(desc, iid, out)`.
pub unsafe extern "system" fn create_compute(
    p: *mut Com<Device>,
    desc: *const ComputeDesc,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    let mut why = String::new();
    let hr = match read(desc) {
        // SAFETY: the title's description and out pointer.
        Some(d) => unsafe { create(p, d.root_signature, d.cs, d.cs_bytes, &mut why, iid, out) },
        None => E_INVALIDARG,
    };
    failed(hr, "ID3D12Device::CreateComputePipelineState", || {
        format!("p = {:?}, desc = {:?}, iid = {:?}, out = {:?}: {why}", p, read(desc), iid_of(iid), out)
    })
}

/// `CreateComputePipelineStateX(desc, extension count, extensions, iid, out)`: as `CreateComputePipelineState`.
/// The extensions tune the console's compiler and scheduling, which the host's driver does its own way.
pub unsafe extern "system" fn create_compute_x(
    p: *mut Com<Device>,
    desc: *const ComputeDesc,
    extensions: u32,
    extension: *const c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    let mut why = String::new();
    let hr = match read(desc) {
        // SAFETY: the title's description and out pointer.
        Some(d) => unsafe { create(p, d.root_signature, d.cs, d.cs_bytes, &mut why, iid, out) },
        None => E_INVALIDARG,
    };
    failed(hr, "ID3D12Device::CreateComputePipelineStateX", || {
        format!(
            "p = {:?}, desc = {:?}, extensions = {extensions}, extension = {:?}, iid = {:?}, out = {:?}: {why}",
            p,
            read(desc),
            extension,
            iid_of(iid),
            out
        )
    })
}

/// `CreatePipelineState(stream desc, iid, out)`: a stream holding a compute shader; graphics streams are refused
/// (`E_NOTIMPL`) until graphics pipelines are built.
pub unsafe extern "system" fn create_from_stream(
    p: *mut Com<Device>,
    desc: *const StreamDesc,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    let mut why = String::new();
    let hr = match read(desc) {
        Some(d) if !d.stream.is_null() => {
            // SAFETY: the title's stream of `bytes` bytes.
            let stream = unsafe { std::slice::from_raw_parts(d.stream.cast::<u8>(), d.bytes) };
            match compute::compute_stream(stream) {
                Ok(ComputeStream { root_signature, cs, cs_bytes }) => {
                    // SAFETY: the stream's pointers, which the title vouches for as it would for a description.
                    unsafe { create(p, root_signature as *mut c_void, cs as *const c_void, cs_bytes as usize, &mut why, iid, out) }
                }
                Err(r) => {
                    why = r.why;
                    r.hr
                }
            }
        }
        _ => E_INVALIDARG,
    };
    failed(hr, "ID3D12Device::CreatePipelineState", || {
        format!("p = {:?}, desc = {:?}, iid = {:?}, out = {:?}: {why}", p, read(desc), iid_of(iid), out)
    })
}

/// `GetCachedBlob(out)`: the host's blob would mean nothing to the console's deserializer, so there is none.
unsafe extern "system" fn get_cached_blob(p: *mut Com<PipelineState>, out: *mut *mut c_void) -> Hresult {
    if !out.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *out = std::ptr::null_mut() };
    }
    failed(E_NOTIMPL, "ID3D12PipelineState::GetCachedBlob", || format!("p = {:?}, out = {:?}", p, out))
}

type List = *mut Com<GraphicsList>;

/// `SetPipelineState(pipeline)`: the pipeline the list's dispatches run.
unsafe extern "system" fn set_pipeline_state(p: List, pipeline: *mut c_void) {
    // SAFETY: the title's pipeline pointer.
    match unsafe { ComPtr::<PipelineState>::from_title(pipeline) } {
        // SAFETY: the table only reaches these functions through our graphics lists.
        Some(ps) => unsafe { (*p).inner.rec.set_pipeline(ps) },
        None => {
            failed(E_INVALIDARG, "command list::SetPipelineState", || {
                format!("p = {:?}, pipeline = {:?}: not a pipeline the Core made", p, pipeline)
            });
        }
    }
}

fn dispatch_with(p: List, site: &'static str, groups: impl FnOnce([u32; 3]) -> [u32; 3]) {
    // SAFETY: the table only reaches these functions through our graphics lists.
    if let Err((hr, why)) = unsafe { (*p).inner.rec.dispatch(groups) } {
        failed(hr, site, || format!("p = {p:?}: {why}; the dispatch is dropped"));
    }
}

unsafe extern "system" fn dispatch(p: List, x: u32, y: u32, z: u32) {
    dispatch_with(p, "command list::Dispatch", |_| [x, y, z]);
}

/// `DispatchX(x, y, z, flags)`: with `DISPATCH_THREADS` the counts are threads, rounded up to whole groups.
unsafe extern "system" fn dispatch_x(p: List, x: u32, y: u32, z: u32, flags: u32) {
    dispatch_with(p, "command list::DispatchX", |threads| dispatch_groups([x, y, z], flags, threads));
}

/// The graphics list's pipeline and dispatch methods.
pub fn graphics() -> Vec<(&'static str, usize)> {
    vec![
        ("SetPipelineState", set_pipeline_state as *const () as usize),
        ("Dispatch", dispatch as *const () as usize),
        ("DispatchX", dispatch_x as *const () as usize),
    ]
}
