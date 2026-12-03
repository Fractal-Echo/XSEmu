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
//! registers (0x184)    VGT_SHADER_STAGES_EN at 0x0C, the VS's PGM_RSRC1/2 at 0x38, the PS's at 0x4C, then
//!                      SPI_PS_INPUT_ENA, SPI_PS_IN_CONTROL, at 0x68 DB_SHADER_CONTROL, at 0x70 SPI_SHADER_COL_FORMAT, at
//!                      0xD0 CB_BLEND0..7_CONTROL
//! pipeline words       render targets at 0x0C, the first one's DXGI format, the sample mask at 0x1C, the primitive
//!                      topology type (a byte) at 0x26, the sample count and quality at 0x28, at 0x4C the input
//!                      layout's element count, then each element: u32 name length, the name, semantic index, format,
//!                      slot, offset, slot class and step rate
//! stage metadata       u32 2, 3 header words, then the compute entries
//! ```
//!
//! The graphics offsets come from one shipped pipeline, each checked against its programs (the VGPRs and user SGPRs
//! they use, the one parameter interpolated, the 16-bit colour export); the rasterizer and depth-stencil registers
//! aren't located yet. The vertex program fetches its own vertices, so the host input layout is empty; each pixel
//! input `n` reads `param<n>`, in the components the vertex program writes. With an input layout, the vertex program
//! reads the driver's vertex-buffer table from user SGPRs 0-1 and the base vertex from 2, which no metadata names.
//!
//! The registers and metadata are those of the `FSPX` part a container carries for code another compiler made
//! (`xsemu_shader::container::native::fspx`). Each root parameter arrives in user SGPRs: a table's address in one,
//! root constants in those up to the next parameter's; a static sampler's words are in the code.

use super::graphics::{DepthStencil, Face, Graphics, Rasterizer, TargetBlend};
use xsemu_shader::container::native::{ComputeIo, ExportFormat, PsInput, ResourceKind, RootParam, RootType, Usage, UsedResource, VsOutput};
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
    /// The GS, ES, HS and LS stages and the fetch shader, which the Core doesn't build yet: refused by name.
    pub others: [StageBlocks; 5],
}

impl GraphicsDesc {
    /// The first stage the Core doesn't build that the pipeline has, by name.
    pub fn unbuilt(&self) -> Option<&'static str> {
        const NAMES: [&str; 5] = ["a geometry program", "an export program", "a hull program", "a local program", "a fetch program"];
        self.others.iter().zip(NAMES).find(|(s, _)| **s != StageBlocks::default()).map(|(_, name)| name)
    }
}

const GRAPHICS_REGISTERS: usize = 0x184;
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
    /// SPI_SHADER_COL_FORMAT.
    pub const COL_FORMAT: usize = 0x70;
    /// CB_BLEND0_CONTROL to CB_BLEND7_CONTROL.
    pub const BLEND: usize = 0xD0;
    /// The pipeline block: its render targets, the first one's format, the sample mask, the primitive topology type
    /// (a byte), the sample count and quality, and the input layout's element count, its elements following.
    pub const TARGETS: usize = 0x0C;
    pub const TARGET_FORMAT: usize = 0x10;
    pub const SAMPLE_MASK: usize = 0x1C;
    pub const TOPOLOGY: usize = 0x26;
    pub const SAMPLES: usize = 0x28;
    pub const ELEMENTS: usize = 0x4C;
}
/// VGT_SHADER_STAGES_EN.VS_W32_EN and SPI_PS_IN_CONTROL.PS_W32_EN.
const VS_W32: u32 = 1 << 23;
const PS_W32: u32 = 1 << 15;
/// CB_BLENDn_CONTROL.ENABLE.
const BLEND_ENABLE: u32 = 1 << 30;
/// `exp param0`.
const PARAM0: u8 = 32;

