//! The overlay's D3D12 renderer: one root signature (screen size as root constants, one texture
//! table, one static sampler), one pipeline state, and per-slot upload rings for vertices,
//! indices and texture updates. Everything is drawn in gamma space onto the UNORM back buffer
//! with premultiplied alpha, which is what egui's colours are.

use std::collections::HashMap;
use std::mem::ManuallyDrop;

use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{PCSTR, Result};
use xsemu_gpu::d3d;
use xsemu_gpu::present::{Frame, SLOTS};
use xsemu_telemetry::ranges::{Span, span};
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use crate::Output;

const SHADER: &str = r"
cbuffer Screen : register(b0) { float2 screen; };
struct VsIn { float2 pos : POSITION; float2 uv : TEXCOORD; float4 colour : COLOR; };
struct PsIn { float4 pos : SV_Position; float2 uv : TEXCOORD; float4 colour : COLOR; };
PsIn vs(VsIn i) {
    PsIn o;
    o.pos = float4(2.0 * i.pos.x / screen.x - 1.0, 1.0 - 2.0 * i.pos.y / screen.y, 0.0, 1.0);
    o.uv = i.uv;
    o.colour = i.colour;
    return o;
}
Texture2D tex : register(t0);
SamplerState smp : register(s0);
float4 ps(PsIn i) : SV_Target { return i.colour * tex.Sample(smp, i.uv); }
";

const TEXTURE_SLOTS: u32 = 64;

#[repr(C)]
#[derive(Clone, Copy)]
struct Vertex {
    pos: [f32; 2],
    uv: [f32; 2],
    colour: [u8; 4],
}

struct Texture {
    resource: ID3D12Resource,
    slot: u32,
    width: u32,
    height: u32,
    _charge: Charge,
}

struct Ring {
    buffer: ID3D12Resource,
    mapped: *mut u8,
    capacity: u64,
    used: u64,
    _charge: Charge,
    _span: Span,
}

impl Ring {
    fn new(device: &ID3D12Device, capacity: u64) -> Result<Ring> {
        let buffer = d3d::buffer(device, D3D12_HEAP_TYPE_UPLOAD, capacity, D3D12_RESOURCE_STATE_GENERIC_READ)?;
        let mut mapped = std::ptr::null_mut();
        // SAFETY: an upload buffer may stay mapped for its lifetime.
        unsafe { buffer.Map(0, None, Some(&mut mapped))? };
        Ok(Ring {
            buffer,
            _span: span(mapped as u64, capacity),
            mapped: mapped.cast(),
            capacity,
            used: 0,
            _charge: charge(Owner::Overlay, Domain::Ram, capacity),
        })
    }

    /// Room for `bytes` at `align`, or None when the ring is full this frame.
    fn take(&mut self, bytes: u64, align: u64) -> Option<u64> {
        let start = self.used.div_ceil(align) * align;
        if start + bytes > self.capacity {
            return None;
        }
        self.used = start + bytes;
        Some(start)
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        // SAFETY: `take` returned an offset with room for the data inside the mapped buffer.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.mapped.add(offset as usize), data.len()) };
    }
}

pub struct Renderer {
    device: ID3D12Device,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    heap: ID3D12DescriptorHeap,
    descriptor_size: usize,
    textures: HashMap<egui::TextureId, Texture>,
    free_slots: Vec<u32>,
    rings: Vec<Ring>,
    /// Textures egui freed or replaced, kept with their descriptor slots until the frames that may
    /// still read them are done; only then does the slot go back to `free_slots`.
    retired: Vec<(u64, Texture)>,
    painted: u64,
}

// SAFETY: the renderer is used by one thread at a time (the present thread); the mapped pointers
// are into buffers it owns.
unsafe impl Send for Renderer {}

