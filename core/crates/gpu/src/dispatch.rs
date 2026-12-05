//! Runs one compute shader on WARP and reads back what it wrote: the GPU half of the shader translator's dispatch
//! tests. The shader comes as our emitter writes it, an unsigned DXIL container; the host's validator (`dxil.dll`)
//! checks and signs it first.
//!
//! One root signature serves every dispatch, the binding contract's (`xsemu_shader::binding`): parameter 0 a root CBV
//! at `b0, space 0` holding the user data, parameter 1 a root CBV at `b1, space 0` holding the [`Bindings`],
//! parameter 2 a root UAV at `u0, space 100`, a raw buffer the dispatch writes and the caller reads back; with
//! `ResourceDescriptorHeap` and `SamplerDescriptorHeap` directly indexed. A shader may declare fewer of these.
//!
//! The CBV/SRV/UAV heap holds the directory's top level, its blocks and the two remaps at the places the Core's own
//! heap gives them (`xs::heaps`), then the raw read view and write twin of the title memory a dispatch is given: its
//! ranges packed page by page into one buffer (`xs::bindless::Packed`), each address at its offset in its 64 KiB page.
//! Pages no range touches stay unmapped. The buffer is in `UNORDERED_ACCESS` for the dispatch, since shaders may write
//! it, so shaders read it through the write view too: a read through the read view of memory in that state is invalid
//! D3D12 (a buffer is in one state at a time), however WARP takes it. For the resource remap, the same views are a
//! read and write pair ([`MEMORY_VIEW`], its write view at `+ uav_offset`), beside a shared null pair ([`NULL_VIEW`]);
//! a dispatch's [`Bound`] gives its tables and the remap over them, which can be longer than the host heap, as a
//! title's console heap can be. Nothing else is mirrored from a console heap.
//!
//! [`hardware`] is the same runner on the first high-performance hardware adapter, and [`Warp::time`] times repeated
//! dispatches with GPU timestamps: for measuring what a translation costs on a real GPU, never in CI.
//!
//! `XSEMU_WARP_DLL` names a `d3d10warp.dll` to use instead of the system's (it is loaded before the device, so D3D12
//! finds it already in the process); `XSEMU_DXIL_DLL` names the validator, else the newest Windows SDK's is used.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{CloseHandle, HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::Dxc::{
    CLSID_DxcValidator, DxcCreateInstanceProc, DxcValidatorFlags_InPlaceEdit, IDxcBlob, IDxcBlob_Impl, IDxcValidator,
};
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_11_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_CREATE_FACTORY_FLAGS, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, IDXGIAdapter1,
    IDXGIFactory4, IDXGIFactory6,
};
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::CreateEventW;
use windows::core::{GUID, HSTRING, Interface, PCSTR, w};
use xsemu_shader::binding::{Bindings, KnownRun, PLAIN_SAMPLERS, TABLES};
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::{Domain, Owner, charge};

use crate::d3d;
use crate::xs::bindless::{Entry, Packed, UNRESOLVED};
use crate::xs::heaps::{DIRECTORY, REMAP, RESOURCE_REMAP, TOP};

/// The title memory's raw read view, after the directory's and the remaps' places, with a write view of it there for
/// the directory and another at `+ UAV_OFFSET` for the resource remap; then the shared null pair (a null raw SRV, and
/// a null raw UAV at `+ UAV_OFFSET`). Resource remap entries name one of the two, read view and write view.
pub const MEMORY_VIEW: u32 = RESOURCE_REMAP + 1;
const MEMORY_UAV: u32 = MEMORY_VIEW + 1;
pub const NULL_VIEW: u32 = MEMORY_UAV + 1;
/// The read views of a dispatch's images ([`Bound::images`]), image `i` at `IMAGES + i`, its write view at
/// `+ uav_offset`; at most [`MAX_IMAGES`].
pub const IMAGES: u32 = NULL_VIEW + 1;
pub const MAX_IMAGES: u32 = 8;
/// Twice the places used, so the upper half, from `UAV_OFFSET`, is all past them.
const HEAP_DESCRIPTORS: u32 = 2 * (IMAGES + MAX_IMAGES);
const UAV_OFFSET: u32 = HEAP_DESCRIPTORS / 2;

/// Bytes of title memory a dispatch sees at `address`.
#[derive(Clone, Copy, Debug)]
pub struct TitleMemory<'a> {
    pub address: u64,
    pub bytes: &'a [u8],
}

/// What the device and the validator in use can do, and where they were loaded from.
#[derive(Clone, Debug)]
pub struct Caps {
    /// The highest shader model, as `0x66` for 6.6.
    pub shader_model: u32,
    /// `WaveLaneCountMin`, `WaveLaneCountMax`.
    pub wave_lanes: (u32, u32),
    /// The adapter's description.
    pub adapter: String,
    /// Where WARP was loaded from; empty on a hardware adapter.
    pub warp: PathBuf,
    pub dxil: PathBuf,
    /// Whether the device has shader model 6.7's advanced texture operations (`D3D12_OPTIONS14`), which a translated
    /// `SampleCmpLevel` needs.
    pub advanced_texture_ops: bool,
}

