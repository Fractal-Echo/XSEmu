//! The GPU side: a full-screen shader with a live loop count, drawn a live number of times with
//! additive blending, and VRAM held in 64 MB buffers charged to `gpu.textures`.

use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::Result;
use xsemu_gpu::d3d;
use xsemu_gpu::present::Frame;
use xsemu_settings::{Key, Store};
use xsemu_telemetry::{Charge, Domain, Owner, charge};

const SHADER: &str = r"
cbuffer Work : register(b0) { uint iterations; uint draw; uint draws; float time; float2 size; };
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}
float4 ps(float4 pos : SV_Position) : SV_Target {
    float2 uv = pos.xy / size;
    float a = 0.0;
    for (uint i = 0; i < iterations; i++) {
        a = sin(a * 1.618 + uv.x * 3.0 + i * 0.01) * cos(a + uv.y * 2.0 + time);
    }
    float3 c = 0.12 + 0.30 * float3(uv.x, uv.y, 0.5 + 0.5 * sin(time * 0.7 + draw)) + 0.06 * a;
    return float4(c / draws, 1.0);
}
";

const BLOCK: u64 = 64 << 20;
const VRAM_STEP_PER_FRAME: usize = 4;

pub struct GpuWork {
    device: ID3D12Device,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    iterations: Key<i64>,
    draws: Key<i64>,
    vram_mb: Key<i64>,
    vram: Vec<(ID3D12Resource, Charge)>,
    started: std::time::Instant,
}

impl GpuWork {
    pub fn new(device: &ID3D12Device, store: &Store) -> Result<GpuWork> {
        let key_error = |_| windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG);
        let vs = xsemu_gpu::shader::compile(SHADER, "vs", "vs_5_0")?;
        let ps = xsemu_gpu::shader::compile(SHADER, "ps", "ps_5_0")?;
        let param = D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 6 },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        };
        let root = d3d::root_signature(device, &D3D12_ROOT_SIGNATURE_DESC { NumParameters: 1, pParameters: &param, ..Default::default() })?;
        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            LogicOpEnable: false.into(),
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_ONE,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_ZERO,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            LogicOp: D3D12_LOGIC_OP_NOOP,
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            // SAFETY: a bitwise copy of the root signature without AddRef, alive for this call.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            VS: D3D12_SHADER_BYTECODE { pShaderBytecode: vs.as_ptr().cast(), BytecodeLength: vs.len() },
            PS: D3D12_SHADER_BYTECODE { pShaderBytecode: ps.as_ptr().cast(), BytecodeLength: ps.len() },
            BlendState: blend,
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        desc.RTVFormats[0] = xsemu_gpu::present::FORMAT;
        // SAFETY: every pointer in the description is alive for the call.
        let pso = unsafe { device.CreateGraphicsPipelineState(&desc)? };
        Ok(GpuWork {
            device: device.clone(),
            root,
            pso,
            iterations: store.key("harness.gpu_iterations").map_err(key_error)?,
            draws: store.key("harness.draws").map_err(key_error)?,
            vram_mb: store.key("harness.vram_mb").map_err(key_error)?,
            vram: Vec::new(),
            started: std::time::Instant::now(),
        })
    }

    pub fn vram_bytes(&self) -> u64 {
        self.vram.len() as u64 * BLOCK
    }

    /// Moves the held VRAM toward its setting, a few blocks a frame.
    pub fn update(&mut self, store: &Store) -> Result<()> {
        let want = (store.get(self.vram_mb).max(0) as u64 * (1 << 20)).div_ceil(BLOCK) as usize;
        for _ in 0..VRAM_STEP_PER_FRAME {
            if self.vram.len() > want {
                self.vram.pop();
            } else if self.vram.len() < want {
                let b = d3d::buffer(&self.device, D3D12_HEAP_TYPE_DEFAULT, BLOCK, D3D12_RESOURCE_STATE_COMMON)?;
                self.vram.push((b, charge(Owner::GpuTextures, Domain::Vram, BLOCK)));
            } else {
                break;
            }
        }
        Ok(())
    }

    pub fn record(&self, list: &ID3D12GraphicsCommandList, frame: &Frame, store: &Store) {
        let draws = store.get(self.draws).clamp(1, 64) as u32;
        let iterations = store.get(self.iterations).max(0) as u32;
        let time = self.started.elapsed().as_secs_f32();
        // SAFETY: recording on the frame's open list with objects that outlive its execution.
        unsafe {
            list.SetGraphicsRootSignature(&self.root);
            list.SetPipelineState(&self.pso);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            for draw in 0..draws {
                let constants = [iterations, draw, draws, time.to_bits(), (frame.width as f32).to_bits(), (frame.height as f32).to_bits()];
                list.SetGraphicsRoot32BitConstants(0, constants.len() as u32, constants.as_ptr().cast(), 0);
                list.DrawInstanced(3, 1, 0, 0);
            }
        }
    }
}