impl Renderer {
    pub fn new(device: &ID3D12Device) -> Result<Renderer> {
        let _scope = xsemu_telemetry::alloc::owner_scope(Owner::Overlay);
        let vs = xsemu_gpu::shader::compile(SHADER, "vs", "vs_5_0")?;
        let ps = xsemu_gpu::shader::compile(SHADER, "ps", "ps_5_0")?;
        let range = D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 1,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: 0,
        };
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 2 },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_VERTEX,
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
            ComparisonFunc: D3D12_COMPARISON_FUNC_ALWAYS,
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
                Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
            },
        )?;
        let pso = pipeline(device, &root, &vs, &ps)?;
        // SAFETY: plain creation on a valid device.
        let (heap, descriptor_size) = unsafe {
            let heap: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: TEXTURE_SLOTS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            (heap, device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize)
        };
        let rings = (0..SLOTS).map(|_| Ring::new(device, 4 << 20)).collect::<Result<Vec<_>>>()?;
        Ok(Renderer {
            device: device.clone(),
            root,
            pso,
            heap,
            descriptor_size,
            textures: HashMap::new(),
            free_slots: (0..TEXTURE_SLOTS).rev().collect(),
            rings,
            retired: Vec::new(),
            painted: 0,
        })
    }

    /// Applies texture updates and draws the overlay into the frame's render target.
    pub fn paint(&mut self, list: &ID3D12GraphicsCommandList, frame: &Frame, mut out: Output) -> Result<()> {
        let _scope = xsemu_telemetry::alloc::owner_scope(Owner::Overlay);
        self.painted += 1;
        let painted = self.painted;
        let mut freed = Vec::new();
        self.retired.retain(|(at, t)| {
            let keep = painted < at + SLOTS as u64 + 1;
            if !keep {
                freed.push(t.slot);
            }
            keep
        });
        self.free_slots.extend(freed);
        let ring = frame.slot;
        self.rings[ring].used = 0;

        let mut set: Vec<_> = std::mem::take(&mut out.textures.set).into_iter().collect();
        set.sort_by_key(|(id, _)| *id);
        for (id, deltas) in set {
            for delta in deltas {
                self.update_texture(list, ring, id, &delta)?;
            }
        }
        let free = std::mem::take(&mut out.textures.free);

        let ppp = out.pixels_per_point;
        let mut vertices: Vec<Vertex> = Vec::new();
        let mut indices: Vec<u32> = Vec::new();
        let mut draws = Vec::new();
        for p in &out.primitives {
            let egui::epaint::Primitive::Mesh(mesh) = &p.primitive else { continue };
            if mesh.indices.is_empty() {
                continue;
            }
            let clip = p.clip_rect;
            let scissor = windows::Win32::Foundation::RECT {
                left: (clip.min.x * ppp).round().clamp(0.0, frame.width as f32) as i32,
                top: (clip.min.y * ppp).round().clamp(0.0, frame.height as f32) as i32,
                right: (clip.max.x * ppp).round().clamp(0.0, frame.width as f32) as i32,
                bottom: (clip.max.y * ppp).round().clamp(0.0, frame.height as f32) as i32,
            };
            if scissor.right <= scissor.left || scissor.bottom <= scissor.top {
                continue;
            }
            draws.push((mesh.texture_id, scissor, indices.len() as u32, mesh.indices.len() as u32, vertices.len() as i32));
            vertices.extend(mesh.vertices.iter().map(|v| Vertex {
                pos: [v.pos.x, v.pos.y],
                uv: [v.uv.x, v.uv.y],
                colour: v.color.to_array(),
            }));
            indices.extend_from_slice(&mesh.indices);
        }

        if !draws.is_empty() {
            let vb_bytes = std::mem::size_of_val(vertices.as_slice()) as u64;
            let ib_bytes = std::mem::size_of_val(indices.as_slice()) as u64;
            let r = &mut self.rings[ring];
            let (Some(vb), Some(ib)) = (r.take(vb_bytes, 256), r.take(ib_bytes, 256)) else {
                return Ok(());
            };
            // SAFETY: plain-old-data slices viewed as bytes.
            let (vbytes, ibytes) = unsafe {
                (
                    std::slice::from_raw_parts(vertices.as_ptr().cast::<u8>(), vb_bytes as usize),
                    std::slice::from_raw_parts(indices.as_ptr().cast::<u8>(), ib_bytes as usize),
                )
            };
            r.write(vb, vbytes);
            r.write(ib, ibytes);
            // SAFETY: a valid buffer.
            let base = unsafe { r.buffer.GetGPUVirtualAddress() };
            let screen = [frame.width as f32 / ppp, frame.height as f32 / ppp];
            // SAFETY: recording on the frame's open list with objects that outlive its execution.
            unsafe {
                list.SetDescriptorHeaps(&[Some(self.heap.clone())]);
                list.SetGraphicsRootSignature(&self.root);
                list.SetPipelineState(&self.pso);
                list.SetGraphicsRoot32BitConstants(0, 2, screen.as_ptr().cast(), 0);
                list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                list.IASetVertexBuffers(
                    0,
                    Some(&[D3D12_VERTEX_BUFFER_VIEW {
                        BufferLocation: base + vb,
                        SizeInBytes: vb_bytes as u32,
                        StrideInBytes: size_of::<Vertex>() as u32,
                    }]),
                );
                list.IASetIndexBuffer(Some(&D3D12_INDEX_BUFFER_VIEW {
                    BufferLocation: base + ib,
                    SizeInBytes: ib_bytes as u32,
                    Format: DXGI_FORMAT_R32_UINT,
                }));
                list.RSSetViewports(&[D3D12_VIEWPORT {
                    Width: frame.width as f32,
                    Height: frame.height as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]);
                list.OMSetRenderTargets(1, Some(&frame.rtv), false, None);
                for (texture, scissor, first, count, base_vertex) in draws {
                    let Some(t) = self.textures.get(&texture) else { continue };
                    list.RSSetScissorRects(&[scissor]);
                    list.SetGraphicsRootDescriptorTable(1, self.gpu_handle(t.slot));
                    list.DrawIndexedInstanced(count, 1, first, base_vertex, 0);
                }
            }
        }

        for id in free {
            if let Some(t) = self.textures.remove(&id) {
                self.retired.push((painted, t));
            }
        }
        Ok(())
    }

    fn update_texture(
        &mut self,
        list: &ID3D12GraphicsCommandList,
        ring: usize,
        id: egui::TextureId,
        delta: &egui::epaint::ImageDelta,
    ) -> Result<()> {
        let egui::ImageData::Color(image) = &delta.image;
        let (w, h) = (image.resolution()[0] as u32, image.resolution()[1] as u32);
        if w == 0 || h == 0 {
            return Ok(());
        }
        let whole = delta.pos.is_none();
        let fresh = whole && self.textures.get(&id).is_none_or(|t| t.width != w || t.height != h);
        if fresh {
            if let Some(old) = self.textures.remove(&id) {
                self.retired.push((self.painted, old));
            }
            let Some(slot) = self.free_slots.pop() else { return Ok(()) };
            let resource = self.create_texture(w, h, slot)?;
            self.textures.insert(
                id,
                Texture {
                    resource,
                    slot,
                    width: w,
                    height: h,
                    _charge: charge(Owner::Overlay, Domain::Vram, u64::from(w) * u64::from(h) * 4),
                },
            );
        }
        let Some(t) = self.textures.get(&id) else { return Ok(()) };
        let pitch = (w * 4).div_ceil(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT) * D3D12_TEXTURE_DATA_PITCH_ALIGNMENT;
        let r = &mut self.rings[ring];
        let Some(offset) = r.take(u64::from(pitch) * u64::from(h), u64::from(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT)) else {
            return Ok(());
        };
        for (row, pixels) in image.pixels().chunks(w as usize).enumerate() {
            let bytes: Vec<u8> = pixels.iter().flat_map(|c| c.to_array()).collect();
            r.write(offset + row as u64 * u64::from(pitch), &bytes);
        }
        let [x, y] = delta.pos.unwrap_or([0, 0]);
        let src = D3D12_TEXTURE_COPY_LOCATION {
            pResource: borrowed(&r.buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: offset,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        Width: w,
                        Height: h,
                        Depth: 1,
                        RowPitch: pitch,
                    },
                },
            },
        };
        let dst = D3D12_TEXTURE_COPY_LOCATION {
            pResource: borrowed(&t.resource),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        // SAFETY: recording on an open list; both resources outlive the list's execution.
        unsafe {
            if !fresh {
                list.ResourceBarrier(&[d3d::transition(
                    &t.resource,
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )]);
            }
            list.CopyTextureRegion(&dst, x as u32, y as u32, 0, &src, None);
            list.ResourceBarrier(&[d3d::transition(
                &t.resource,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            )]);
        }
        Ok(())
    }

    fn create_texture(&self, w: u32, h: u32, slot: u32) -> Result<ID3D12Resource> {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(w),
            Height: h,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            ..Default::default()
        };
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: valid descriptions and out pointer.
        unsafe {
            self.device.CreateCommittedResource(
                &d3d::heap(D3D12_HEAP_TYPE_DEFAULT),
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut r,
            )?;
        }
        let r = r.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        // SAFETY: a valid texture and a descriptor slot inside the heap.
        unsafe { self.device.CreateShaderResourceView(&r, None, self.cpu_handle(slot)) };
        Ok(r)
    }

    fn cpu_handle(&self, slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: a valid heap.
        let base = unsafe { self.heap.GetCPUDescriptorHandleForHeapStart() };
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: base.ptr + slot as usize * self.descriptor_size }
    }

    fn gpu_handle(&self, slot: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        // SAFETY: a valid shader-visible heap.
        let base = unsafe { self.heap.GetGPUDescriptorHandleForHeapStart() };
        D3D12_GPU_DESCRIPTOR_HANDLE { ptr: base.ptr + u64::from(slot) * self.descriptor_size as u64 }
    }
}

