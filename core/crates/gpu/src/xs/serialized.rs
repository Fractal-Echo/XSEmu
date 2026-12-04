//! The console driver's serialized pipelines, which `Deserialize{Graphics,Compute}PipelineStateX` take: a title's
//! pipelines compiled ahead of time and shipped in its data. They are the driver's finalized programs, not shader
//! containers: GFX10 code bound to its own user-data layout, with the registers and tables it runs with. Read as
//! observed in a shipped title and checked against the same programs' containers, which hold the same tables.
//!
//! ```text
//! compute description  u64 root signature, then (u64 address, u64 bytes) of: the registers, the pipeline's own words,
//!                      the code, its metadata
//! registers (0x1C)     u32, u32, u32 0, u16 x3 thread-group size, u16 flags (bit 4 wave32), COMPUTE_PGM_RSRC1,
//!                      COMPUTE_PGM_RSRC2
//! metadata             u32 0x403, 5 header words, then entries of 8 u32, each led by its tag:
//!   0x41 a descriptor range the program reads: u32 kind (resource type | root type << 8), table offset in dwords,
//!        lower bound, stride, descriptor dwords | user-data dword << 8 | root parameter << 16, -1, 0
//!   0x42 how a range is read (not needed to translate)
//!   0x43 the end, then a hash
//! graphics description u64 root signature, then (u64 address, u64 bytes) of: the registers (the pipeline's
//!                      packet), the pipeline words (its metadata), then code and metadata for each of PS, VS, GS, ES,
//!                      HS, LS and the fetch shader, zero for a stage the pipeline doesn't have
//! registers            0x170 bytes of register values: VGT_SHADER_STAGES_EN at 0x0C, the VS's PGM_RSRC1/2 at 0x38,
//!                      the PS's at 0x4C, then SPI_PS_INPUT_ENA, SPI_PS_IN_CONTROL, at 0x68 DB_SHADER_CONTROL, at 0x70
//!                      SPI_SHADER_COL_FORMAT, at 0x98 PA_CL_VS_OUT_CNTL, PA_CL_CLIP_CNTL, PA_SU_SC_MODE_CNTL, at 0xB8
//!                      DB_DEPTH_CONTROL, DB_STENCIL_CONTROL, DB_STENCILREFMASK and its back face's, at 0xD0
//!                      CB_BLEND0..7_CONTROL; then SPI_PS_INPUT_CNTL_0.. for each pixel input, padded to an even count,
//!                      and three words more
//! pipeline words       the render targets' DXGI formats (a byte each, eight) at 0x10, the sample mask at 0x1C, the
//!                      depth-stencil format (a byte) at 0x24, the render target count (a byte) at 0x25, the primitive
//!                      topology type (a byte) at 0x26, the sample
//!                      count and quality at 0x28, at 0x4C the input layout's element count, then each element unaligned:
//!                      u32 name length, the name, semantic index, format, slot, offset, slot class and step rate; the
//!                      block padded to 4 bytes
//! stage metadata       u32 2, 3 header words, then the compute entries
//! ```
//!
//! The graphics offsets come from one shipped pipeline, each checked against its programs (the VGPRs and user SGPRs
//! they use, the one parameter interpolated, the 16-bit colour export), and from a title's 400 more: the blend, depth
//! and stencil registers hold values their fields read sensibly as (alpha blending, reverse-Z depth tests, stencil
//! masks), with the depth-stencil format set wherever depth or stencil is on; the block's length follows the pixel
//! inputs in every one. The target mask and depth bias aren't located: every colour channel is written, with no bias.
//! The vertex program fetches its own vertices, so the host input layout is empty; each pixel input reads the
//! parameter its SPI_PS_INPUT_CNTL names, in the components the vertex program writes, as two 16-bit values a channel
//! where FP16_INTERP_MODE is set (each half the vertex program packed, interpolated as a half by `v_interp_p1ll_f16` and
//! `v_interp_p2_f16`). With an input layout, the vertex program
//! reads the driver's vertex-buffer table from user SGPRs 0-1 and the base vertex from 2, which no metadata names.
//!
//! The registers and metadata are those of the `FSPX` part a container carries for code another compiler made
//! (`xsemu_shader::container::native::fspx`). Each root parameter arrives in user SGPRs: a table's address in one,
//! root constants in those up to the next parameter's; a static sampler's words are in the code.

use super::graphics::{DepthStencil, Face, Graphics, Rasterizer, TargetBlend};
use xsemu_shader::container::native::{
    ComputeIo, ExportFormat, MeshIo, PsInput, ResourceKind, RootParam, RootType, Usage, UsedResource, VsOutput,
};
use xsemu_shader::container::{HwStage, NativeProgram, StageIo, Wave};
use xsemu_shader::ir::Program;
use xsemu_shader::isa::Fields;

/// A (pointer, size) pair of the description.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Block {
    pub at: u64,
    pub bytes: u64,
}

/// `DeserializeComputePipelineStateX`'s description.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ComputeDesc {
    pub root_signature: u64,
    pub registers: Block,
    pub pipeline: Block,
    pub code: Block,
    pub metadata: Block,
}

const REGISTERS: usize = 0x1C;
/// The registers' flags: the program runs in 32-lane waves.
const WAVE32: u32 = 1 << 4;
const COMPUTE_RECORD: u32 = 0x403;
const COMPUTE_HEADER: usize = 6;
const ENTRY: usize = 8;
const RANGE: u32 = 0x41;
const READ: u32 = 0x42;
const END: u32 = 0x43;

fn dwords(bytes: &[u8]) -> Vec<u32> {
    bytes.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect()
}

/// The compute program a serialized compute pipeline holds.
pub fn compute(registers: &[u8], metadata: &[u8], code: &[u8]) -> Result<NativeProgram, String> {
    if registers.len() != REGISTERS {
        return Err(format!("registers of {:#x} bytes, not {REGISTERS:#x}", registers.len()));
    }
    let r = dwords(registers);
    let (threads, flags, rsrc1, rsrc2) = ([r[3] & 0xFFFF, r[3] >> 16, r[4] & 0xFFFF], r[4] >> 16, r[5], r[6]);
    if threads.contains(&0) {
        return Err(format!("a thread group of {threads:?}"));
    }
    let meta = dwords(metadata);
    match meta.first() {
        Some(&COMPUTE_RECORD) => {}
        other => return Err(format!("metadata of an unknown kind ({other:#x?})")),
    }
    if code.is_empty() || !code.len().is_multiple_of(4) {
        return Err(format!("code of {:#x} bytes", code.len()));
    }
    let used = ranges(meta.get(COMPUTE_HEADER..).unwrap_or_default())?;
    let io = ComputeIo { rsrc2, threads };
    let wave = if flags & WAVE32 != 0 { Wave::W32 } else { Wave::W64 };
    let granule = if wave == Wave::W64 { 4 } else { 8 };
    Ok(NativeProgram {
        stage: HwStage::Cs,
        wave,
        vgprs: (((rsrc1 & 0x3F) + 1) * granule).min(256) as u16,
        // GFX10 gives every wave all of its addressable SGPRs.
        sgprs: 106,
        lds_bytes: io.lds_bytes(),
        layout: layout(&used, io.user_sgprs())?,
        used,
        io: StageIo::Cs(io),
        code: dwords(code),
    })
}

/// The descriptor ranges of a metadata's entries.
fn ranges(entries: &[u32]) -> Result<Vec<UsedResource>, String> {
    let mut used = Vec::new();
    for e in entries.chunks(ENTRY) {
        match e[0] {
            RANGE if e.len() == ENTRY => used.push(range(e)?),
            READ if e.len() == ENTRY => {}
            END => return Ok(used),
            tag => return Err(format!("a metadata entry tagged {tag:#x}")),
        }
    }
    Err("metadata with no end".into())
}

fn range(e: &[u32]) -> Result<UsedResource, String> {
    let kind = match e[1] & 0xFF {
        0 => ResourceKind::Srv,
        1 => ResourceKind::Sampler,
        2 => ResourceKind::Cbv,
        3 => ResourceKind::Uav,
        k => return Err(format!("a range of resource type {k}")),
    };
    let root = match (e[1] >> 8) & 0xFF {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        3 => RootType::Table,
        4 => RootType::StaticSampler,
        5 => RootType::ResourceHeap,
        6 => RootType::SamplerHeap,
        t => return Err(format!("a range under root type {t}")),
    };
    Ok(UsedResource {
        kind,
        root,
        table_offset_dwords: e[2],
        lower_bound: e[3],
        stride: e[4],
        dwords: e[5] as u8,
        user_data: (e[5] >> 8) as u8,
        slot: (e[5] >> 16) as u8,
    })
}