/// The device (WARP, or the hardware one [`hardware`] gives), its queue and the validator, made once per process.
pub struct Warp {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    validator: Mutex<IDxcValidator>,
    pub caps: Caps,
    /// The debug layer's errors, with `XSEMU_D3D12_DEBUG`: a dispatch the runtime reported one for fails with it.
    info: Option<crate::debug_layer::Info>,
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
        Warp::new(false)
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// The process's runner on the first adapter by high-performance preference that isn't a software one, for measuring: an error when it can't run
/// shader model 6.6 with 32-lane waves or there's no validator.
pub fn hardware() -> Result<&'static Warp, String> {
    static HARDWARE: OnceLock<Result<Warp, String>> = OnceLock::new();
    HARDWARE
        .get_or_init(|| {
            let _scope = owner_scope(Owner::GpuStaging);
            Warp::new(true)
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
    fn new(hardware: bool) -> Result<Warp, String> {
        let warp_dll = std::env::var_os("XSEMU_WARP_DLL").filter(|_| !hardware).map(PathBuf::from);
        if let Some(path) = &warp_dll {
            // SAFETY: loads a DLL the caller named; it stays loaded for the process.
            unsafe { LoadLibraryW(&HSTRING::from(path.as_os_str())) }.map_err(|e| format!("{}: {e}", path.display()))?;
        }
        // SAFETY: plain factory creation and WARP enumeration.
        let adapter: IDXGIAdapter1 = unsafe {
            if hardware {
                let factory: IDXGIFactory6 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).map_err(|e| format!("DXGI: {e}"))?;
                let mut index = 0;
                loop {
                    let adapter: IDXGIAdapter1 = factory
                        .EnumAdapterByGpuPreference(index, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE)
                        .map_err(|e| format!("no hardware adapter: {e}"))?;
                    let software = adapter.GetDesc1().is_ok_and(|d| d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0);
                    if !software {
                        break adapter;
                    }
                    index += 1;
                }
            } else {
                let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).map_err(|e| format!("DXGI: {e}"))?;
                factory.EnumWarpAdapter().map_err(|e| format!("no WARP adapter: {e}"))?
            }
        };
        // SAFETY: a valid adapter.
        let adapter_name = unsafe { adapter.GetDesc1() }
            .map(|d| String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_owned())
            .unwrap_or_default();
        if crate::debug_layer::wanted() {
            crate::debug_layer::enable()?;
        }
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: a valid adapter and out pointer.
        unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device) }.map_err(|e| format!("{adapter_name}: {e}"))?;
        let device = device.ok_or_else(|| format!("{adapter_name}: no device"))?;
        let info = crate::debug_layer::wanted().then(|| crate::debug_layer::Info::new(&device));
        let warp = if hardware {
            PathBuf::new()
        } else {
            module_path(w!("d3d10warp.dll")).ok_or("d3d10warp.dll isn't loaded after creating the WARP device")?
        };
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
                "{} has shader model {:x}, wave lanes {}..={}; the dispatch tests need 66 and 32 lanes",
                adapter_name, shader_model, wave_lanes.0, wave_lanes.1
            ));
        }
        let queue_desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() };
        // SAFETY: a valid device and description.
        let queue: ID3D12CommandQueue = unsafe { device.CreateCommandQueue(&queue_desc) }.map_err(|e| format!("queue: {e}"))?;
        let (validator, dxil) = validator()?;
        let mut options14 = D3D12_FEATURE_DATA_D3D12_OPTIONS14::default();
        // SAFETY: the matching structure and size; a runtime that doesn't know OPTIONS14 fails the query.
        let advanced_texture_ops = unsafe {
            device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS14, (&raw mut options14).cast(), size_of_val(&options14) as u32)
        }
        .is_ok()
            && options14.AdvancedTextureOpsSupported.as_bool();
        let caps = Caps { shader_model, wave_lanes, adapter: adapter_name, warp, dxil, advanced_texture_ops };
        Ok(Warp { device, queue, validator: Mutex::new(validator), caps, info })
    }

    /// [`run_compute`] on this device.
    pub fn run(&self, container: &[u8], user_data: &[u32], out_bytes: usize, groups: [u32; 3]) -> Result<Vec<u32>, String> {
        self.run_with(container, user_data, &[], out_bytes, groups).map(|(dump, _)| dump)
    }

    /// Dispatches with `memory` mapped at its title addresses through the binding contract's directory, and returns
    /// the dump and each range's bytes after the dispatch (shaders may write title memory).
    pub fn run_with(
        &self,
        container: &[u8],
        user_data: &[u32],
        memory: &[TitleMemory<'_>],
        out_bytes: usize,
        groups: [u32; 3],
    ) -> Result<(Vec<u32>, Vec<Vec<u8>>), String> {
        self.run_bound(container, user_data, memory, Bound::default(), out_bytes, groups)
    }

    /// [`Warp::run_with`] with `bound`'s descriptor tables and resource remap in `b1`.
    pub fn run_bound(
        &self,
        container: &[u8],
        user_data: &[u32],
        memory: &[TitleMemory<'_>],
        bound: Bound<'_>,
        out_bytes: usize,
        groups: [u32; 3],
    ) -> Result<(Vec<u32>, Vec<Vec<u8>>), String> {
        let _scope = owner_scope(Owner::GpuStaging);
        let packed = Packed::new(memory.iter().map(|m| (m.address, m.bytes.len() as u64)))?;
        let validator = self.validator.lock().map_err(|_| "the validator's lock is poisoned")?;
        let signed = sign(&validator, container)?;
        self.dispatch(&signed, memory, &packed, Dispatch { user_data, out_bytes, groups, repeats: 0, draw: None, bound, split: None })
            .map(|ran| (ran.dump, ran.ranges))
            .map_err(|e| format!("dispatch: {e}"))
    }

    /// [`Warp::run_bound`] for a program in parts (`xsemu_shader::translate::split`): `parts` in order, each a dispatch
    /// of `groups` on the same list with a UAV barrier between, and the scratch at `u0, space 101` holding every group,
    /// `group_bytes` each, and its header at `b2`.
    #[allow(clippy::too_many_arguments)]
    pub fn run_split(
        &self,
        parts: &[&[u8]],
        group_bytes: u64,
        user_data: &[u32],
        memory: &[TitleMemory<'_>],
        bound: Bound<'_>,
        out_bytes: usize,
        groups: [u32; 3],
    ) -> Result<(Vec<u32>, Vec<Vec<u8>>), String> {
        let _scope = owner_scope(Owner::GpuStaging);
        let (first, rest) = parts.split_first().ok_or("no parts")?;
        let packed = Packed::new(memory.iter().map(|m| (m.address, m.bytes.len() as u64)))?;
        let validator = self.validator.lock().map_err(|_| "the validator's lock is poisoned")?;
        let signed = sign(&validator, first)?;
        let rest = rest.iter().map(|p| sign(&validator, p)).collect::<Result<Vec<_>, _>>()?;
        drop(validator);
        let split = Some(SplitRun { parts: &rest, group_bytes });
        self.dispatch(&signed, memory, &packed, Dispatch { user_data, out_bytes, groups, repeats: 0, draw: None, bound, split })
            .map(|ran| (ran.dump, ran.ranges))
            .map_err(|e| format!("dispatch: {e}"))
    }

    /// Draws one triangle over a viewport of `size` pixels with the vertex shader `vertex` (three vertices, no input
    /// layout), through the geometry shader `geometry` if there is one, and the pixel shader `pixel` into `targets`, with the binding contract's root signature as
    /// [`Warp::run_with`] has it, and returns what `run_with` does and the targets' pixels. Pixel shaders need shader
    /// model 6.7.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_with(
        &self,
        vertex: &[u8],
        geometry: Option<&[u8]>,
        pixel: &[u8],
        user_data: &[u32],
        memory: &[TitleMemory<'_>],
        out_bytes: usize,
        size: [u32; 2],
        targets: Targets,
    ) -> Result<Drawn, String> {
        self.draw_bound(vertex, geometry, pixel, user_data, memory, Bound::default(), out_bytes, size, targets)
    }

    /// [`Warp::draw_with`] with `bound`'s descriptor tables, resource remap and images, as [`Warp::run_bound`] has them.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_bound(
        &self,
        vertex: &[u8],
        geometry: Option<&[u8]>,
        pixel: &[u8],
        user_data: &[u32],
        memory: &[TitleMemory<'_>],
        bound: Bound<'_>,
        out_bytes: usize,
        size: [u32; 2],
        targets: Targets,
    ) -> Result<Drawn, String> {
        if self.caps.shader_model < 0x67 {
            return Err(format!("{} has shader model {:x}; pixel shaders need 67", self.caps.adapter, self.caps.shader_model));
        }
        let _scope = owner_scope(Owner::GpuStaging);
        let packed = Packed::new(memory.iter().map(|m| (m.address, m.bytes.len() as u64)))?;
        let validator = self.validator.lock().map_err(|_| "the validator's lock is poisoned")?;
        let (vertex, pixel) = (sign(&validator, vertex)?, sign(&validator, pixel)?);
        let geometry = geometry.map(|g| sign(&validator, g)).transpose()?;
        drop(validator);
        let draw = Some(Draw { vertex: &vertex, geometry: geometry.as_deref(), size, targets });
        self.dispatch(&pixel, memory, &packed, Dispatch { user_data, out_bytes, groups: [0; 3], repeats: 0, draw, bound, split: None })
            .map(|ran| Drawn { dump: ran.dump, ranges: ran.ranges, targets: ran.targets })
            .map_err(|e| format!("draw: {e}"))
    }

    /// Why this device can't run a translated program's DXIL container, if it can't: the shader model the program
    /// declares is past the device's, or its features (`SFI0`) ask for advanced texture operations the device lacks.
    /// Every stage alike; a test skips such a program rather than fail on it.
    pub fn lacks(&self, container: &[u8]) -> Option<String> {
        let dxbc = xsemu_shader::container::Dxbc::parse(container).ok()?;
        let program = dxbc.part(xsemu_shader::container::FourCC::DXIL)?;
        let version = u32::from_le_bytes(program.get(..4)?.try_into().ok()?);
        let model = version & 0xFF;
        if model > self.caps.shader_model {
            return Some(format!("{} has shader model {:x}; the program needs {model:x}", self.caps.adapter, self.caps.shader_model));
        }
        let features = dxbc
            .part(xsemu_shader::container::FourCC::SFI0)
            .and_then(|f| f.get(..8))
            .map_or(0, |f| u64::from_le_bytes(f.try_into().expect("8 bytes")));
        (features & ADVANCED_TEXTURE_OPS != 0 && !self.caps.advanced_texture_ops)
            .then(|| format!("{} has no advanced texture operations; the program needs them", self.caps.adapter))
    }

    /// Dispatches as [`Warp::run_with`] does, then `repeats` more times, and returns each repeat's GPU time in
    /// microseconds, from timestamps on either side of it. The first dispatch warms the pipeline up.
    pub fn time(
        &self,
        container: &[u8],
        user_data: &[u32],
        memory: &[TitleMemory<'_>],
        out_bytes: usize,
        groups: [u32; 3],
        repeats: u32,
    ) -> Result<Vec<f64>, String> {
        let _scope = owner_scope(Owner::GpuStaging);
        let packed = Packed::new(memory.iter().map(|m| (m.address, m.bytes.len() as u64)))?;
        let validator = self.validator.lock().map_err(|_| "the validator's lock is poisoned")?;
        let signed = sign(&validator, container)?;
        drop(validator);
        // SAFETY: a valid queue.
        let frequency = unsafe { self.queue.GetTimestampFrequency() }.map_err(|e| format!("timestamp frequency: {e}"))?;
        let ran = self
            .dispatch(
                &signed,
                memory,
                &packed,
                Dispatch { user_data, out_bytes, groups, repeats, draw: None, bound: Bound::default(), split: None },
            )
            .map_err(|e| format!("dispatch: {e}"))?;
        Ok(ran.ticks.chunks(2).map(|t| t[1].saturating_sub(t[0]) as f64 * 1e6 / frequency as f64).collect())
    }

    fn dispatch(&self, shader: &[u8], memory: &[TitleMemory<'_>], packed: &Packed, d: Dispatch<'_>) -> windows::core::Result<Ran> {
        let Dispatch { user_data, out_bytes, groups, repeats, draw, bound, split } = d;
        let device = &self.device;
        let root_descriptor = |kind, register, space| D3D12_ROOT_PARAMETER1 {
            ParameterType: kind,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                    ShaderRegister: register,
                    RegisterSpace: space,
                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        let mut params = vec![
            root_descriptor(D3D12_ROOT_PARAMETER_TYPE_CBV, 0, 0),
            root_descriptor(D3D12_ROOT_PARAMETER_TYPE_CBV, 1, 0),
            root_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0, 100),
        ];
        if split.is_some() {
            params.push(root_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0, xsemu_shader::translate::split::SPLIT_SPACE));
            params.push(root_descriptor(D3D12_ROOT_PARAMETER_TYPE_CBV, xsemu_shader::translate::split::HEADER_REGISTER, 0));
            params.push(root_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 0, xsemu_shader::translate::split::SPLIT_SPACE));
        }
        let root = root_signature(
            device,
            &params,
            D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
        )?;
        let bytecode = |code: &[u8]| D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() };
        // SAFETY: valid descriptions whose pointers outlive the calls; the root signature is a bitwise copy of the
        // interface pointer without AddRef, used while `root` is alive and never dropped.
        let pso: ID3D12PipelineState = unsafe {
            match &draw {
                None => device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: bytecode(shader),
                    ..Default::default()
                })?,
                Some(draw) => {
                    let mut blend = D3D12_BLEND_DESC::default();
                    blend.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
                    let t = draw.targets;
                    let mut formats = [DXGI_FORMAT_UNKNOWN; 8];
                    formats[..t.colour as usize].fill(COLOUR_FORMAT);
                    let depth = D3D12_DEPTH_STENCIL_DESC {
                        DepthEnable: t.depth.into(),
                        DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                        DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                        ..Default::default()
                    };
                    device.CreateGraphicsPipelineState(&D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                        NumRenderTargets: t.colour,
                        RTVFormats: formats,
                        DSVFormat: if t.depth { DEPTH_FORMAT } else { DXGI_FORMAT_UNKNOWN },
                        DepthStencilState: depth,
                        pRootSignature: std::mem::transmute_copy(&root),
                        VS: bytecode(draw.vertex),
                        GS: draw.geometry.map(bytecode).unwrap_or_default(),
                        PS: bytecode(shader),
                        BlendState: blend,
                        SampleMask: u32::MAX,
                        RasterizerState: D3D12_RASTERIZER_DESC {
                            FillMode: D3D12_FILL_MODE_SOLID,
                            CullMode: D3D12_CULL_MODE_NONE,
                            DepthClipEnable: true.into(),
                            ..Default::default()
                        },
                        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        ..Default::default()
                    })?
                }
            }
        };
        let parts: Vec<ID3D12PipelineState> = split
            .as_ref()
            .map_or(&[][..], |s| s.parts)
            .iter()
            .map(|code| {
                // SAFETY: as for `pso`.
                unsafe {
                    device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        pRootSignature: std::mem::transmute_copy(&root),
                        CS: bytecode(code),
                        ..Default::default()
                    })
                }
            })
            .collect::<windows::core::Result<_>>()?;

        let mut vertex_buffers = [[0; 4]; xsemu_shader::binding::VERTEX_BUFFER_SLOTS as usize];
        for (v, given) in vertex_buffers.iter_mut().zip(bound.vertex_buffers) {
            *v = *given;
        }
        let mut bindings = Bindings {
            directory_top: TOP,
            directory: DIRECTORY,
            sampler_remap: REMAP,
            null_write_view: NULL_VIEW + UAV_OFFSET,
            resource_remap: RESOURCE_REMAP,
            tables: bound.tables,
            start_instance: 0,
            clock: 0,
            first_vertex: 0,
            null_view: NULL_VIEW,
            reserved: [0; 2],
            vertex_buffers,
            known_runs: Default::default(),
        };
        let reads = if bound.remap.is_empty() { &[NULL_VIEW][..] } else { bound.remap };
        let resource_remap: Vec<[u32; 2]> = reads.iter().map(|&r| [r, r + UAV_OFFSET]).collect();
        let directory = packed.directory(MEMORY_VIEW, MEMORY_UAV);
        for (entry, &(address, bytes)) in bindings.known_runs.iter_mut().zip(bound.known_runs) {
            let (srv, uav, delta) = directory.run_covering(address, bytes).unwrap_or((NULL_VIEW, NULL_VIEW + UAV_OFFSET, 0));
            *entry = KnownRun { srv, uav, delta, reserved: 0 };
        }
        let mut entries: Vec<Entry> = directory.blocks.iter().flatten().copied().collect();
        if entries.is_empty() {
            entries.push(Entry::UNMAPPED);
        }
        let mut title = vec![0u8; packed.bytes() as usize];
        for m in memory {
            for (host, from, len) in packed.pieces(m.address, m.bytes.len() as u64) {
                title[host as usize..(host + len) as usize].copy_from_slice(&m.bytes[from as usize..(from + len) as usize]);
            }
        }

        let cb_bytes = (user_data.len() * 4).next_multiple_of(256).max(256) as u64;
        let bindings_bytes = u64::from(Bindings::DWORDS * 4).next_multiple_of(256);
        let directory_bytes = (directory.top.len() + entries.len() * 4) as u64 * 4;
        let out_len = (out_bytes.next_multiple_of(4).max(4)) as u64;
        let title_len = title.len() as u64;
        let timestamp_bytes = 16 * u64::from(repeats);
        let _charges = [
            charge(
                Owner::GpuStaging,
                Domain::Ram,
                cb_bytes
                    + bindings_bytes
                    + directory_bytes
                    + 4
                    + 8 * resource_remap.len() as u64
                    + out_len
                    + 2 * title_len
                    + timestamp_bytes,
            ),
            charge(Owner::GpuBuffers, Domain::Vram, out_len + title_len),
        ];
        let constants = upload(device, as_bytes(user_data), cb_bytes)?;
        let bindings = upload(device, as_bytes(&bindings.dwords()), bindings_bytes)?;
        let top = upload(device, as_bytes(&directory.top), directory.top.len() as u64 * 4)?;
        let blocks = upload(device, as_bytes(&entries), size_of_val(entries.as_slice()) as u64)?;
        let remap = upload(device, as_bytes(&[0u32]), 4)?;
        let resources = upload(device, as_bytes(&resource_remap), 8 * resource_remap.len() as u64)?;
        let out = uav_buffer(device, out_len, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
        let held = u64::from(groups[0]) * u64::from(groups[1]) * u64::from(groups[2]);
        let scratch = match &split {
            Some(s) => {
                let header = [groups[0], groups[1], held as u32, 0, 0, 0, 0, 0];
                let bytes = (held * s.group_bytes).max(4);
                SCRATCH_BYTES_PEEK.store(bytes, std::sync::atomic::Ordering::Relaxed);
                Some((uav_buffer(device, bytes, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?, upload(device, as_bytes(&header), 256)?))
            }
            None => None,
        };
        let readback = d3d::buffer(device, D3D12_HEAP_TYPE_READBACK, out_len, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let title_buffers = if title.is_empty() {
            None
        } else {
            let host = uav_buffer(device, title_len, D3D12_RESOURCE_STATE_COPY_DEST)?;
            let readback = d3d::buffer(device, D3D12_HEAP_TYPE_READBACK, title_len, D3D12_RESOURCE_STATE_COPY_DEST)?;
            Some((host, upload(device, &title, title_len)?, readback))
        };

        // SAFETY: valid descriptions.
        let (heap, samplers): (ID3D12DescriptorHeap, ID3D12DescriptorHeap) = unsafe {
            let desc = |kind, count| D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: count,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            };
            (
                device.CreateDescriptorHeap(&desc(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, HEAP_DESCRIPTORS))?,
                device.CreateDescriptorHeap(&desc(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, 2 * PLAIN_SAMPLERS))?,
            )
        };
        // SAFETY: plain queries.
        let (start, stride) = unsafe {
            (heap.GetCPUDescriptorHandleForHeapStart().ptr, device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV))
        };
        let at = |index: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + (index * stride) as usize };
        let structured = |buffer: &ID3D12Resource, count: usize, stride: u32, index: u32| {
            let desc = srv_desc(DXGI_FORMAT_UNKNOWN, count as u32, stride, D3D12_BUFFER_SRV_FLAG_NONE);
            // SAFETY: a valid buffer and a view inside it; the handle is inside the heap.
            unsafe { device.CreateShaderResourceView(buffer, Some(&desc), at(index)) };
        };
        structured(&top, directory.top.len(), 4, TOP);
        structured(&blocks, entries.len(), size_of::<Entry>() as u32, DIRECTORY);
        structured(&remap, 1, 4, REMAP);
        structured(&resources, resource_remap.len(), 8, RESOURCE_REMAP);
        let raw_views = |elements: u32| {
            let srv = srv_desc(DXGI_FORMAT_R32_TYPELESS, elements, 0, D3D12_BUFFER_SRV_FLAG_RAW);
            let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV { NumElements: elements, Flags: D3D12_BUFFER_UAV_FLAG_RAW, ..Default::default() },
                },
            };
            (srv, uav)
        };
        let memory_views = title_buffers.as_ref().map(|(host, _, _)| (host, (title_len / 4) as u32));
        for (resource, place, elements) in
            [(memory_views.map(|(h, _)| h), MEMORY_VIEW, memory_views.map_or(1, |(_, n)| n)), (None, NULL_VIEW, 1)]
        {
            let (srv, uav) = raw_views(elements);
            // SAFETY: valid views over a whole buffer that allows unordered access, or null views; the handles are
            // inside the heap.
            unsafe {
                device.CreateShaderResourceView(resource, Some(&srv), at(place));
                device.CreateUnorderedAccessView(resource, None, Some(&uav), at(place + UAV_OFFSET));
                if place == MEMORY_VIEW {
                    device.CreateUnorderedAccessView(resource, None, Some(&uav), at(MEMORY_UAV));
                }
            }
        }
        let sampler = D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        // SAFETY: plain queries.
        let (sampler_start, sampler_stride) = unsafe {
            (samplers.GetCPUDescriptorHandleForHeapStart().ptr, device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER))
        };
        if bound.samplers.len() > PLAIN_SAMPLERS as usize {
            return Err(windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG));
        }
        let mut descs = Vec::new();
        for words in bound.samplers {
            let s =
                crate::xs::translate::sampler(words).ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG))?;
            descs.push((crate::xs::mirror::sampler(&s), crate::xs::mirror::sampler(&crate::xs::translate::without_comparison(s))));
        }
        if descs.is_empty() {
            descs.push((sampler, sampler));
        }
        for (i, (desc, plain)) in descs.iter().enumerate() {
            for (at, desc) in [(i as u32, desc), (i as u32 + PLAIN_SAMPLERS, plain)] {
                let at = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: sampler_start + at as usize * sampler_stride as usize };
                // SAFETY: a valid description; the handle is inside the sampler heap.
                unsafe { device.CreateSampler(desc, at) };
            }
        }
        let textures = Textures::new(device, bound.images, memory, at).map_err(context("the images"))?;

        // SAFETY: every object is valid; once the list is submitted, nothing it uses is released before the fence
        // reaches 1, and a failed wait leaks them instead.
        unsafe {
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, &pso)?;
            list.SetDescriptorHeaps(&[Some(heap.clone()), Some(samplers.clone())]);
            if let Some((host, init, _)) = &title_buffers {
                list.CopyBufferRegion(host, 0, init, 0, title_len);
                list.ResourceBarrier(&[d3d::transition(host, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            }
            textures.fill(&list);
            let rendered = match &draw {
                Some(d) => Some(Rendered::new(device, d.size, d.targets)?),
                None => None,
            };
            match &draw {
                None => {
                    list.SetComputeRootSignature(&root);
                    list.SetComputeRootConstantBufferView(0, constants.GetGPUVirtualAddress());
                    list.SetComputeRootConstantBufferView(1, bindings.GetGPUVirtualAddress());
                    list.SetComputeRootUnorderedAccessView(2, out.GetGPUVirtualAddress());
                    if let Some((scratch, header)) = &scratch {
                        list.SetComputeRootUnorderedAccessView(3, scratch.GetGPUVirtualAddress());
                        list.SetComputeRootConstantBufferView(4, header.GetGPUVirtualAddress());
                        list.SetComputeRootShaderResourceView(5, header.GetGPUVirtualAddress());
                    }
                    list.Dispatch(groups[0], groups[1], groups[2]);
                    let all = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
                    for part in &parts {
                        list.ResourceBarrier(std::slice::from_ref(&all));
                        list.SetPipelineState(part);
                        list.Dispatch(groups[0], groups[1], groups[2]);
                    }
                }
                Some(Draw { size: [w, h], .. }) => {
                    list.SetGraphicsRootSignature(&root);
                    list.SetGraphicsRootConstantBufferView(0, constants.GetGPUVirtualAddress());
                    list.SetGraphicsRootConstantBufferView(1, bindings.GetGPUVirtualAddress());
                    list.SetGraphicsRootUnorderedAccessView(2, out.GetGPUVirtualAddress());
                    let viewport =
                        D3D12_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: *w as f32, Height: *h as f32, MinDepth: 0.0, MaxDepth: 1.0 };
                    list.RSSetViewports(&[viewport]);
                    list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: *w as i32, bottom: *h as i32 }]);
                    list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                    if let Some(r) = &rendered {
                        r.bind(&list);
                    }
                    list.DrawInstanced(3, 1, 0, 0);
                    if let Some(r) = &rendered {
                        r.copy(&list);
                    }
                }
            }
            let timestamps = 2 * repeats;
            let queries = if repeats == 0 {
                None
            } else {
                let desc = D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: timestamps, NodeMask: 0 };
                let mut heap: Option<ID3D12QueryHeap> = None;
                device.CreateQueryHeap(&desc, &mut heap)?;
                let heap = heap.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
                let back = d3d::buffer(device, D3D12_HEAP_TYPE_READBACK, timestamp_bytes, D3D12_RESOURCE_STATE_COPY_DEST)?;
                let barrier = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::transmute_copy(&out) }),
                    },
                    ..Default::default()
                };
                for r in 0..repeats {
                    list.ResourceBarrier(std::slice::from_ref(&barrier));
                    list.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, 2 * r);
                    list.Dispatch(groups[0], groups[1], groups[2]);
                    list.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, 2 * r + 1);
                }
                list.ResolveQueryData(&heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, timestamps, &back, 0);
                Some((heap, back))
            };
            textures.copy(&list);
            list.ResourceBarrier(&[d3d::transition(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            list.CopyBufferRegion(&readback, 0, &out, 0, out_len);
            let peek_back = match &scratch {
                Some((sc, _)) => {
                    let n = SCRATCH_BYTES_PEEK.load(std::sync::atomic::Ordering::Relaxed);
                    let back = d3d::buffer(device, D3D12_HEAP_TYPE_READBACK, n, D3D12_RESOURCE_STATE_COPY_DEST)?;
                    list.ResourceBarrier(&[d3d::transition(sc, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    list.CopyBufferRegion(&back, 0, sc, 0, n);
                    Some((back, n))
                }
                None => None,
            };
            if let Some((host, _, back)) = &title_buffers {
                list.ResourceBarrier(&[d3d::transition(host, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                list.CopyBufferRegion(back, 0, host, 0, title_len);
            }
            list.Close().map_err(context("closing the command list"))?;
            let submitted: ID3D12CommandList = list.cast()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let event = CreateEventW(None, false, false, None)?;
            self.queue.ExecuteCommandLists(&[Some(submitted)]);
            let waited = self.queue.Signal(&fence, 1).and_then(|()| d3d::wait(&fence, 1, event));
            let _ = CloseHandle(event);
            if let Err(e) = waited {
                std::mem::forget((
                    allocator,
                    list,
                    root,
                    pso,
                    (constants, bindings, top, blocks, remap, resources),
                    (heap, samplers),
                    out,
                    readback,
                ));
                std::mem::forget((title_buffers, fence, queries, rendered, textures, parts, scratch));
                return Err(e);
            }
            device.GetDeviceRemovedReason().map_err(context("the device after the dispatch"))?;
            let words = read_back(&readback, out_bytes / 4 * 4)?;
            if let Some((back, n)) = &peek_back {
                let b = read_back(back, *n as usize)?;
                *PEEK.lock().unwrap() = b.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
            }
            let words = words.as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect();
            let title = match &title_buffers {
                Some((_, _, back)) => read_back(back, title_len as usize)?,
                None => Vec::new(),
            };
            let mut ranges: Vec<Vec<u8>> = memory
                .iter()
                .map(|m| {
                    let mut bytes = vec![0; m.bytes.len()];
                    for (host, from, len) in packed.pieces(m.address, m.bytes.len() as u64) {
                        bytes[from as usize..(from + len) as usize].copy_from_slice(&title[host as usize..(host + len) as usize]);
                    }
                    bytes
                })
                .collect();
            textures.read(memory, &mut ranges).map_err(context("reading the images back"))?;
            let ticks = match &queries {
                Some((_, back)) => {
                    read_back(back, timestamps as usize * 8)?.as_chunks::<8>().0.iter().map(|t| u64::from_le_bytes(*t)).collect()
                }
                None => Vec::new(),
            };
            let targets = match &rendered {
                Some(r) => r.read()?,
                None => Vec::new(),
            };
            if let Some(errors) = self.info.as_ref().map(crate::debug_layer::Info::take).filter(|e| !e.is_empty()) {
                eprintln!("the D3D12 debug layer reported:\n{}", errors.join("\n"));
                return Err(windows::core::Error::from(windows::Win32::Foundation::E_FAIL));
            }
            Ok(Ran { dump: words, ranges, ticks, targets })
        }
    }
}

/// One dispatch: its user data, dump size and groups, how many timed repeats follow it, and its tables and resource
/// remap; or one draw instead.
struct Dispatch<'a> {
    user_data: &'a [u32],
    out_bytes: usize,
    groups: [u32; 3],
    repeats: u32,
    draw: Option<Draw<'a>>,
    bound: Bound<'a>,
    split: Option<SplitRun<'a>>,
}

/// A program in parts: the signed parts after the first, and the scratch bytes each group takes.
struct SplitRun<'a> {
    parts: &'a [Vec<u8>],
    group_bytes: u64,
}

/// What a dispatch's `b1` resolves its descriptor tables to: `tables` as [`Bindings::tables`] has them, indexing
/// `remap`, the resource remap, whose entries are [`MEMORY_VIEW`], [`NULL_VIEW`] or [`IMAGES`] plus an image's index
/// in `images`. With no remap, the remap is one entry naming the null pair. `samplers` are the S#s of the program's
/// static samplers (`Translated::samplers`), sampler `i` made at `SamplerDescriptorHeap[i]` and its twin without a
/// depth comparison `PLAIN_SAMPLERS` above it; with none, both places hold a point sampler. `vertex_buffers` are a
/// draw's V#s, slot by slot from 0, in `b1` (`Bindings::vertex_buffers`). `known_runs` are the ranges of `b1`'s known
/// runs, entry by entry, each the run of packed pages that holds it (or the null pair where one doesn't).
#[derive(Clone, Copy, Debug)]
pub struct Bound<'a> {
    pub tables: [u32; TABLES],
    pub remap: &'a [u32],
    pub images: &'a [Image],
    pub samplers: &'a [[u32; 4]],
    pub vertex_buffers: &'a [[u32; 4]],
    pub known_runs: &'a [(u64, u64)],
}

impl Default for Bound<'_> {
    fn default() -> Self {
        Bound { tables: [UNRESOLVED; TABLES], remap: &[], images: &[], samplers: &[], vertex_buffers: &[], known_runs: &[] }
    }
}

/// An image a dispatch reads or writes: a texture of DXGI `format` and MIMG dimension `dim` (0 1D, 1 2D, 2 3D, 3 cube,
/// its layers six faces a cube and read as a cube array, 4 1D array, 5 2D array), `size` its width, height (1 for 1D) and depth or layers (1 for neither), whose texels are the
/// title memory at `address`: `texel_bytes` each, rows `row_pitch` apart, slices or layers `slice_pitch` apart. What
/// the dispatch leaves in it is that memory after it. A `written` image is in `UNORDERED_ACCESS` for the dispatch, any
/// other in the shader-resource states.
#[derive(Clone, Copy, Debug)]
pub struct Image {
    pub format: u32,
    pub dim: u8,
    pub size: [u32; 3],
    pub texel_bytes: u32,
    pub address: u64,
    pub row_pitch: u32,
    pub slice_pitch: u32,
    pub written: bool,
}

impl Image {
    fn arrayed(&self) -> bool {
        matches!(self.dim, 3..=5)
    }

    /// The texture's subresources: one per layer, or one.
    fn subresources(&self) -> u32 {
        if self.arrayed() { self.size[2] } else { 1 }
    }

    /// Where texel row `y` of slice or layer `z` starts in title memory.
    fn row(&self, y: u32, z: u32) -> u64 {
        self.address + u64::from(z) * u64::from(self.slice_pitch) + u64::from(y) * u64::from(self.row_pitch)
    }
}

/// A dispatch's images: each texture with its upload and readback buffers and the footprint of each subresource in
/// them.
struct Textures {
    each: Vec<Texture>,
    _charges: [xsemu_telemetry::Charge; 2],
}

/// One image's texture, its upload and readback buffers of `total` bytes, each subresource's footprint in them, and the
/// bytes of a row of its texels.
struct Texture {
    image: Image,
    texture: ID3D12Resource,
    up: ID3D12Resource,
    back: ID3D12Resource,
    footprints: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
    row_bytes: usize,
    total: u64,
}

impl Textures {
    /// The textures of `images`, filled from title memory, with their views at [`IMAGES`] and `+ uav_offset`.
    fn new(
        device: &ID3D12Device,
        images: &[Image],
        memory: &[TitleMemory<'_>],
        at: impl Fn(u32) -> D3D12_CPU_DESCRIPTOR_HANDLE,
    ) -> windows::core::Result<Textures> {
        let invalid = || windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG);
        if images.len() > MAX_IMAGES as usize {
            return Err(invalid());
        }
        let mut each = Vec::new();
        let mut staged = 0;
        for (i, image) in images.iter().enumerate() {
            let [w, h, d] = image.size;
            let (dimension, height) = match image.dim {
                0 | 4 => (D3D12_RESOURCE_DIMENSION_TEXTURE1D, 1),
                1 | 3 | 5 => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, h),
                2 => (D3D12_RESOURCE_DIMENSION_TEXTURE3D, h),
                _ => return Err(invalid()),
            };
            let layers = if image.arrayed() || image.dim == 2 { d } else { 1 };
            let format = DXGI_FORMAT(image.format as i32);
            let desc = D3D12_RESOURCE_DESC {
                Dimension: dimension,
                Width: w.into(),
                Height: height,
                DepthOrArraySize: u16::try_from(layers).map_err(|_| invalid())?,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            };
            let n = image.subresources();
            let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n as usize];
            let mut texture: Option<ID3D12Resource> = None;
            let mut total = 0u64;
            // SAFETY: valid descriptions and out pointers, `footprints` holding one per subresource.
            unsafe {
                let heap = d3d::heap(D3D12_HEAP_TYPE_DEFAULT);
                device
                    .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut texture)
                    .map_err(context(&format!("image {i}'s texture")))?;
                device.GetCopyableFootprints(&desc, 0, n, 0, Some(footprints.as_mut_ptr()), None, None, Some(&mut total));
            }
            let texture = texture.ok_or_else(invalid)?;
            let mut data = vec![0u8; total as usize];
            let row_bytes = (w * image.texel_bytes) as usize;
            for (sub, f) in footprints.iter().enumerate() {
                for z in 0..f.Footprint.Depth {
                    for y in 0..f.Footprint.Height {
                        let to = f.Offset as usize + ((z * f.Footprint.Height + y) * f.Footprint.RowPitch) as usize;
                        let from = image.row(y, z + sub as u32);
                        data[to..to + row_bytes].copy_from_slice(&title_bytes(memory, from, row_bytes));
                    }
                }
            }
            let up = upload(device, &data, total)?;
            let back = d3d::buffer(device, D3D12_HEAP_TYPE_READBACK, total, D3D12_RESOURCE_STATE_COPY_DEST)?;
            staged += 2 * total;
            let mut srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: format,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                ..Default::default()
            };
            let mut uav = D3D12_UNORDERED_ACCESS_VIEW_DESC { Format: format, ..Default::default() };
            match image.dim {
                0 => {
                    srv.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE1D;
                    srv.Anonymous.Texture1D = D3D12_TEX1D_SRV { MipLevels: 1, ..Default::default() };
                    uav.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1D;
                }
                4 => {
                    srv.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE1DARRAY;
                    srv.Anonymous.Texture1DArray = D3D12_TEX1D_ARRAY_SRV { MipLevels: 1, ArraySize: layers, ..Default::default() };
                    uav.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1DARRAY;
                    uav.Anonymous.Texture1DArray = D3D12_TEX1D_ARRAY_UAV { ArraySize: layers, ..Default::default() };
                }
                1 => {
                    srv.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
                    srv.Anonymous.Texture2D = D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() };
                    uav.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D;
                }
                3 => {
                    srv.ViewDimension = D3D12_SRV_DIMENSION_TEXTURECUBEARRAY;
                    srv.Anonymous.TextureCubeArray = D3D12_TEXCUBE_ARRAY_SRV { MipLevels: 1, NumCubes: layers / 6, ..Default::default() };
                    uav.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
                    uav.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_UAV { ArraySize: layers, ..Default::default() };
                }
                5 => {
                    srv.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2DARRAY;
                    srv.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_SRV { MipLevels: 1, ArraySize: layers, ..Default::default() };
                    uav.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
                    uav.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_UAV { ArraySize: layers, ..Default::default() };
                }
                _ => {
                    srv.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE3D;
                    srv.Anonymous.Texture3D = D3D12_TEX3D_SRV { MipLevels: 1, ..Default::default() };
                    uav.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D;
                    uav.Anonymous.Texture3D = D3D12_TEX3D_UAV { WSize: layers, ..Default::default() };
                }
            }
            let place = IMAGES + i as u32;
            // SAFETY: views of a live texture made for them, at handles inside the heap.
            unsafe {
                device.CreateShaderResourceView(&texture, Some(&srv), at(place));
                device.CreateUnorderedAccessView(&texture, None, Some(&uav), at(place + UAV_OFFSET));
            }
            each.push(Texture { image: *image, texture, up, back, footprints, row_bytes, total });
        }
        let vram = each
            .iter()
            .map(|t| {
                t.footprints
                    .iter()
                    .map(|f| u64::from(f.Footprint.RowPitch) * u64::from(f.Footprint.Height * f.Footprint.Depth))
                    .sum::<u64>()
            })
            .sum();
        Ok(Textures { each, _charges: [charge(Owner::GpuBuffers, Domain::Vram, vram), charge(Owner::GpuStaging, Domain::Ram, staged)] })
    }

    fn state(image: &Image) -> D3D12_RESOURCE_STATES {
        if image.written {
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS
        } else {
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
        }
    }

    /// Copies the texels in, before the dispatch.
    ///
    /// # Safety
    /// `list` is open, and the textures outlive its execution.
    unsafe fn fill(&self, list: &ID3D12GraphicsCommandList) {
        for Texture { image, texture, up, footprints, .. } in &self.each {
            // SAFETY: bitwise copies of live interface pointers without AddRef, never dropped, used while `self` lives.
            unsafe {
                for (sub, f) in footprints.iter().enumerate() {
                    list.CopyTextureRegion(&subresource(texture, sub as u32), 0, 0, 0, &placed(up, *f), None);
                }
                list.ResourceBarrier(&[d3d::transition(texture, D3D12_RESOURCE_STATE_COPY_DEST, Self::state(image))]);
            }
        }
    }

    /// Copies the texels out, after the dispatch.
    ///
    /// # Safety
    /// As [`Textures::fill`].
    unsafe fn copy(&self, list: &ID3D12GraphicsCommandList) {
        for Texture { image, texture, back, footprints, .. } in &self.each {
            // SAFETY: as in `fill`.
            unsafe {
                list.ResourceBarrier(&[d3d::transition(texture, Self::state(image), D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                for (sub, f) in footprints.iter().enumerate() {
                    list.CopyTextureRegion(&placed(back, *f), 0, 0, 0, &subresource(texture, sub as u32), None);
                }
            }
        }
    }

    /// Writes each image's texels, once the copies have finished, into the ranges of title memory that hold them.
    fn read(&self, memory: &[TitleMemory<'_>], ranges: &mut [Vec<u8>]) -> windows::core::Result<()> {
        for Texture { image, back, footprints, row_bytes, total, .. } in &self.each {
            let bytes = read_back(back, *total as usize)?;
            for (sub, f) in footprints.iter().enumerate() {
                for z in 0..f.Footprint.Depth {
                    for y in 0..f.Footprint.Height {
                        let from = f.Offset as usize + ((z * f.Footprint.Height + y) * f.Footprint.RowPitch) as usize;
                        let a = image.row(y, z + sub as u32);
                        let end = a + *row_bytes as u64;
                        for (m, range) in memory.iter().zip(ranges.iter_mut()) {
                            let (lo, hi) = (a.max(m.address), end.min(m.address + range.len() as u64));
                            if lo < hi {
                                let (to, k, n) = ((lo - m.address) as usize, (lo - a) as usize, (hi - lo) as usize);
                                range[to..to + n].copy_from_slice(&bytes[from + k..from + k + n]);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// An error with what failed in front of its message.
fn context(what: &str) -> impl Fn(windows::core::Error) -> windows::core::Error + '_ {
    move |e| windows::core::Error::new(e.code(), format!("{what}: {}", e.message()))
}

/// `len` bytes of title memory at `address`, 0 where no range holds them.
fn title_bytes(memory: &[TitleMemory<'_>], address: u64, len: usize) -> Vec<u8> {
    (0..len as u64)
        .map(|k| {
            let a = address + k;
            memory.iter().find(|m| a >= m.address && a - m.address < m.bytes.len() as u64).map_or(0, |m| m.bytes[(a - m.address) as usize])
        })
        .collect()
}

/// A copy location: subresource `index` of `texture`.
///
/// # Safety
/// The location holds a bitwise copy of the interface pointer without AddRef; `texture` outlives its use.
unsafe fn subresource(texture: &ID3D12Resource, index: u32) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: per the caller's guarantee.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: index },
    }
}

/// A copy location: `footprint` in `buffer`.
///
/// # Safety
/// As [`subresource`].
unsafe fn placed(buffer: &ID3D12Resource, footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: per the caller's guarantee.
        pResource: unsafe { std::mem::transmute_copy(buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
    }
}

/// A draw of three vertices with the signed vertex shader `vertex` and geometry shader `geometry` if any, over a
/// viewport of `size` pixels into `targets`.
struct Draw<'a> {
    vertex: &'a [u8],
    geometry: Option<&'a [u8]>,
    size: [u32; 2],
    targets: Targets,
}

/// What a dispatch gives back: the dump, each range of title memory after it, the repeats' timestamps, and a draw's
/// targets.
struct Ran {
    dump: Vec<u32>,
    ranges: Vec<Vec<u8>>,
    ticks: Vec<u64>,
    targets: Vec<Vec<u32>>,
}

/// What a draw renders to besides the dump: `colour` targets of four floats, then a depth target (tested `ALWAYS` and
/// written) with `depth`, each cleared to its clear value first.
#[derive(Clone, Copy, Debug, Default)]
pub struct Targets {
    pub colour: u32,
    pub depth: bool,
    pub clear_colour: f32,
    pub clear_depth: f32,
}

/// What [`Warp::draw_with`] gives back: the dump, each range of title memory after the draw, and each target's pixels
/// row by row, as dwords (four a colour pixel, one a depth pixel).
pub struct Drawn {
    pub dump: Vec<u32>,
    pub ranges: Vec<Vec<u8>>,
    pub targets: Vec<Vec<u32>>,
}

const COLOUR_FORMAT: DXGI_FORMAT = DXGI_FORMAT_R32G32B32A32_FLOAT;
const DEPTH_FORMAT: DXGI_FORMAT = DXGI_FORMAT_D32_FLOAT;

/// A draw's render targets, each with the readback buffer it's copied into and that copy's footprint, and the heaps of
/// their views.
struct Rendered {
    targets: Vec<(ID3D12Resource, ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_RESOURCE_STATES)>,
    rtvs: ID3D12DescriptorHeap,
    dsv: ID3D12DescriptorHeap,
    rtv_stride: usize,
    size: [u32; 2],
    t: Targets,
    _charges: [xsemu_telemetry::Charge; 2],
}

impl Rendered {
    fn new(device: &ID3D12Device, size: [u32; 2], t: Targets) -> windows::core::Result<Rendered> {
        let pixels = u64::from(size[0]) * u64::from(size[1]);
        let colour = (0..t.colour).map(|_| (COLOUR_FORMAT, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_STATE_RENDER_TARGET));
        let depth = t.depth.then_some((DEPTH_FORMAT, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, D3D12_RESOURCE_STATE_DEPTH_WRITE));
        let mut targets = Vec::new();
        let mut staged = 0;
        for (format, flags, state) in colour.chain(depth) {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: size[0].into(),
                Height: size[1],
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: flags,
                ..Default::default()
            };
            let clear = D3D12_CLEAR_VALUE {
                Format: format,
                Anonymous: if format == DEPTH_FORMAT {
                    D3D12_CLEAR_VALUE_0 { DepthStencil: D3D12_DEPTH_STENCIL_VALUE { Depth: t.clear_depth, Stencil: 0 } }
                } else {
                    D3D12_CLEAR_VALUE_0 { Color: [t.clear_colour; 4] }
                },
            };
            let mut texture: Option<ID3D12Resource> = None;
            let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            let mut bytes = 0u64;
            // SAFETY: valid descriptions and out pointers.
            unsafe {
                let heap = d3d::heap(D3D12_HEAP_TYPE_DEFAULT);
                device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, Some(&clear), &mut texture)?;
                device.GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut footprint), None, None, Some(&mut bytes));
            }
            let texture = texture.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
            let back = d3d::buffer(device, D3D12_HEAP_TYPE_READBACK, bytes, D3D12_RESOURCE_STATE_COPY_DEST)?;
            staged += bytes;
            targets.push((texture, back, footprint, state));
        }
        let vram = pixels * (16 * u64::from(t.colour) + 4 * u64::from(t.depth));
        let _charges = [charge(Owner::GpuBuffers, Domain::Vram, vram), charge(Owner::GpuStaging, Domain::Ram, staged)];
        let heap = |kind, count| D3D12_DESCRIPTOR_HEAP_DESC { Type: kind, NumDescriptors: count, ..Default::default() };
        // SAFETY: valid descriptions; each view is of a live target of its kind, at a handle inside its heap.
        unsafe {
            let rtvs: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&heap(D3D12_DESCRIPTOR_HEAP_TYPE_RTV, t.colour.max(1)))?;
            let dsv: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&heap(D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 1))?;
            let rtv_stride = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
            let r = Rendered { targets, rtvs, dsv, rtv_stride, size, t, _charges };
            for (k, (texture, ..)) in r.targets.iter().enumerate() {
                match k < t.colour as usize {
                    true => device.CreateRenderTargetView(texture, None, r.rtv(k)),
                    false => device.CreateDepthStencilView(texture, None, r.dsv.GetCPUDescriptorHandleForHeapStart()),
                }
            }
            Ok(r)
        }
    }

    fn rtv(&self, k: usize) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: a live heap.
        let start = unsafe { self.rtvs.GetCPUDescriptorHandleForHeapStart() };
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + k * self.rtv_stride }
    }

    /// Clears the targets and binds them.
    ///
    /// # Safety
    /// `list` is open, and the targets outlive its execution.
    unsafe fn bind(&self, list: &ID3D12GraphicsCommandList) {
        let colour = self.t.colour as usize;
        // SAFETY: the views are in live heaps, per the caller's guarantee about `list`.
        unsafe {
            let dsv = self.dsv.GetCPUDescriptorHandleForHeapStart();
            for k in 0..colour {
                list.ClearRenderTargetView(self.rtv(k), &[self.t.clear_colour; 4], None);
            }
            if self.t.depth {
                list.ClearDepthStencilView(dsv, D3D12_CLEAR_FLAG_DEPTH, self.t.clear_depth, 0, None);
            }
            let first = self.rtv(0);
            let rtvs = (colour > 0).then_some(&first as *const _);
            list.OMSetRenderTargets(self.t.colour, rtvs, true, self.t.depth.then_some(&dsv as *const _));
        }
    }

    /// Copies each target into its readback buffer, after the draw.
    ///
    /// # Safety
    /// As [`Rendered::bind`].
    unsafe fn copy(&self, list: &ID3D12GraphicsCommandList) {
        for (texture, back, footprint, state) in &self.targets {
            // SAFETY: bitwise copies of live interface pointers without AddRef, never dropped, used while `self` lives.
            unsafe {
                list.ResourceBarrier(&[d3d::transition(texture, *state, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                let dst = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(back),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
                };
                let src = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(texture),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
            }
        }
    }

    /// Each target's pixels, row by row, once the copies have finished.
    fn read(&self) -> windows::core::Result<Vec<Vec<u32>>> {
        let [w, h] = self.size.map(|n| n as usize);
        let mut out = Vec::new();
        for (k, (_, back, footprint, _)) in self.targets.iter().enumerate() {
            let per = if k < self.t.colour as usize { 16 } else { 4 };
            let pitch = footprint.Footprint.RowPitch as usize;
            let bytes = read_back(back, pitch * (h - 1) + w * per)?;
            let rows = (0..h).flat_map(|y| bytes[y * pitch..y * pitch + w * per].as_chunks::<4>().0.iter().map(|d| u32::from_le_bytes(*d)));
            out.push(rows.collect());
        }
        Ok(out)
    }
}

/// A root signature over root descriptors alone, serialized at version 1.1 (the heap-indexing flags need it).
fn root_signature(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER1],
    flags: D3D12_ROOT_SIGNATURE_FLAGS,
) -> windows::core::Result<ID3D12RootSignature> {
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                Flags: flags,
                ..Default::default()
            },
        },
    };
    let mut blob: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: a valid description and out pointers.
    let serialized = unsafe { D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut errors)) };
    if let Err(e) = serialized {
        // SAFETY: the error blob holds text.
        let text = errors.map(|b| unsafe {
            String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned()
        });
        return Err(windows::core::Error::new(e.code(), text.unwrap_or_default().trim_end_matches('\0').trim()));
    }
    let blob = blob.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    // SAFETY: the blob holds the serialized signature.
    unsafe { device.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())) }
}