/// What a serialized graphics pipeline holds: its two programs, which pixel input row each vertex parameter feeds, and
/// the pipeline state (whose `vs` and `ps` the caller fills).
#[derive(Debug)]
pub struct GraphicsPipeline {
    pub vertex: NativeProgram,
    pub pixel: NativeProgram,
    pub params: Vec<(u8, u8)>,
    pub state: Graphics,
}

/// The programs and state of a serialized graphics pipeline. `vertex` and `pixel` are each stage's (code, metadata).
/// The rasterizer and depth-stencil registers aren't located yet: the state has culling, depth and stencil off.
pub fn graphics(registers: &[u8], pipeline: &[u8], vertex: (&[u8], &[u8]), pixel: (&[u8], &[u8])) -> Result<GraphicsPipeline, String> {
    if registers.len() != GRAPHICS_REGISTERS {
        return Err(format!("registers of {:#x} bytes, not {GRAPHICS_REGISTERS:#x}", registers.len()));
    }
    let r = |at: usize| u32::from_le_bytes(registers[at..at + 4].try_into().expect("in the block"));
    let blend: [u32; 8] = std::array::from_fn(|k| r(at::BLEND + 4 * k));
    if let Some(k) = blend.iter().position(|&b| b & BLEND_ENABLE != 0) {
        return Err(format!("blending on render target {k} (CB_BLEND{k}_CONTROL = {:#x}), which the Core doesn't read yet", blend[k]));
    }
    let wave = |w32: bool| if w32 { Wave::W32 } else { Wave::W64 };
    let vs_code = stage_code(vertex.0)?;
    let (vs_rsrc1, vs_rsrc2) = (r(at::VS_RSRC1), r(at::VS_RSRC2));
    let vs_wave = wave(r(at::STAGES) & VS_W32 != 0);
    let outputs = exported_params(&vs_code, vs_wave)?;
    let (vs_used, vs_layout) = stage_tables(vertex.1, vs_rsrc2)?;
    let mut vertex = NativeProgram {
        stage: HwStage::Vs,
        wave: vs_wave,
        vgprs: vgprs(vs_rsrc1, vs_wave),
        sgprs: 106,
        lds_bytes: 0,
        layout: vs_layout,
        used: vs_used,
        io: StageIo::Vs { inputs: Vec::new(), outputs: outputs.iter().map(|&(param, _)| vs_output(param)).collect() },
        code: vs_code,
    };
    let (ps_rsrc1, ps_rsrc2, control) = (r(at::PS_RSRC1), r(at::PS_RSRC2), r(at::PS_IN_CONTROL));
    let ps_wave = wave(control & PS_W32 != 0);
    let mut inputs = Vec::new();
    let mut params = Vec::new();
    for n in 0..(control & 0x3F) as u8 {
        let &(_, mask) = outputs
            .iter()
            .find(|&&(param, _)| param == n)
            .ok_or_else(|| format!("the pixel program reads parameter {n}, which the vertex program doesn't export"))?;
        inputs.push(PsInput {
            usage: Usage::Generic,
            row: n,
            mask,
            attr: n,
            flat: false,
            linear: false,
            fp16: false,
            pack2: false,
            row2: 0,
        });
        params.push((n, n));
    }
    let (ps_used, ps_layout) = stage_tables(pixel.1, ps_rsrc2)?;
    let pixel = NativeProgram {
        stage: HwStage::Ps,
        wave: ps_wave,
        vgprs: vgprs(ps_rsrc1, ps_wave),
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
    };
    let (state, elements) = pipeline_state(pipeline)?;
    if elements > 0 {
        vertex.layout = driver_sgprs(&vertex.layout, vs_rsrc2)?;
    }
    Ok(GraphicsPipeline { vertex, pixel, params, state })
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

/// The parameters a vertex program exports (`exp param<n>`), each with the components it writes, from the
/// instructions its control flow reaches.
fn exported_params(code: &[u32], wave: Wave) -> Result<Vec<(u8, u8)>, String> {
    let program = Program::build(code, HwStage::Vs, wave).map_err(|e| format!("the vertex program: {e:?}"))?;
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

/// The pipeline block's state, after checking its input layout fills it exactly.
fn pipeline_state(block: &[u8]) -> Result<(Graphics, u32), String> {
    let w = |at: usize| block.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")));
    let short = || format!("a pipeline block of {:#x} bytes", block.len());
    let mut end = at::ELEMENTS + 4;
    let elements = w(at::ELEMENTS).ok_or_else(short)?;
    for _ in 0..elements {
        end += 4 + w(end).ok_or_else(short)? as usize + 24;
    }
    if end != block.len() {
        return Err(format!("a pipeline block of {:#x} bytes whose input layout ends at {end:#x}", block.len()));
    }
    let targets = w(at::TARGETS).ok_or_else(short)?;
    if targets > 1 {
        return Err(format!("{targets} render targets, whose formats the Core hasn't seen laid out"));
    }
    let mut g = Graphics {
        sample_mask: w(at::SAMPLE_MASK).ok_or_else(short)?,
        topology: u32::from(block[at::TOPOLOGY]),
        targets,
        samples: [w(at::SAMPLES).ok_or_else(short)?, w(at::SAMPLES + 4).ok_or_else(short)?],
        ..Graphics::default()
    };
    if targets == 1 {
        g.target_formats[0] = w(at::TARGET_FORMAT).ok_or_else(short)?;
    }
    g.blend.targets = [TargetBlend {
        src: 2,
        dst: 1,
        op: 1,
        src_alpha: 2,
        dst_alpha: 1,
        op_alpha: 1,
        logic_op: 4,
        write_mask: 0xF,
        ..TargetBlend::default()
    }; 8];
    g.rasterizer = Rasterizer { fill: 3, cull: 1, depth_clip: 1, ..Rasterizer::default() };
    let face = Face { fail: 1, depth_fail: 1, pass: 1, func: 8, read_mask: 0xFF, write_mask: 0xFF, ..Face::default() };
    g.depth_stencil = DepthStencil { depth_func: 2, front: face, back: face, ..DepthStencil::default() };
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
        let mut r = vec![0u8; GRAPHICS_REGISTERS];
        for (at, word) in [
            (at::VS_RSRC1, 0x002C_0041),
            (at::VS_RSRC2, 0x12),
            (at::PS_RSRC1, 0x002C_0042),
            (at::PS_RSRC2, 0x12),
            (at::PS_INPUT_ENA, 2),
            (at::PS_IN_CONTROL, 1),
            (at::DB_SHADER_CONTROL, 0x10),
            (at::COL_FORMAT, 4),
        ] {
            put(&mut r, at, word);
        }
        for k in 0..8 {
            put(&mut r, at::BLEND + 4 * k, 0x8000_0000);
        }
        r
    }

    /// The pipeline words of one R8G8B8A8_UNORM target and a one-element input layout, with topology type `topology`.
    pub(crate) fn pipeline_words(topology: u8) -> Vec<u8> {
        let mut b = vec![0u8; at::ELEMENTS + 4];
        put(&mut b, at::TARGETS, 1);
        put(&mut b, at::TARGET_FORMAT, 0x1C);
        put(&mut b, at::SAMPLE_MASK, u32::MAX);
        b[at::TOPOLOGY] = topology;
        put(&mut b, at::SAMPLES, 1);
        put(&mut b, at::ELEMENTS, 1);
        b.extend_from_slice(&9u32.to_le_bytes());
        b.extend_from_slice(b"POSITION\0");
        b.extend_from_slice(&bytes(&[0, 6, 0, 0, 0, 0]));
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
        let g = graphics(&graphics_registers(), &pipeline_words(0x13), (&vs, &meta), (&ps, &meta)).unwrap();
        assert_eq!((g.vertex.stage, g.vertex.wave, g.vertex.vgprs), (HwStage::Vs, Wave::W64, 8));
        assert_eq!((g.pixel.stage, g.pixel.wave, g.pixel.vgprs), (HwStage::Ps, Wave::W64, 12));
        assert_eq!(g.vertex.io, StageIo::Vs { inputs: Vec::new(), outputs: vec![vs_output(0)] });
        let roots: Vec<_> = g.vertex.layout.iter().map(|p| (p.root, p.user_data, p.sgprs)).collect();
        assert_eq!(roots, vec![(RootType::VertexBuffers, 0, 2), (RootType::BaseVertex, 2, 1)], "the input layout's fetch");
        let StageIo::Ps { inputs, input_addr, db_shader_control, patches, exports } = &g.pixel.io else { panic!("{:?}", g.pixel.io) };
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

    #[test]
    fn stages_past_the_vertex_program_are_named_as_unbuilt() {
        let mut d = GraphicsDesc::default();
        assert_eq!(d.unbuilt(), None);
        d.others[4].code = Block { at: 0x1000, bytes: 0x40 };
        assert_eq!(d.unbuilt(), Some("a fetch program"));
        d.others[0].metadata = Block { at: 0x2000, bytes: 0x10 };
        assert_eq!(d.unbuilt(), Some("a geometry program"));
        assert_eq!(size_of::<GraphicsDesc>(), 33 * 8, "the root signature and sixteen pairs");
    }

    #[test]
    fn exported_parameters_are_found_in_the_code_control_flow_reaches() {
        let mut code = vec![0xBF82_0001, 0xC000_0000];
        code.extend_from_slice(&VS_CODE);
        assert_eq!(exported_params(&code, Wave::W64).unwrap(), vec![(0, 0x3)], "the word branched over isn't decoded");
    }

    #[test]
    fn graphics_pipelines_the_core_cant_read_are_refused_with_their_reason() {
        let (vs, ps, meta) = (bytes(&VS_CODE), bytes(&PS_CODE), bytes(&STAGE_METADATA));
        let words = pipeline_words(3);
        let refused = |r: &[u8], p: &[u8]| graphics(r, p, (&vs, &meta), (&ps, &meta)).unwrap_err();
        assert!(refused(&graphics_registers()[..0x180], &words).contains("registers of 0x180 bytes"));
        let mut blend = graphics_registers();
        put(&mut blend, at::BLEND + 8, 0xC000_0000);
        assert!(refused(&blend, &words).contains("blending on render target 2"));
        let mut two = graphics_registers();
        put(&mut two, at::PS_IN_CONTROL, 2);
        assert!(refused(&two, &words).contains("parameter 1, which the vertex program doesn't export"));
        assert!(refused(&graphics_registers(), &words[..words.len() - 1]).contains("input layout ends at"));
        let mut targets = words.clone();
        put(&mut targets, at::TARGETS, 2);
        assert!(refused(&graphics_registers(), &targets).contains("2 render targets"));
        let mut format = graphics_registers();
        put(&mut format, at::COL_FORMAT, 0xA0);
        assert!(refused(&format, &words).contains("render target 1's export format 10"));
        let mut few = graphics_registers();
        put(&mut few, at::VS_RSRC2, 2 << 1);
        assert!(refused(&few, &words).contains("an input layout and 2 user SGPRs"));
        let overlap = bytes(&[GRAPHICS_RECORD, 0, 0, 0, RANGE, 0x300, 0, 0, 4, 0x108, u32::MAX, 0, END, 0, 0, 0, 0, 0, 0, 0]);
        let r = graphics(&graphics_registers(), &words, (&vs, &overlap), (&ps, &meta)).unwrap_err();
        assert!(r.contains("root parameter 0 is at user data 1"), "{r}");
        let compute_meta = bytes(&[0x403, 0, 0, 0, 0, 0, END, 0, 0, 0, 0, 0, 0, 0]);
        let r = graphics(&graphics_registers(), &words, (&vs, &compute_meta), (&ps, &meta)).unwrap_err();
        assert!(r.contains("stage metadata of an unknown kind"), "{r}");
    }
}