/// The root parameters the ranges arrive in, one per parameter: an address in user SGPRs, or root constants in the
/// user SGPRs up to the next parameter's (or the last user SGPR). A static sampler's words are in the code, so it has
/// none.
fn layout(used: &[UsedResource], user_sgprs: u8) -> Result<Vec<RootParam>, String> {
    let mut layout: Vec<RootParam> = Vec::new();
    for u in used {
        let sgprs = match u.root {
            RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap => 1,
            RootType::Descriptor => 2,
            RootType::StaticSampler => continue,
            RootType::Constants => {
                let next = used.iter().map(|o| o.user_data).filter(|&d| d > u.user_data).min().unwrap_or(user_sgprs);
                u32::from(
                    next.checked_sub(u.user_data)
                        .filter(|&n| n > 0)
                        .ok_or_else(|| format!("root constants at user data {} of {user_sgprs} user SGPRs", u.user_data))?,
                )
            }
            other => return Err(format!("a range under {other:?}")),
        };
        if !layout.iter().any(|p| p.slot == u.slot) {
            layout.push(RootParam {
                root: u.root,
                table_offset_dwords: 0,
                sgprs,
                base_register: u.lower_bound,
                user_data: u.user_data,
                slot: u.slot,
            });
        }
    }
    Ok(layout)
}

/// A stage's (code, metadata) pair in a graphics description.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageBlocks {
    pub code: Block,
    pub metadata: Block,
}

/// `DeserializeGraphicsPipelineStateX`'s description: the root signature, the pipeline's register packet and its
/// metadata (the pipeline words), then each hardware stage's blocks in the order PS, VS, GS, ES, HS, LS and the fetch
/// shader (Microsoft's HlslCompile sample names them).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GraphicsDesc {
    pub root_signature: u64,
    pub registers: Block,
    pub pipeline: Block,
    pub pixel: StageBlocks,
    pub vertex: StageBlocks,
    /// The GS, ES, HS and LS stages and the fetch shader. A GS stage without a vertex program is a mesh program
    /// ([`GraphicsDesc::mesh`]); the rest the Core doesn't build yet: refused by name.
    pub others: [StageBlocks; 5],
}

impl GraphicsDesc {
    /// The mesh program's blocks: the GS stage's, in a pipeline with no vertex program. The console's GPU runs a mesh
    /// shader as an NGG primitive shader in the GS stage.
    pub fn mesh(&self) -> Option<StageBlocks> {
        (self.vertex == StageBlocks::default() && self.others[0] != StageBlocks::default()).then_some(self.others[0])
    }

    /// The first stage the Core doesn't build that the pipeline has, by name.
    pub fn unbuilt(&self) -> Option<&'static str> {
        const NAMES: [&str; 5] = ["a geometry program", "an export program", "a hull program", "a local program", "a fetch program"];
        let skip = usize::from(self.mesh().is_some());
        self.others.iter().zip(NAMES).skip(skip).find(|(s, _)| **s != StageBlocks::default()).map(|(_, name)| name)
    }
}

/// The register block's fixed part; each pixel input's SPI_PS_INPUT_CNTL follows it.
const GRAPHICS_REGISTERS: usize = 0x170;
/// A mesh pipeline's register block (the NGG block) is the PS+VS block with the GS stage's registers, [`NGG_SECTION`]
/// bytes, at [`NGG_AT`]: every register from there on is that much further in.
const NGG_AT: usize = 0x58;
const NGG_SECTION: usize = 0x54;
/// Byte offsets of the GS section's registers in the NGG block.
mod ngg {
    pub const GS_RSRC1: usize = 0x60;
    pub const GS_RSRC2: usize = 0x64;
    /// VGT_GS_ONCHIP_CNTL: ES_VERTS_PER_SUBGRP (bits 0-10), GS_PRIMS_PER_SUBGRP (11-21), GS_INST_PRIMS_IN_SUBGRP
    /// (22-31).
    pub const ONCHIP: usize = 0x70;
    /// GE_MAX_OUTPUT_PER_SUBGROUP: MAX_VERTS_PER_SUBGROUP (bits 0-10).
    pub const MAX_OUTPUT: usize = 0x74;
    /// GE_NGG_SUBGRP_CNTL: PRIM_AMP_FACTOR (bits 0-8), THDS_PER_SUBGRP (10-18).
    pub const SUBGRP_CNTL: usize = 0x78;
    /// VGT_GS_OUT_PRIM_TYPE: 1 line strips, 2 triangle strips.
    pub const OUT_PRIM_TYPE: usize = 0x88;
}
const GRAPHICS_RECORD: u32 = 2;
const GRAPHICS_HEADER: usize = 4;
/// Byte offsets of the registers in a graphics pipeline's register block.
mod at {
    /// VGT_SHADER_STAGES_EN.
    pub const STAGES: usize = 0x0C;
    pub const VS_RSRC1: usize = 0x38;
    pub const VS_RSRC2: usize = 0x3C;
    pub const PS_RSRC1: usize = 0x4C;
    pub const PS_RSRC2: usize = 0x50;
    pub const PS_INPUT_ENA: usize = 0x58;
    pub const PS_IN_CONTROL: usize = 0x5C;
    pub const DB_SHADER_CONTROL: usize = 0x68;
    /// PA_CL_VS_OUT_CNTL.
    pub const VS_OUT_CNTL: usize = 0x98;
    /// SPI_SHADER_COL_FORMAT.
    pub const COL_FORMAT: usize = 0x70;
    /// PA_CL_CLIP_CNTL.
    pub const CLIP_CNTL: usize = 0x9C;
    /// PA_SU_SC_MODE_CNTL.
    pub const SC_MODE_CNTL: usize = 0xA0;
    pub const DEPTH_CONTROL: usize = 0xB8;
    pub const STENCIL_CONTROL: usize = 0xBC;
    /// DB_STENCILREFMASK, then DB_STENCILREFMASK_BF.
    pub const STENCIL_REF_MASK: usize = 0xC0;
    /// CB_BLEND0_CONTROL to CB_BLEND7_CONTROL.
    pub const BLEND: usize = 0xD0;
    /// SPI_PS_INPUT_CNTL_0, the first pixel input's.
    pub const PS_INPUT_CNTL: usize = 0x170;
    /// The pipeline block: the render targets' formats, the sample mask, the depth-stencil format, the render target
    /// count and the primitive topology type (a byte each), the sample count and quality, and the input layout's element
    /// count, its elements following. The dword at 0x0C isn't the target count: in a title's 25,208 pipelines the byte
    /// at 0x25 counts the formats up to the last one set in every one, and 0x0C is 0 exactly where the input layout is
    /// empty.
    pub const TARGET_FORMATS: usize = 0x10;
    pub const SAMPLE_MASK: usize = 0x1C;
    pub const DEPTH_FORMAT: usize = 0x24;
    pub const TARGETS: usize = 0x25;
    pub const TOPOLOGY: usize = 0x26;
    pub const SAMPLES: usize = 0x28;
    pub const ELEMENTS: usize = 0x4C;
}
/// VGT_SHADER_STAGES_EN.VS_W32_EN and SPI_PS_IN_CONTROL.PS_W32_EN.
const VS_W32: u32 = 1 << 23;
const PS_W32: u32 = 1 << 15;
/// CB_BLENDn_CONTROL.SEPARATE_ALPHA_BLEND and ENABLE.
const SEPARATE_ALPHA: u32 = 1 << 29;
const BLEND_ENABLE: u32 = 1 << 30;
/// PA_SU_SC_MODE_CNTL.FACE (clockwise triangles are front faces) and POLY_MODE.
const FACE_CW: u32 = 1 << 2;
const POLY_MODE: u32 = 3 << 3;
/// PA_CL_CLIP_CNTL.ZCLIP_NEAR_DISABLE and ZCLIP_FAR_DISABLE.
const ZCLIP_NEAR_DISABLE: u32 = 1 << 26;
const ZCLIP_FAR_DISABLE: u32 = 1 << 27;
/// DB_DEPTH_CONTROL.BACKFACE_ENABLE: the back face has its own stencil function, operations and masks.
const BACKFACE_ENABLE: u32 = 1 << 7;
/// SPI_PS_INPUT_CNTL_n.OFFSET (a parameter, or a default value from 0x20) and FLAT_SHADE.
const INPUT_OFFSET: u32 = 0x3F;
const INPUT_FLAT: u32 = 1 << 10;
/// SPI_PS_INPUT_CNTL_n.FP16_INTERP_MODE, ATTR0_VALID and ATTR1_VALID: a parameter of two 16-bit values in each channel,
/// interpolated as halves, its low halves read with ATTR0_VALID and its high ones with ATTR1_VALID.
const INPUT_FP16: u32 = 1 << 19;
const INPUT_ATTR0: u32 = 1 << 24;
const INPUT_ATTR1: u32 = 1 << 25;
/// `exp param0`.
const PARAM0: u8 = 32;