fn srv_desc(format: DXGI_FORMAT, elements: u32, stride: u32, flags: D3D12_BUFFER_SRV_FLAGS) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV { FirstElement: 0, NumElements: elements, StructureByteStride: stride, Flags: flags },
        },
    }
}

/// A zero-filled default-heap buffer that allows unordered access.
fn uav_buffer(device: &ID3D12Device, bytes: u64, state: D3D12_RESOURCE_STATES) -> windows::core::Result<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC { Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, ..d3d::buffer_desc(bytes) };
    let mut r: Option<ID3D12Resource> = None;
    // SAFETY: valid descriptions and out pointer; a committed resource without CREATE_NOT_ZEROED starts zeroed.
    unsafe { device.CreateCommittedResource(&d3d::heap(D3D12_HEAP_TYPE_DEFAULT), D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut r)? };
    r.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))
}

/// An upload buffer of `bytes` holding `data` and zeros after it.
fn upload(device: &ID3D12Device, data: &[u8], bytes: u64) -> windows::core::Result<ID3D12Resource> {
    let buffer = d3d::buffer(device, D3D12_HEAP_TYPE_UPLOAD, bytes, D3D12_RESOURCE_STATE_GENERIC_READ)?;
    // SAFETY: an upload buffer of `bytes`, at least `data`'s length, written whole and unmapped.
    unsafe {
        let mut at: *mut c_void = std::ptr::null_mut();
        buffer.Map(0, None, Some(&mut at))?;
        std::ptr::write_bytes(at.cast::<u8>(), 0, bytes as usize);
        std::ptr::copy_nonoverlapping(data.as_ptr(), at.cast::<u8>(), data.len().min(bytes as usize));
        buffer.Unmap(0, None);
    }
    Ok(buffer)
}