fn borrowed(r: &ID3D12Resource) -> ManuallyDrop<Option<ID3D12Resource>> {
    // SAFETY: a bitwise copy without AddRef, used only while `r` is alive and never dropped.
    unsafe { std::mem::transmute_copy(r) }
}

fn pipeline(device: &ID3D12Device, root: &ID3D12RootSignature, vs: &[u8], ps: &[u8]) -> Result<ID3D12PipelineState> {
    let elements = [
        element(c"POSITION", DXGI_FORMAT_R32G32_FLOAT, 0),
        element(c"TEXCOORD", DXGI_FORMAT_R32G32_FLOAT, 8),
        element(c"COLOR", DXGI_FORMAT_R8G8B8A8_UNORM, 16),
    ];
    let mut blend = D3D12_BLEND_DESC::default();
    blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
        BlendEnable: true.into(),
        LogicOpEnable: false.into(),
        SrcBlend: D3D12_BLEND_ONE,
        DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D12_BLEND_OP_ADD,
        SrcBlendAlpha: D3D12_BLEND_INV_DEST_ALPHA,
        DestBlendAlpha: D3D12_BLEND_ONE,
        BlendOpAlpha: D3D12_BLEND_OP_ADD,
        LogicOp: D3D12_LOGIC_OP_NOOP,
        RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
    };
    let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        // SAFETY: a bitwise copy of the root signature without AddRef, alive for this call.
        pRootSignature: unsafe { std::mem::transmute_copy(root) },
        VS: D3D12_SHADER_BYTECODE { pShaderBytecode: vs.as_ptr().cast(), BytecodeLength: vs.len() },
        PS: D3D12_SHADER_BYTECODE { pShaderBytecode: ps.as_ptr().cast(), BytecodeLength: ps.len() },
        BlendState: blend,
        SampleMask: u32::MAX,
        RasterizerState: D3D12_RASTERIZER_DESC {
            FillMode: D3D12_FILL_MODE_SOLID,
            CullMode: D3D12_CULL_MODE_NONE,
            DepthClipEnable: true.into(),
            ..Default::default()
        },
        DepthStencilState: D3D12_DEPTH_STENCIL_DESC::default(),
        InputLayout: D3D12_INPUT_LAYOUT_DESC { pInputElementDescs: elements.as_ptr(), NumElements: elements.len() as u32 },
        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        NumRenderTargets: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    desc.RTVFormats[0] = xsemu_gpu::present::FORMAT;
    // SAFETY: every pointer in the description is alive for the call.
    unsafe { device.CreateGraphicsPipelineState(&desc) }
}

fn element(name: &'static std::ffi::CStr, format: DXGI_FORMAT, offset: u32) -> D3D12_INPUT_ELEMENT_DESC {
    D3D12_INPUT_ELEMENT_DESC {
        SemanticName: PCSTR(name.as_ptr().cast()),
        SemanticIndex: 0,
        Format: format,
        InputSlot: 0,
        AlignedByteOffset: offset,
        InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
        InstanceDataStepRate: 0,
    }
}