/// The program a serialized graphics pipeline makes its primitives with: its (code, metadata).
#[derive(Clone, Copy, Debug)]
pub enum Primitive<'a> {
    /// A vertex program, its registers in the PS+VS block.
    Vertex(&'a [u8], &'a [u8]),
    /// A mesh program, its registers in the NGG block.
    Mesh(&'a [u8], &'a [u8]),
}

/// What a serialized graphics pipeline holds: its two programs, which pixel input row each vertex or mesh parameter
/// feeds, and the pipeline state (whose `vs`, `mesh` and `ps` the caller fills).
#[derive(Debug)]
pub struct GraphicsPipeline {
    /// The vertex program, or the mesh program.
    pub primitive: NativeProgram,
    /// `None` for a pipeline with no pixel program, such as one that only writes depth.
    pub pixel: Option<NativeProgram>,
    pub params: Vec<(u8, u8)>,
    pub state: Graphics,
}

/// The programs and state of a serialized graphics pipeline. `primitive` and `pixel` are each stage's (code,
/// metadata), `pixel` `None` for a pipeline without one.
pub fn graphics(
    registers: &[u8],
    pipeline: &[u8],
    primitive: Primitive<'_>,
    pixel: Option<(&[u8], &[u8])>,
) -> Result<GraphicsPipeline, String> {
    let mesh = matches!(primitive, Primitive::Mesh(..));
    let shift = |at: usize| if mesh && at >= NGG_AT { at + NGG_SECTION } else { at };
    let fixed_bytes = shift(GRAPHICS_REGISTERS);
    let fixed = registers.get(shift(at::PS_IN_CONTROL)..shift(at::PS_IN_CONTROL) + 4).filter(|_| registers.len() >= fixed_bytes);
    let fixed = fixed.ok_or_else(|| format!("registers of {:#x} bytes", registers.len()))?;
    let count = (u32::from_le_bytes(fixed.try_into().expect("4 bytes")) & 0x3F) as usize;
    let expected = fixed_bytes + 4 * count.next_multiple_of(2) + 12;
    if registers.len() != expected {
        return Err(format!("registers of {:#x} bytes, not {expected:#x} for {count} pixel inputs", registers.len()));
    }
    let raw = |at: usize| u32::from_le_bytes(registers[at..at + 4].try_into().expect("in the block"));
    let r = |at: usize| raw(shift(at));
    let wave = |w32: bool| if w32 { Wave::W32 } else { Wave::W64 };
    let (mut vertex, outputs) = match primitive {
        Primitive::Vertex(code, metadata) => vertex_program(code, metadata, wave(r(at::STAGES) & VS_W32 != 0), &r)?,
        Primitive::Mesh(code, metadata) => mesh_program(code, metadata, &raw, r(at::VS_OUT_CNTL))?,
    };
    let (ps_rsrc1, ps_rsrc2, control) = (r(at::PS_RSRC1), r(at::PS_RSRC2), r(at::PS_IN_CONTROL));
    let ps_wave = wave(control & PS_W32 != 0);
    let mut inputs = Vec::new();
    let mut params = Vec::new();
    for n in 0..count as u8 {
        let cntl = r(at::PS_INPUT_CNTL + 4 * usize::from(n));
        let param = (cntl & INPUT_OFFSET) as u8;
        if cntl & !(INPUT_OFFSET | INPUT_FLAT | INPUT_FP16 | INPUT_ATTR0 | INPUT_ATTR1) != 0 || param >= 0x20 {
            return Err(format!("pixel input {n}'s SPI_PS_INPUT_CNTL {cntl:#x}, which the Core doesn't read yet"));
        }
        let &(_, mask) = outputs.iter().find(|&&(p, _)| p == param).ok_or_else(|| {
            format!("the pixel program reads parameter {param}, which the {} program doesn't export", if mesh { "mesh" } else { "vertex" })
        })?;
        if params.iter().any(|&(p, _)| p == param) {
            return Err(format!("two pixel inputs read parameter {param}"));
        }
        inputs.push(PsInput {
            usage: Usage::Generic,
            row: n,
            mask,
            attr: n,
            flat: cntl & INPUT_FLAT != 0,
            linear: false,
            fp16: cntl & INPUT_FP16 != 0,
            pack2: cntl & INPUT_FP16 != 0 && cntl & INPUT_ATTR1 != 0,
            row2: n,
        });
        params.push((param, n));
    }
    let pixel = pixel.map(|pixel| pixel_program(pixel, ps_wave, ps_rsrc1, ps_rsrc2, inputs, &r)).transpose()?;
    let (mut state, elements) = pipeline_state(pipeline)?;
    fixed_function(&r, &mut state)?;
    match (elements > 0, mesh) {
        (true, true) => return Err(format!("a mesh pipeline with an input layout of {elements} elements")),
        (true, false) => vertex.layout = driver_sgprs(&vertex.layout, r(at::VS_RSRC2))?,
        (false, _) => {}
    }
    Ok(GraphicsPipeline { primitive: vertex, pixel, params, state })
}

/// The vertex program of a PS+VS block, from its (code, metadata), its wave and the registers `r` gives, and the
/// parameters it exports with their components.
fn vertex_program(code: &[u8], metadata: &[u8], wave: Wave, r: &impl Fn(usize) -> u32) -> Result<(NativeProgram, Vec<(u8, u8)>), String> {
    let code = stage_code(code)?;
    let (rsrc1, rsrc2) = (r(at::VS_RSRC1), r(at::VS_RSRC2));
    let outputs = exported_params(&code, HwStage::Vs, wave)?;
    let (used, layout) = stage_tables(metadata, rsrc2)?;
    let program = NativeProgram {
        stage: HwStage::Vs,
        wave,
        vgprs: vgprs(rsrc1, wave),
        sgprs: 106,
        lds_bytes: 0,
        layout,
        used,
        io: StageIo::Vs {
            inputs: Vec::new(),
            outputs: outputs.iter().map(|&(param, _)| vs_output(param)).collect(),
            clip_cntl: Some(r(at::VS_OUT_CNTL)),
        },
        code,
    };
    Ok((program, outputs))
}