/// The first `bytes` of a readback buffer the GPU has finished writing.
fn read_back(buffer: &ID3D12Resource, bytes: usize) -> windows::core::Result<Vec<u8>> {
    let mut at: *mut c_void = std::ptr::null_mut();
    // SAFETY: a readback buffer of at least `bytes`, mapped for the copy and unmapped after.
    unsafe {
        buffer.Map(0, Some(&D3D12_RANGE { Begin: 0, End: bytes }), Some(&mut at))?;
        let out = std::slice::from_raw_parts(at.cast::<u8>(), bytes).to_vec();
        buffer.Unmap(0, Some(&D3D12_RANGE::default()));
        Ok(out)
    }
}

/// `SFI0`'s bit for shader model 6.7's advanced texture operations (`D3D_SHADER_FEATURE_ADVANCED_TEXTURE_OPS`).
const ADVANCED_TEXTURE_OPS: u64 = 0x2000_0000;

/// The bytes of plain values with no padding (dwords, directory entries).
fn as_bytes<T: Copy>(values: &[T]) -> &[u8] {
    // SAFETY: `T` is plain data without padding, so every byte is initialized.
    unsafe { std::slice::from_raw_parts(values.as_ptr().cast::<u8>(), size_of_val(values)) }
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

/// Probe only: the scratch after the last split run.
pub static PEEK: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static SCRATCH_BYTES_PEEK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
