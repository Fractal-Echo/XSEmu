//! Draws the title's presented planes onto a render target (the swap chain's back buffer), back to
//! front: the first plane opaque, later ones blended over it with premultiplied alpha. Each plane
//! goes to its normalized placement on the target, scaled with linear filtering, from its colour
//! space into the target's sRGB and BT.709, and viewed in the plain form of its format
//! ([`planes`](crate::xs::planes)).
//!
//! The planes are read in the state the title presented them in (the console's `PRESENT`, the
//! host's `COMMON`), which the host promotes to a shader read and decays back after the work.

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::core::Result;
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use crate::d3d;
use crate::xs::ScreenFrame;
use crate::xs::planes::{self, Transfer};

const SHADER: &str = r"
cbuffer Source : register(b0) { float4 uv_rect; };
cbuffer Encoding : register(b1) { uint transfer; uint bt2020; uint studio; uint convert; };
Texture2D tex : register(t0);
SamplerState smp : register(s0);
struct PsIn { float4 pos : SV_Position; float2 uv : TEXCOORD; };
PsIn vs(uint id : SV_VertexID) {
    float2 t = float2((id << 1) & 2, id & 2);
    PsIn o;
    o.pos = float4(t * float2(2, -2) + float2(-1, 1), 0, 1);
    o.uv = lerp(uv_rect.xy, uv_rect.zw, t);
    return o;
}
float3 to_linear(float3 c) { return c <= 0.04045 ? c / 12.92 : pow((c + 0.055) / 1.055, 2.4); }
float3 to_srgb(float3 c) { return c <= 0.0031308 ? c * 12.92 : 1.055 * pow(c, 1.0 / 2.4) - 0.055; }
float3 pq_nits(float3 c) {
    float3 p = pow(max(c, 0), 1.0 / 78.84375);
    return 10000.0 * pow(max(p - 0.8359375, 0) / (18.8515625 - 18.6875 * p), 1.0 / 0.1593017578125);
}
float3 knee(float3 c) { return c <= 0.8 ? c : 0.8 + 0.2 * (1 - exp(-(c - 0.8) / 0.2)); }
float4 ps(PsIn i) : SV_Target {
    float4 s = tex.Sample(smp, i.uv);
    if (convert == 0) return s;
    float3 c = s.a > 0 ? s.rgb / s.a : s.rgb;
    c = studio != 0 ? (c * 255.0 - 16.0) / 219.0 : c;
    c = transfer == 0 ? to_linear(saturate(c)) : transfer == 1 ? c : pq_nits(saturate(c)) / 200.0;
    if (bt2020 != 0) {
        c = mul(float3x3(1.6605, -0.5876, -0.0728, -0.1246, 1.1329, -0.0083, -0.0182, -0.1006, 1.1187), c);
    }
    c = max(c, 0);
    c = to_srgb(saturate(transfer == 0 ? c : knee(c)));
    return float4(s.a > 0 ? c * s.a : c, s.a);
}
";

/// Shader-visible slots for plane views: two planes per frame, frames far fewer in flight.
const SLOTS: u32 = 64;

pub struct Blit {
    device: ID3D12Device,
    root: ID3D12RootSignature,
    opaque: ID3D12PipelineState,
    over: ID3D12PipelineState,
    heap: ID3D12DescriptorHeap,
    stride: usize,
    next: u32,
    _charge: Charge,
}

// SAFETY: D3D12 objects are free-threaded; `Blit` is used by one thread at a time.
unsafe impl Send for Blit {}