/// The mesh program of an NGG block, and the parameters it exports with their components, from its (code, metadata), the GS section's registers `raw` gives (by their offsets in
/// the block) and PA_CL_VS_OUT_CNTL. The subgroup's lanes are the most of its vertices and primitives
/// (VGT_GS_ONCHIP_CNTL), its declared most vertices are MAX_VERTS_PER_SUBGROUP, its most primitives PRIM_AMP_FACTOR,
/// its topology VGT_GS_OUT_PRIM_TYPE's, and its LDS SPI_SHADER_PGM_RSRC2_GS's LDS_SIZE (512-byte granules). It runs
/// in 64-lane waves: every captured mesh program counts its lanes by 64, and the register that would name 32-lane
/// waves isn't located. Refused by name: instanced primitives (GS_INST_PRIMS_IN_SUBGRP past GS_PRIMS_PER_SUBGRP),
/// GE_NGG_SUBGRP_CNTL with other than PRIM_AMP_FACTOR, and a topology other than line or triangle strips.
fn mesh_program(
    code: &[u8],
    metadata: &[u8],
    raw: &impl Fn(usize) -> u32,
    clip_cntl: u32,
) -> Result<(NativeProgram, Vec<(u8, u8)>), String> {
    let wave = Wave::W64;
    let code = stage_code(code)?;
    let (rsrc1, rsrc2) = (raw(ngg::GS_RSRC1), raw(ngg::GS_RSRC2));
    let onchip = raw(ngg::ONCHIP);
    let (verts, prims, instanced) = (onchip & 0x7FF, (onchip >> 11) & 0x7FF, onchip >> 22);
    if instanced != prims {
        return Err(format!("VGT_GS_ONCHIP_CNTL {onchip:#x}: {instanced} instanced primitives of {prims}"));
    }
    let subgroup = raw(ngg::SUBGRP_CNTL);
    if subgroup & !0x1FF != 0 {
        return Err(format!("GE_NGG_SUBGRP_CNTL {subgroup:#x}, which the Core doesn't read yet"));
    }
    let topology = match raw(ngg::OUT_PRIM_TYPE) {
        1 => 1,
        2 => 2,
        t => return Err(format!("a mesh program of VGT_GS_OUT_PRIM_TYPE {t}")),
    };
    let outputs = exported_params(&code, HwStage::Ms, wave)?;
    let (used, layout) = stage_tables(metadata, rsrc2)?;
    let program = NativeProgram {
        stage: HwStage::Ms,
        wave,
        vgprs: vgprs(rsrc1, wave),
        sgprs: 106,
        lds_bytes: ((rsrc2 >> 19) & 0xFF) * 512,
        layout,
        used,
        io: StageIo::Ms(MeshIo {
            outputs: outputs.iter().map(|&(param, _)| vs_output(param)).collect(),
            clip_cntl,
            threads: verts.max(prims),
            max_vertices: raw(ngg::MAX_OUTPUT) & 0x7FF,
            max_primitives: subgroup & 0x1FF,
            topology,
        }),
        code,
    };
    Ok((program, outputs))
}

/// The pixel program of a serialized pipeline: its (code, metadata) and the registers `r` gives.
fn pixel_program(
    pixel: (&[u8], &[u8]),
    wave: Wave,
    rsrc1: u32,
    rsrc2: u32,
    inputs: Vec<PsInput>,
    r: &impl Fn(usize) -> u32,
) -> Result<NativeProgram, String> {
    let (ps_used, ps_layout) = stage_tables(pixel.1, rsrc2)?;
    Ok(NativeProgram {
        stage: HwStage::Ps,
        wave,
        vgprs: vgprs(rsrc1, wave),
        sgprs: 106,
        lds_bytes: 0,
        layout: ps_layout,
        used: ps_used,
        io: StageIo::Ps {
            inputs,
            input_addr: r(at::PS_INPUT_ENA),
            db_shader_control: r(at::DB_SHADER_CONTROL),
            patches: Vec::new(),
            exports: export_formats(r(at::COL_FORMAT))?,
        },
        code: stage_code(pixel.0)?,
    })
}

/// The pipeline's blending (of the targets it has; the rest off), rasterizer and depth-stencil state from its
/// registers: CB_BLENDn_CONTROL,
/// PA_SU_SC_MODE_CNTL, PA_CL_CLIP_CNTL, DB_DEPTH_CONTROL, DB_STENCIL_CONTROL and DB_STENCILREFMASK(_BF). A value the
/// host can't express is refused by name.
fn fixed_function(r: &impl Fn(usize) -> u32, g: &mut Graphics) -> Result<(), String> {
    let bound = g.targets.max(1) as usize;
    for (k, target) in g.blend.targets.iter_mut().enumerate() {
        let control = if k < bound { r(at::BLEND + 4 * k) } else { 0 };
        *target = target_blend(control).map_err(|why| format!("CB_BLEND{k}_CONTROL = {control:#x}: {why}"))?;
    }
    g.blend.independent = u32::from(g.blend.targets[..bound].iter().any(|t| *t != g.blend.targets[0]));
    let mode = r(at::SC_MODE_CNTL);
    let cull = match mode & 3 {
        0 => 1,
        1 => 2,
        2 => 3,
        _ => return Err(format!("both faces culled (PA_SU_SC_MODE_CNTL = {mode:#x})")),
    };
    if mode & POLY_MODE != 0 {
        return Err(format!("a polygon mode (PA_SU_SC_MODE_CNTL = {mode:#x})"));
    }
    let clip = r(at::CLIP_CNTL);
    let near = clip & ZCLIP_NEAR_DISABLE != 0;
    if near != (clip & ZCLIP_FAR_DISABLE != 0) {
        return Err(format!("depth clipping at one plane only (PA_CL_CLIP_CNTL = {clip:#x})"));
    }
    g.rasterizer =
        Rasterizer { fill: 3, cull, front_ccw: u32::from(mode & FACE_CW == 0), depth_clip: u32::from(!near), ..Rasterizer::default() };
    let depth = r(at::DEPTH_CONTROL);
    let func = |shift: u32| ((depth >> shift) & 7) + 1;
    let unused = Face { fail: 1, depth_fail: 1, pass: 1, func: 8, read_mask: 0xFF, write_mask: 0xFF, ..Face::default() };
    let (mut front, mut back) = (unused, unused);
    if depth & 1 != 0 {
        let ops = r(at::STENCIL_CONTROL);
        let face = |ops: u32, func: u32, masks: u32| -> Result<Face, String> {
            let op =
                |shift: u32| stencil_op((ops >> shift) & 0xF).ok_or_else(|| format!("DB_STENCIL_CONTROL = {:#x}", r(at::STENCIL_CONTROL)));
            let steps = [0, 4, 8].iter().any(|&shift| matches!((ops >> shift) & 0xF, 5 | 6 | 8 | 9));
            if steps && masks >> 24 != 1 {
                return Err(format!("stencil operations stepping by {} (DB_STENCILREFMASK = {masks:#x})", masks >> 24));
            }
            Ok(Face {
                fail: op(0)?,
                pass: op(4)?,
                depth_fail: op(8)?,
                func,
                read_mask: (masks >> 8) as u8,
                write_mask: (masks >> 16) as u8,
                ..Face::default()
            })
        };
        front = face(ops, func(8), r(at::STENCIL_REF_MASK))?;
        back = if depth & BACKFACE_ENABLE != 0 { face(ops >> 12, func(20), r(at::STENCIL_REF_MASK + 4))? } else { front };
    }
    g.depth_stencil = DepthStencil {
        depth_enable: (depth >> 1) & 1,
        depth_write_mask: (depth >> 2) & 1,
        depth_func: func(4),
        stencil_enable: depth & 1,
        front,
        back,
        depth_bounds: (depth >> 3) & 1,
    };
    Ok(())
}

/// A colour target's `D3D12_RENDER_TARGET_BLEND_DESC` from its CB_BLENDn_CONTROL: the colour's source factor, function
/// and destination factor in bits 0-12, the alpha's in 16-28 when SEPARATE_ALPHA_BLEND is set (else the colour's).
fn target_blend(control: u32) -> Result<TargetBlend, String> {
    let off = TargetBlend {
        src: 2,
        dst: 1,
        op: 1,
        src_alpha: 2,
        dst_alpha: 1,
        op_alpha: 1,
        logic_op: 4,
        write_mask: 0xF,
        ..TargetBlend::default()
    };
    if control & BLEND_ENABLE == 0 {
        return Ok(off);
    }
    let alpha = if control & SEPARATE_ALPHA != 0 { control >> 16 } else { control };
    let side = |fields: u32, for_alpha: bool| -> Result<(u32, u32, u32), String> {
        let (src, function, dst) = (fields & 0x1F, (fields >> 5) & 7, (fields >> 8) & 0x1F);
        let factor = |f| blend_factor(f, for_alpha).ok_or_else(|| format!("the blend factor {f}"));
        let op = blend_op(function).ok_or_else(|| format!("the blend function {function}"))?;
        if matches!(op, 4 | 5) && (src, dst) != (1, 1) {
            return Err(format!("a minimum or maximum of factors {src} and {dst}"));
        }
        Ok((factor(src)?, op, factor(dst)?))
    };
    let (src, op, dst) = side(control, false)?;
    let (src_alpha, op_alpha, dst_alpha) = side(alpha, true)?;
    Ok(TargetBlend { enable: 1, src, dst, op, src_alpha, dst_alpha, op_alpha, ..off })
}

/// `D3D12_BLEND` for one of the GPU's blend factors (ZERO, ONE, SRC_COLOR, ... ONE_MINUS_CONSTANT_ALPHA), its alpha
/// form for the alpha side; `None` for one the host has no form of.
fn blend_factor(f: u32, alpha: bool) -> Option<u32> {
    Some(match (f, alpha) {
        (2, true) => 5,
        (3, true) => 6,
        (8, true) => 7,
        (9, true) => 8,
        (15, true) => 18,
        (16, true) => 19,
        (19, true) => 14,
        (20, true) => 15,
        (0..=10 | 13..=18, _) => f + 1,
        _ => return None,
    })
}

/// `D3D12_BLEND_OP` for the GPU's combine functions: DST_PLUS_SRC, SRC_MINUS_DST, MIN, MAX, DST_MINUS_SRC.
fn blend_op(function: u32) -> Option<u32> {
    [1, 2, 4, 5, 3].get(function as usize).copied()
}

/// `D3D12_STENCIL_OP` for the GPU's stencil operations: KEEP, ZERO, REPLACE_TEST, ADD_CLAMP, SUB_CLAMP, INVERT,
/// ADD_WRAP and SUB_WRAP have one; ONES, REPLACE_OP and the logic operations don't.
fn stencil_op(op: u32) -> Option<u32> {
    Some(match op {
        0 => 1,
        1 => 2,
        3 => 3,
        5..=9 => op - 1,
        _ => return None,
    })
}

/// Each colour target's export format, a nibble of SPI_SHADER_COL_FORMAT each, target 0 lowest.
fn export_formats(col_format: u32) -> Result<[ExportFormat; 8], String> {
    use ExportFormat::*;
    let mut out = [Zero; 8];
    for (k, f) in out.iter_mut().enumerate() {
        *f = match (col_format >> (4 * k)) & 0xF {
            0 => Zero,
            1 => R32,
            2 => Gr32,
            3 => Ar32,
            4 => Fp16,
            5 => Unorm16,
            6 => Snorm16,
            7 => Uint16,
            8 => Sint16,
            9 => Abgr32,
            n => return Err(format!("render target {k}'s export format {n} (SPI_SHADER_COL_FORMAT = {col_format:#x})")),
        };
    }
    Ok(out)
}

/// The vertex program's layout with the driver's own user SGPRs ahead of it: the vertex-buffer table in user SGPRs 0
/// and 1 and the base vertex in 2, where the driver puts them for a pipeline with an input layout. A root parameter
/// in those SGPRs, or fewer than 3 user SGPRs, contradicts that and is refused.
fn driver_sgprs(layout: &[RootParam], rsrc2: u32) -> Result<Vec<RootParam>, String> {
    const DRIVER: u8 = 3;
    let user_sgprs = ((rsrc2 >> 1) & 0x1F) as u8;
    if user_sgprs < DRIVER {
        return Err(format!("a vertex program with an input layout and {user_sgprs} user SGPRs"));
    }
    if let Some(p) = layout.iter().find(|p| p.user_data < DRIVER) {
        return Err(format!("a vertex program with an input layout whose root parameter {} is at user data {}", p.slot, p.user_data));
    }
    let driver = |root, user_data, sgprs| RootParam { root, table_offset_dwords: 0, sgprs, base_register: 0, user_data, slot: 0 };
    let mut out = vec![driver(RootType::VertexBuffers, 0, 2), driver(RootType::BaseVertex, 2, 1)];
    out.extend_from_slice(layout);
    Ok(out)
}

fn vs_output(param: u8) -> VsOutput {
    VsOutput { usage: Usage::Generic, row: param, param, per_primitive: false, fp16: false, pack2: false }
}

fn vgprs(rsrc1: u32, wave: Wave) -> u16 {
    let granule = if wave == Wave::W64 { 4 } else { 8 };
    (((rsrc1 & 0x3F) + 1) * granule).min(256) as u16
}

fn stage_code(code: &[u8]) -> Result<Vec<u32>, String> {
    if code.is_empty() || !code.len().is_multiple_of(4) {
        return Err(format!("code of {:#x} bytes", code.len()));
    }
    Ok(dwords(code))
}

/// A graphics stage's descriptor ranges and the root parameters they arrive in.
fn stage_tables(metadata: &[u8], rsrc2: u32) -> Result<(Vec<UsedResource>, Vec<RootParam>), String> {
    let meta = dwords(metadata);
    match meta.first() {
        Some(&GRAPHICS_RECORD) => {}
        other => return Err(format!("stage metadata of an unknown kind ({other:#x?})")),
    }
    let used = ranges(meta.get(GRAPHICS_HEADER..).unwrap_or_default())?;
    let layout = layout(&used, ((rsrc2 >> 1) & 0x1F) as u8)?;
    Ok((used, layout))
}

/// The parameters a vertex or mesh program exports (`exp param<n>`), each with the components it writes, from the
/// instructions its control flow reaches.
fn exported_params(code: &[u32], stage: HwStage, wave: Wave) -> Result<Vec<(u8, u8)>, String> {
    let program = Program::build(code, stage, wave)
        .map_err(|e| format!("the {} program: {e:?}", if stage == HwStage::Ms { "mesh" } else { "vertex" }))?;
    let mut params: Vec<(u8, u8)> = Vec::new();
    for inst in program.blocks.iter().flat_map(|b| &b.insts) {
        if let Fields::Exp(e) = &inst.fields
            && e.target >= PARAM0
        {
            let param = e.target - PARAM0;
            match params.iter_mut().find(|(p, _)| *p == param) {
                Some((_, mask)) => *mask |= e.enable,
                None => params.push((param, e.enable)),
            }
        }
    }
    params.sort_unstable();
    Ok(params)
}