impl Blit {
    pub fn new(device: &ID3D12Device, target: DXGI_FORMAT) -> Result<Blit> {
        let vs = crate::shader::compile(SHADER, "vs", "vs_5_0")?;
        let ps = crate::shader::compile(SHADER, "ps", "ps_5_0")?;
        let range = D3D12_DESCRIPTOR_RANGE { RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV, NumDescriptors: 1, ..Default::default() };
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 4 },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_VERTEX,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 1, RegisterSpace: 0, Num32BitValues: 4 },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 1, pDescriptorRanges: &range },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            },
        ];
        let sampler = D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            MaxLOD: f32::MAX,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            ..Default::default()
        };
        let root = d3d::root_signature(
            device,
            &D3D12_ROOT_SIGNATURE_DESC {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: 1,
                pStaticSamplers: &sampler,
                Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
            },
        )?;
        let opaque = pipeline(device, &root, &vs, &ps, target, false)?;
        let over = pipeline(device, &root, &vs, &ps, target, true)?;
        let desc = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: SLOTS,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        };
        // SAFETY: a valid device and description.
        let heap: ID3D12DescriptorHeap = unsafe { device.CreateDescriptorHeap(&desc)? };
        // SAFETY: a plain query.
        let stride = unsafe { device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) } as usize;
        let bytes = u64::from(SLOTS) * stride as u64;
        Ok(Blit {
            device: device.clone(),
            root,
            opaque,
            over,
            heap,
            stride,
            next: 0,
            _charge: charge(Owner::GpuDescriptors, Domain::Vram, bytes),
        })
    }

    /// Records the frame's planes onto `target` (in the render target state, `width` by `height`),
    /// after clearing it to black. The caller's queue waits on the frame first
    /// ([`ScreenFrame::wait_on`]).
    pub fn record(
        &mut self,
        list: &ID3D12GraphicsCommandList,
        frame: &ScreenFrame,
        target: D3D12_CPU_DESCRIPTOR_HANDLE,
        width: u32,
        height: u32,
    ) {
        // SAFETY (whole function): recording on an open list; the planes' resources are held by
        // the frame, which the caller keeps until the GPU is done.
        unsafe {
            list.ClearRenderTargetView(target, &[0.0, 0.0, 0.0, 1.0], None);
            if frame.planes.is_empty() {
                return;
            }
            list.OMSetRenderTargets(1, Some(&target), false, None);
            list.SetDescriptorHeaps(&[Some(self.heap.clone())]);
            list.SetGraphicsRootSignature(&self.root);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 }]);
        }
        for (i, plane) in frame.planes.iter().enumerate() {
            let slot = self.next;
            self.next = (self.next + 1) % SLOTS;
            // SAFETY: a plain query of a live resource.
            let desc = unsafe { plane.resource.GetDesc() };
            let (w, h) = (desc.Width as f32, desc.Height as f32);
            let uv = match plane.source {
                Some(r) => [r.left as f32 / w, r.top as f32 / h, r.right as f32 / w, r.bottom as f32 / h],
                None => [0.0, 0.0, 1.0, 1.0],
            };
            let [l, t, r, b] = plane.dest;
            let viewport = D3D12_VIEWPORT {
                TopLeftX: l * width as f32,
                TopLeftY: t * height as f32,
                Width: (r - l) * width as f32,
                Height: (b - t) * height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            // SAFETY: a slot inside our heap; a live resource; recording on an open list.
            unsafe {
                let cpu =
                    D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.heap.GetCPUDescriptorHandleForHeapStart().ptr + slot as usize * self.stride };
                self.device.CreateShaderResourceView(&plane.resource, Some(&view(&desc)), cpu);
                let gpu = D3D12_GPU_DESCRIPTOR_HANDLE {
                    ptr: self.heap.GetGPUDescriptorHandleForHeapStart().ptr + (slot as usize * self.stride) as u64,
                };
                list.SetPipelineState(if i == 0 { &self.opaque } else { &self.over });
                list.SetGraphicsRoot32BitConstants(0, 4, uv.as_ptr().cast(), 0);
                list.SetGraphicsRoot32BitConstants(1, 4, constants(plane.color_space).as_ptr().cast(), 0);
                list.SetGraphicsRootDescriptorTable(2, gpu);
                list.RSSetViewports(&[viewport]);
                list.DrawInstanced(3, 1, 0, 0);
            }
        }
    }
}

/// A plane's view: its first mip and slice, in the plain form of its format.
fn view(desc: &D3D12_RESOURCE_DESC) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    let mut view = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT(planes::view_format(desc.Format.0 as u32) as i32),
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        ..Default::default()
    };
    if desc.DepthOrArraySize > 1 {
        view.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2DARRAY;
        view.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_SRV { MipLevels: 1, ArraySize: 1, ..Default::default() };
    } else {
        view.Anonymous.Texture2D = D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() };
    }
    view
}

/// The pixel shader's constants for a plane in `color_space`: its transfer function, primaries
/// and range, and whether to convert at all.
fn constants(color_space: u32) -> [u32; 4] {
    match planes::encoding(color_space).filter(|e| !e.is_target()) {
        Some(e) => {
            let transfer = match e.transfer {
                Transfer::Gamma => 0,
                Transfer::Linear => 1,
                Transfer::Pq => 2,
            };
            [transfer, e.bt2020.into(), e.studio.into(), 1]
        }
        None => [0; 4],
    }
}

fn pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    vs: &[u8],
    ps: &[u8],
    target: DXGI_FORMAT,
    blend: bool,
) -> Result<ID3D12PipelineState> {
    let mut blend_state = D3D12_BLEND_DESC::default();
    blend_state.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
        BlendEnable: blend.into(),
        SrcBlend: D3D12_BLEND_ONE,
        DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D12_BLEND_OP_ADD,
        SrcBlendAlpha: D3D12_BLEND_ONE,
        DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
        BlendOpAlpha: D3D12_BLEND_OP_ADD,
        RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
        ..Default::default()
    };
    let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        // SAFETY: a bitwise copy of the root signature without AddRef, alive for this call.
        pRootSignature: unsafe { std::mem::transmute_copy(root) },
        VS: D3D12_SHADER_BYTECODE { pShaderBytecode: vs.as_ptr().cast(), BytecodeLength: vs.len() },
        PS: D3D12_SHADER_BYTECODE { pShaderBytecode: ps.as_ptr().cast(), BytecodeLength: ps.len() },
        BlendState: blend_state,
        SampleMask: u32::MAX,
        RasterizerState: D3D12_RASTERIZER_DESC {
            FillMode: D3D12_FILL_MODE_SOLID,
            CullMode: D3D12_CULL_MODE_NONE,
            DepthClipEnable: true.into(),
            ..Default::default()
        },
        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        NumRenderTargets: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    desc.RTVFormats[0] = target;
    // SAFETY: every pointer in the description is alive for the call.
    unsafe { device.CreateGraphicsPipelineState(&desc) }
}