/// The pipeline block's state, after checking its input layout fills it, but for the padding to 4 bytes.
fn pipeline_state(block: &[u8]) -> Result<(Graphics, u32), String> {
    let w = |at: usize| block.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")));
    let short = || format!("a pipeline block of {:#x} bytes", block.len());
    let mut end = at::ELEMENTS + 4;
    let elements = w(at::ELEMENTS).ok_or_else(short)?;
    for _ in 0..elements {
        end += 4 + w(end).ok_or_else(short)? as usize + 24;
    }
    if end.next_multiple_of(4) != block.len() {
        return Err(format!("a pipeline block of {:#x} bytes whose input layout ends at {end:#x}", block.len()));
    }
    let targets = u32::from(block[at::TARGETS]);
    if targets > 8 {
        return Err(format!("{targets} render targets"));
    }
    let mut g = Graphics {
        sample_mask: w(at::SAMPLE_MASK).ok_or_else(short)?,
        topology: u32::from(block[at::TOPOLOGY]),
        targets,
        samples: [w(at::SAMPLES).ok_or_else(short)?, w(at::SAMPLES + 4).ok_or_else(short)?],
        ..Graphics::default()
    };
    for (k, f) in g.target_formats.iter_mut().enumerate().take(targets as usize) {
        *f = u32::from(block[at::TARGET_FORMATS + k]);
    }
    g.depth_format = u32::from(block[at::DEPTH_FORMAT]);
    Ok((g, elements))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// A record shaped as a shipped title's: a static sampler, an SRV table and a UAV table, one read entry, the end.
    fn metadata() -> Vec<u8> {
        bytes(&[
            0x403,
            0x144,
            0x80,
            0,
            0,
            0x5_0440, //
            RANGE,
            0x401,
            0,
            3,
            0,
            0x000B_0004,
            u32::MAX,
            0, //
            RANGE,
            0x300,
            0,
            0x10A,
            4,
            0x408,
            u32::MAX,
            0, //
            RANGE,
            0x303,
            8,
            0x17,
            4,
            0x408,
            u32::MAX,
            0, //
            READ,
            0,
            0x7_0001,
            0x10A,
            1,
            0,
            u32::MAX,
            0, //
            END,
            1,
            2,
            3,
            4,
            0,
            0,
            0,
        ])
    }

    #[test]
    fn a_serialized_compute_pipeline_gives_its_program() {
        let registers = bytes(&[0x4005_CF00, 0x6C09_0102, 0, 8 | 8 << 16, 1, 0x402C_0343, 0x1_0D8A]);
        let code = bytes(&[0xBF81_0000]);
        let p = compute(&registers, &metadata(), &code).unwrap();
        assert_eq!((p.stage, p.wave, p.vgprs, p.lds_bytes), (HwStage::Cs, Wave::W64, 16, 1024));
        assert_eq!(p.io, StageIo::Cs(ComputeIo { rsrc2: 0x1_0D8A, threads: [8, 8, 1] }));
        assert_eq!(p.code, vec![0xBF81_0000]);
        let sampler = UsedResource {
            kind: ResourceKind::Sampler,
            root: RootType::StaticSampler,
            table_offset_dwords: 0,
            lower_bound: 3,
            stride: 0,
            dwords: 4,
            user_data: 0,
            slot: 11,
        };
        let srv = UsedResource {
            kind: ResourceKind::Srv,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0x10A,
            stride: 4,
            dwords: 8,
            user_data: 4,
            slot: 0,
        };
        let uav = UsedResource { kind: ResourceKind::Uav, table_offset_dwords: 8, lower_bound: 0x17, ..srv };
        assert_eq!(p.used, vec![sampler, srv, uav]);
        let table = RootParam { root: RootType::Table, table_offset_dwords: 0, sgprs: 1, base_register: 0x10A, user_data: 4, slot: 0 };
        assert_eq!(p.layout, vec![table], "one parameter for both ranges of the table, none for the static sampler");
    }

    #[test]
    fn root_constants_take_the_user_sgprs_up_to_the_next_parameter() {
        let registers = bytes(&[0, 0, 0, 8 | 8 << 16, 1, 0x402C_0341, 0x98C]);
        let metadata = bytes(&[
            0x403,
            0x84,
            0x50,
            0,
            0,
            0x2_0440, //
            RANGE,
            0x303,
            0,
            0x37,
            4,
            0x408,
            u32::MAX,
            0, //
            RANGE,
            0x002,
            0,
            0x1F6,
            0,
            0x1_0504,
            u32::MAX,
            0, //
            END,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ]);
        let p = compute(&registers, &metadata, &bytes(&[0xBF81_0000])).unwrap();
        let constants =
            RootParam { root: RootType::Constants, table_offset_dwords: 0, sgprs: 1, base_register: 0x1F6, user_data: 5, slot: 1 };
        assert_eq!(p.layout[1], constants, "user data 5 of 6 user SGPRs");
        let wave32 = bytes(&[0, 0, 0, 8 | 8 << 16, 1 | 1 << 20, 0x402C_0341, 0x98C]);
        let p = compute(&wave32, &metadata, &bytes(&[0xBF81_0000])).unwrap();
        assert_eq!((p.wave, p.vgprs, p.io), (Wave::W32, 16, StageIo::Cs(ComputeIo { rsrc2: 0x98C, threads: [8, 8, 1] })));
    }

    #[test]
    fn records_the_core_cant_read_are_refused_with_their_reason() {
        let registers = bytes(&[0, 0, 0, 8 | 8 << 16, 1, 0x402C_0343, 0x98A]);
        let code = bytes(&[0xBF81_0000]);
        assert!(compute(&registers[..8], &metadata(), &code).unwrap_err().contains("registers"));
        let mut other = metadata();
        other[0] = 2;
        assert!(compute(&registers, &other, &code).unwrap_err().contains("unknown kind"));
        let mut tag = metadata();
        tag[6 * 4] = 0x44;
        assert!(compute(&registers, &tag, &code).unwrap_err().contains("0x44"));
        let unended = &metadata()[..metadata().len() - 32];
        assert!(compute(&registers, unended, &code).unwrap_err().contains("no end"));
        assert!(compute(&registers, &metadata(), &code[..2]).unwrap_err().contains("code"));
    }

    fn put(block: &mut [u8], at: usize, word: u32) {
        block[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }

    /// A blit's registers: 9 user SGPRs a stage, one interpolated parameter, blending off.
    pub(crate) fn graphics_registers() -> Vec<u8> {
        let mut r = vec![0u8; 0x184];
        for (at, word) in [
            (at::VS_RSRC1, 0x002C_0041),
            (at::VS_RSRC2, 0x12),
            (at::PS_RSRC1, 0x002C_0042),
            (at::PS_RSRC2, 0x12),
            (at::PS_INPUT_ENA, 2),
            (at::PS_IN_CONTROL, 1),
            (at::DB_SHADER_CONTROL, 0x10),
            (at::COL_FORMAT, 4),
            (at::VS_OUT_CNTL, 0x0140_0101),
        ] {
            put(&mut r, at, word);
        }
        for k in 0..8 {
            put(&mut r, at::BLEND + 4 * k, 0x8000_0000);
        }
        r
    }

    /// The pipeline words of one R8G8B8A8_UNORM target and a one-element input layout, with topology type `topology`,
    /// padded to 4 bytes.
    pub(crate) fn pipeline_words(topology: u8) -> Vec<u8> {
        let mut b = vec![0u8; at::ELEMENTS + 4];
        b[at::TARGET_FORMATS] = 0x1C;
        b[at::TARGETS] = 1;
        put(&mut b, at::SAMPLE_MASK, u32::MAX);
        b[at::TOPOLOGY] = topology;
        put(&mut b, at::SAMPLES, 1);
        put(&mut b, at::ELEMENTS, 1);
        b.extend_from_slice(&9u32.to_le_bytes());
        b.extend_from_slice(b"POSITION\0");
        b.extend_from_slice(&bytes(&[0, 6, 0, 0, 0, 0]));
        b.resize(b.len().next_multiple_of(4), 0);
        b
    }

    /// `exp pos0 v[0:3] done`, `exp param0 v[4:5]` (x and y), `s_endpgm`.
    pub(crate) const VS_CODE: [u32; 5] = [0xF800_08CF, 0x0302_0100, 0xF800_0203, 0x0000_0504, 0xBF81_0000];
    /// `exp mrt0 v[0:3] done vm`, `s_endpgm`.
    pub(crate) const PS_CODE: [u32; 3] = [0xF800_180F, 0x0302_0100, 0xBF81_0000];
    pub(crate) const STAGE_METADATA: [u32; 12] = [GRAPHICS_RECORD, 0x24, 0, 0, END, 0, 0, 0, 0, 0, 0, 0];

    #[test]
    fn a_serialized_graphics_pipeline_gives_its_programs_their_link_and_its_state() {
        let (vs, ps, meta) = (bytes(&VS_CODE), bytes(&PS_CODE), bytes(&STAGE_METADATA));
        let g = graphics(&graphics_registers(), &pipeline_words(0x13), Primitive::Vertex(&vs, &meta), Some((&ps, &meta))).unwrap();
        assert_eq!((g.primitive.stage, g.primitive.wave, g.primitive.vgprs), (HwStage::Vs, Wave::W64, 8));
        let pixel = g.pixel.as_ref().unwrap();
        assert_eq!((pixel.stage, pixel.wave, pixel.vgprs), (HwStage::Ps, Wave::W64, 12));
        assert_eq!(g.primitive.io, StageIo::Vs { inputs: Vec::new(), outputs: vec![vs_output(0)], clip_cntl: Some(0x0140_0101) });
        let roots: Vec<_> = g.primitive.layout.iter().map(|p| (p.root, p.user_data, p.sgprs)).collect();
        assert_eq!(roots, vec![(RootType::VertexBuffers, 0, 2), (RootType::BaseVertex, 2, 1)], "the input layout's fetch");
        let StageIo::Ps { inputs, input_addr, db_shader_control, patches, exports } = &pixel.io else { panic!("{:?}", pixel.io) };
        assert_eq!(exports[..2], [ExportFormat::Fp16, ExportFormat::Zero], "target 0's from SPI_SHADER_COL_FORMAT");
        assert_eq!((inputs.len(), inputs[0].row, inputs[0].attr, inputs[0].mask), (1, 0, 0, 0x3), "the components param0 writes");
        assert_eq!((*input_addr, *db_shader_control, patches.len()), (2, 0x10, 0));
        assert_eq!(g.params, vec![(0, 0)]);
        let s = &g.state;
        assert_eq!((s.topology, s.targets, s.target_formats[0], s.sample_mask, s.samples), (0x13, 1, 0x1C, u32::MAX, [1, 0]));
        assert_eq!(
            (s.blend.targets[0].enable, s.blend.targets[7].write_mask, s.rasterizer.cull, s.depth_stencil.depth_enable),
            (0, 0xF, 1, 0)
        );
    }

    /// [`graphics_registers`] as an NGG block: the GS section in at 0x58, a 128-lane subgroup of at most 128 vertices
    /// and 128 triangles, 512 bytes of LDS.
    pub(crate) fn ngg_registers() -> Vec<u8> {
        let mut r = graphics_registers();
        r.splice(NGG_AT..NGG_AT, std::iter::repeat_n(0, NGG_SECTION));
        for (at, word) in [
            (ngg::GS_RSRC1, 0x002C_0041),
            (ngg::GS_RSRC2, 0x12 | 1 << 19),
            (ngg::ONCHIP, 0x2004_0080),
            (ngg::MAX_OUTPUT, 0x80),
            (ngg::SUBGRP_CNTL, 0x80),
            (ngg::OUT_PRIM_TYPE, 2),
        ] {
            put(&mut r, at, word);
        }
        r
    }

    #[test]
    fn a_serialized_mesh_pipeline_reads_its_limits_from_the_ngg_block() {
        let (ms, ps, meta) = (bytes(&VS_CODE), bytes(&PS_CODE), bytes(&STAGE_METADATA));
        let mut words = pipeline_words(3);
        put(&mut words, at::ELEMENTS, 0);
        words.truncate(at::ELEMENTS + 4);
        let mesh = |r: &[u8], w: &[u8]| graphics(r, w, Primitive::Mesh(&ms, &meta), Some((&ps, &meta)));
        let g = mesh(&ngg_registers(), &words).unwrap();
        let p = &g.primitive;
        assert_eq!((p.stage, p.wave, p.vgprs, p.lds_bytes), (HwStage::Ms, Wave::W64, 8, 512));
        let expected = MeshIo {
            outputs: vec![vs_output(0)],
            clip_cntl: 0x0140_0101,
            threads: 128,
            max_vertices: 128,
            max_primitives: 128,
            topology: 2,
        };
        assert_eq!(p.io, StageIo::Ms(expected));
        assert_eq!(p.layout, Vec::new(), "no driver SGPRs");
        assert_eq!(g.params, vec![(0, 0)]);
        let StageIo::Ps { inputs, input_addr, .. } = &g.pixel.as_ref().unwrap().io else { panic!("pixel io") };
        assert_eq!((inputs.len(), *input_addr), (1, 2), "the pixel registers past the GS section");
        assert_eq!(g.state.blend.targets[0].enable, 0);

        let refused = |at: usize, word: u32| {
            let mut r = ngg_registers();
            put(&mut r, at, word);
            mesh(&r, &words).unwrap_err()
        };
        assert!(refused(ngg::ONCHIP, 0x1004_0080).contains("64 instanced primitives of 128"));
        assert!(refused(ngg::SUBGRP_CNTL, 0x400 | 0x80).contains("GE_NGG_SUBGRP_CNTL 0x480"));
        assert!(refused(ngg::OUT_PRIM_TYPE, 0).contains("VGT_GS_OUT_PRIM_TYPE 0"));
        assert!(mesh(&ngg_registers(), &pipeline_words(3)).unwrap_err().contains("a mesh pipeline with an input layout of 1 elements"));
        assert!(mesh(&graphics_registers(), &words).unwrap_err().contains("registers of 0x184 bytes"), "a PS+VS block");
    }

    #[test]
    fn stages_past_the_vertex_program_are_named_as_unbuilt() {
        let mut d = GraphicsDesc::default();
        assert_eq!(d.unbuilt(), None);
        d.others[4].code = Block { at: 0x1000, bytes: 0x40 };
        assert_eq!(d.unbuilt(), Some("a fetch program"));
        d.others[0].metadata = Block { at: 0x2000, bytes: 0x10 };
        assert_eq!((d.mesh(), d.unbuilt()), (Some(d.others[0]), Some("a fetch program")), "a GS stage alone is a mesh program");
        d.vertex.code = Block { at: 0x3000, bytes: 0x20 };
        assert_eq!((d.mesh(), d.unbuilt()), (None, Some("a geometry program")), "beside a vertex program");
        assert_eq!(size_of::<GraphicsDesc>(), 33 * 8, "the root signature and sixteen pairs");
    }

    #[test]
    fn exported_parameters_are_found_in_the_code_control_flow_reaches() {
        let mut code = vec![0xBF82_0001, 0xC000_0000];
        code.extend_from_slice(&VS_CODE);
        assert_eq!(exported_params(&code, HwStage::Vs, Wave::W64).unwrap(), vec![(0, 0x3)], "the word branched over isn't decoded");
    }

    #[test]
    fn graphics_pipelines_the_core_cant_read_are_refused_with_their_reason() {
        let (vs, ps, meta) = (bytes(&VS_CODE), bytes(&PS_CODE), bytes(&STAGE_METADATA));
        let words = pipeline_words(3);
        let refused = |r: &[u8], p: &[u8]| graphics(r, p, Primitive::Vertex(&vs, &meta), Some((&ps, &meta))).unwrap_err();
        assert!(refused(&graphics_registers()[..0x180], &words).contains("registers of 0x180 bytes"));
        let mut blend = graphics_registers();
        put(&mut blend, at::BLEND, 0xC000_000B);
        assert!(refused(&blend, &words).contains("CB_BLEND0_CONTROL = 0xc000000b: the blend factor 11"));
        let mut two = graphics_registers();
        put(&mut two, at::PS_IN_CONTROL, 2);
        put(&mut two, at::PS_INPUT_CNTL + 4, 1);
        assert!(refused(&two, &words).contains("parameter 1, which the vertex program doesn't export"));
        put(&mut two, at::PS_INPUT_CNTL + 4, 0);
        assert!(refused(&two, &words).contains("two pixel inputs read parameter 0"));
        put(&mut two, at::PS_INPUT_CNTL + 4, 0x20);
        assert!(refused(&two, &words).contains("pixel input 1's SPI_PS_INPUT_CNTL 0x20"));
        put(&mut two, at::PS_IN_CONTROL, 3);
        assert!(refused(&two, &words).contains("registers of 0x184 bytes, not 0x18c for 3 pixel inputs"));
        assert!(refused(&graphics_registers(), &words[..words.len() - 1]).contains("input layout ends at"));
        let mut targets = words.clone();
        targets[at::TARGETS] = 9;
        assert!(refused(&graphics_registers(), &targets).contains("9 render targets"));
        let mut format = graphics_registers();
        put(&mut format, at::COL_FORMAT, 0xA0);
        assert!(refused(&format, &words).contains("render target 1's export format 10"));
        let mut few = graphics_registers();
        put(&mut few, at::VS_RSRC2, 2 << 1);
        assert!(refused(&few, &words).contains("an input layout and 2 user SGPRs"));
        let overlap = bytes(&[GRAPHICS_RECORD, 0, 0, 0, RANGE, 0x300, 0, 0, 4, 0x108, u32::MAX, 0, END, 0, 0, 0, 0, 0, 0, 0]);
        let r = graphics(&graphics_registers(), &words, Primitive::Vertex(&vs, &overlap), Some((&ps, &meta))).unwrap_err();
        assert!(r.contains("root parameter 0 is at user data 1"), "{r}");
        let compute_meta = bytes(&[0x403, 0, 0, 0, 0, 0, END, 0, 0, 0, 0, 0, 0, 0]);
        let r = graphics(&graphics_registers(), &words, Primitive::Vertex(&vs, &compute_meta), Some((&ps, &meta))).unwrap_err();
        assert!(r.contains("stage metadata of an unknown kind"), "{r}");
    }

    /// `exp pos0 v[0:3] done`, then `exp param0..2`, `s_endpgm`.
    const VS_THREE_PARAMS: [u32; 9] =
        [0xF800_08CF, 0x0302_0100, 0xF800_0203, 0x0000_0504, 0xF800_021F, 0x0302_0100, 0xF800_022F, 0x0302_0100, 0xBF81_0000];

    #[test]
    fn pixel_inputs_read_the_parameters_their_input_controls_name() {
        let (vs, ps, meta) = (bytes(&VS_THREE_PARAMS), bytes(&PS_CODE), bytes(&STAGE_METADATA));
        let mut r = graphics_registers();
        put(&mut r, at::PS_IN_CONTROL, 2);
        put(&mut r, at::PS_INPUT_CNTL, 2);
        put(&mut r, at::PS_INPUT_CNTL + 4, 0x400);
        let g = graphics(&r, &pipeline_words(3), Primitive::Vertex(&vs, &meta), Some((&ps, &meta))).unwrap();
        assert_eq!(g.params, vec![(2, 0), (0, 1)], "input 0 reads param2, input 1 param0");
        let StageIo::Ps { inputs, .. } = &g.pixel.unwrap().io else { panic!() };
        let read: Vec<_> = inputs.iter().map(|i| (i.row, i.attr, i.mask, i.flat)).collect();
        assert_eq!(read, vec![(0, 0, 0xF, false), (1, 1, 0x3, true)]);
        r.resize(0x18C, 0);
        put(&mut r, at::PS_IN_CONTROL, 3);
        put(&mut r, at::PS_INPUT_CNTL + 8, 1);
        let g = graphics(&r, &pipeline_words(3), Primitive::Vertex(&vs, &meta), Some((&ps, &meta))).unwrap();
        assert_eq!(g.params.len(), 3, "three inputs, padded to four");
        put(&mut r, at::PS_INPUT_CNTL, 0x308_0002);
        put(&mut r, at::PS_INPUT_CNTL + 4, 0x108_0000);
        let g = graphics(&r, &pipeline_words(3), Primitive::Vertex(&vs, &meta), Some((&ps, &meta))).unwrap();
        let StageIo::Ps { inputs, .. } = &g.pixel.unwrap().io else { panic!() };
        let halves: Vec<_> = inputs.iter().map(|i| (i.fp16, i.pack2, i.row2)).collect();
        assert_eq!(halves, vec![(true, true, 0), (true, false, 1), (false, false, 2)], "16-bit inputs, both halves or the low");
    }

    #[test]
    fn a_pipeline_without_a_pixel_program_draws_depth_only() {
        let (vs, meta) = (bytes(&VS_CODE), bytes(&STAGE_METADATA));
        let mut r = graphics_registers();
        r.truncate(0x17C);
        put(&mut r, at::PS_IN_CONTROL, 0);
        put(&mut r, at::DEPTH_CONTROL, 0x0070_07F6);
        let mut words = pipeline_words(3);
        (words[at::TARGET_FORMATS], words[at::TARGETS]) = (0, 0);
        words[at::DEPTH_FORMAT] = 55;
        let g = graphics(&r, &words, Primitive::Vertex(&vs, &meta), None).unwrap();
        assert!(g.pixel.is_none() && g.params.is_empty());
        let ds = &g.state.depth_stencil;
        assert_eq!((g.state.targets, g.state.depth_format, ds.depth_enable, ds.depth_write_mask, ds.depth_func), (0, 55, 1, 1, 8));
    }

    #[test]
    fn the_registers_give_blending_culling_and_the_depth_stencil_state() {
        let (vs, ps, meta) = (bytes(&VS_CODE), bytes(&PS_CODE), bytes(&STAGE_METADATA));
        let state = |r: &[u8]| graphics(r, &pipeline_words(3), Primitive::Vertex(&vs, &meta), Some((&ps, &meta))).map(|g| g.state);
        let mut r = graphics_registers();
        put(&mut r, at::BLEND, 0xE501_0504);
        put(&mut r, at::BLEND + 4, 0x4000_000B);
        put(&mut r, at::SC_MODE_CNTL, 0x0020_1A42);
        put(&mut r, at::CLIP_CNTL, 0x0C08_0000);
        put(&mut r, at::DEPTH_CONTROL, 0x0050_05E3);
        put(&mut r, at::STENCIL_CONTROL, 0x0003_1031);
        put(&mut r, at::STENCIL_REF_MASK, 0x0108_2000);
        put(&mut r, at::STENCIL_REF_MASK + 4, 0x0120_0800);
        let g = state(&r).unwrap();
        let t = |k: usize| {
            let t = g.blend.targets[k];
            (t.enable, t.src, t.op, t.dst, t.src_alpha, t.op_alpha, t.dst_alpha, t.write_mask)
        };
        assert_eq!(t(0), (1, 5, 1, 6, 2, 1, 6, 0xF), "alpha blending, the alpha's own factors premultiplied");
        assert_eq!((t(1).0, t(2).0, g.blend.independent), (0, 0, 0), "a target the pipeline hasn't isn't read");
        put(&mut r, at::BLEND, 0xC000_0A08);
        let g = state(&r).unwrap();
        let t = g.blend.targets[0];
        assert_eq!(
            (t.enable, t.src, t.op, t.dst, t.src_alpha, t.op_alpha, t.dst_alpha),
            (1, 9, 1, 11, 7, 1, 11),
            "the alpha side takes each colour factor's alpha form"
        );
        put(&mut r, at::BLEND, 0xE501_0504);
        let rs = g.rasterizer;
        assert_eq!((rs.fill, rs.cull, rs.front_ccw, rs.depth_clip), (3, 3, 1, 0), "back faces culled, no depth clip");
        let ds = g.depth_stencil;
        assert_eq!((ds.depth_enable, ds.depth_write_mask, ds.depth_func, ds.stencil_enable, ds.depth_bounds), (1, 0, 7, 1, 0));
        let face = |f: Face| (f.fail, f.depth_fail, f.pass, f.func, f.read_mask, f.write_mask);
        assert_eq!(face(ds.front), (2, 1, 3, 6, 0x20, 0x08));
        assert_eq!(face(ds.back), (2, 1, 3, 6, 0x08, 0x20), "the back face's own masks");
        put(&mut r, at::DEPTH_CONTROL, 0x0050_0563);
        assert_eq!(face(state(&r).unwrap().depth_stencil.back), face(ds.front), "no BACKFACE_ENABLE: the front's");
        let mut off = r.clone();
        put(&mut off, at::DEPTH_CONTROL, 0x0070_07F0);
        put(&mut off, at::STENCIL_CONTROL, 0x0004_4044);
        assert_eq!(state(&off).unwrap().depth_stencil.stencil_enable, 0, "stencil off: its operations aren't read");
        let refused = |at: usize, word: u32| {
            let mut bad = r.clone();
            put(&mut bad, at, word);
            state(&bad).unwrap_err()
        };
        assert!(refused(at::STENCIL_CONTROL, 0x0003_1041).contains("DB_STENCIL_CONTROL = 0x31041"), "REPLACE_OP");
        let mut steps = r.clone();
        put(&mut steps, at::STENCIL_CONTROL, 0x0003_1051);
        assert_eq!(state(&steps).unwrap().depth_stencil.front.pass, 4, "ADD_CLAMP stepping by 1: INCR_SAT");
        put(&mut steps, at::STENCIL_REF_MASK, 0x0208_2000);
        assert!(state(&steps).unwrap_err().contains("stencil operations stepping by 2"));
        assert!(refused(at::BLEND, 0xC000_0244).contains("a minimum or maximum of factors 4 and 2"));
        assert!(refused(at::BLEND, 0xC000_0013).contains("the blend factor 19"), "a constant alpha on the colour side");
        assert!(refused(at::SC_MODE_CNTL, 0x0020_1A43).contains("both faces culled"));
        assert!(refused(at::SC_MODE_CNTL, 0x0020_1A48).contains("a polygon mode"));
        assert!(refused(at::CLIP_CNTL, 0x0408_0000).contains("depth clipping at one plane only"));
    }

    #[test]
    fn the_pipeline_block_gives_its_target_count_byte_formats_and_a_padded_input_layout() {
        let mut words = pipeline_words(3);
        words.truncate(0x75);
        words[at::TARGET_FORMATS..at::TARGET_FORMATS + 8].copy_from_slice(&[0x1D, 0x1C, 0x1C, 0x1C, 0x22, 0x1C, 0, 0]);
        words[at::TARGETS] = 6;
        put(&mut words, 0x0C, 1);
        words[at::DEPTH_FORMAT] = 20;
        put(&mut words, at::ELEMENTS, 2);
        words.extend_from_slice(&6u32.to_le_bytes());
        words.extend_from_slice(b"COLOR\0");
        words.extend_from_slice(&bytes(&[0, 0x1C, 0, 12, 0, 0]));
        assert_eq!(pipeline_state(&words).unwrap_err(), "a pipeline block of 0x97 bytes whose input layout ends at 0x97");
        words.resize(0x98, 0);
        let (g, elements) = pipeline_state(&words).unwrap();
        assert_eq!((g.targets, g.target_formats, g.depth_format, elements), (6, [0x1D, 0x1C, 0x1C, 0x1C, 0x22, 0x1C, 0, 0], 20, 2));
        words[at::TARGETS] = 2;
        let (g, _) = pipeline_state(&words).unwrap();
        assert_eq!((g.targets, g.target_formats), (2, [0x1D, 0x1C, 0, 0, 0, 0, 0, 0]), "formats past the count unread");
    }
}
