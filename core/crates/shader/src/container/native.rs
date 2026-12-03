//! The GFX10 programs the console compiler stores in a `DXIL` part, and what the hardware needs to run each one.
//!
//! The `XDAT` index names the native blob ([`IndexEntry::NATIVE`]), or the same blob zlib-packed
//! ([`IndexEntry::NATIVE_PACKED`]). The layout below is as observed in shipped containers; a version this reader doesn't
//! know is an error, so a format change shows up as one and not as a wrong translation.
//!
//! ```text
//! packed   "XBCH", u32 version (3), u64 packed size, u64 unpacked size, then a zlib stream from 0x18
//! blob     "FSSM", u32 version (0x101), u64 payload size, then the payload from 0x10
//! payload  +0x00 u64 graphics slot count (6)
//!          +0x08 u64 record offset of each hardware stage: LS HS ES GS VS PS (0x08-0x30), mesh 0x48, compute 0x60;
//!                0xDEADBEEF_DEADBEEF when the stage is absent. Offsets are from the payload's start.
//! record   +0x00 u64 code offset, +0x08 u64 code size
//!          +0x14 u32 flags: bit 5 wave32, else wave64
//!          +0x28 u64 root layout table, +0x30 u64 used-resource table, +0x38 u32 and +0x3C u32 their entry counts
//!          +0x4C u32 LDS bytes
//!          +0x50 u32 registers: bits 0-9 VGPRs used, bits 20-27 SGPRs used
//!          stage data follows the 0x54-byte record (E below)
//! layout   20 B: u32 root type, u32 table offset (dwords), u32 user SGPRs, u32 base register, u8 first user-data dword,
//!          u8 root parameter, u16 0
//! used     20 B: u8 resource type, u8 root type, u16 0, u32 table offset (dwords), u32 lower bound, u32 stride,
//!          u8 descriptor dwords, u8 first user-data dword, u8 root parameter, u8 0
//! PS       E+0x24 32 inputs of 8 B: usage, signature row, channel mask, attribute (`v_interp`'s), default, second row of a
//!          packed pair, parameter slot, flags (bit 0 flat, 1 linear, 3 fp16, 4 two fp16 values per dword);
//!          E+0x124 u32 count; E+0x134 SPI_PS_INPUT_ADDR; E+0x138 DB_SHADER_CONTROL;
//!          E+0x148 u32 export patch size in dwords (at most 10); E+0x14C 8 patches, one per render target: u32 code offset
//!          in dwords (-1: none), then 10 variants of 10 dwords, one per export format (ZERO, 32_R, 32_GR, 32_AR, FP16,
//!          UNORM16, SNORM16, UINT16, SINT16, 32_ABGR)
//! VS       E+0x24 32 inputs of 5 B: usage, row, channel mask, VGPR of channel 0, highest channel; E+0xC4 u32 count;
//!          E+0xC8 32 outputs of 6 B: usage, row, parameter (`exp param<n>`), row again, slot, flags (bit 0 fp16, bit 1 two
//!          fp16 values per dword); E+0x188 u32 count
//! CS       E+0x24 COMPUTE_PGM_RSRC2, E+0x28 u32 x3 thread-group size
//! MS       outputs as VS (bit 7 of the parameter: per primitive, the row in `PSG1`); E+0x194 PA_CL_VS_OUT_CNTL;
//!          E+0x448 u16 group lanes, u16 most vertices, u16 most primitives, u8 user SGPRs, u8 topology (1 lines,
//!          2 triangles)
//! ```
//!
//! Merged stages (LS, HS, ES, GS) keep their stage data in another layout, not read yet: their [`StageIo`] is `Merged`.
//!
//! The layout is the one VIctory-NVIDIA's shader reader documents (GPL-3.0, THIRD_PARTY.md); this reader was written for
//! XSEmu on 2026-12-02 from that description.

use std::borrow::Cow;

use super::program::{IndexEntry, Program};
use crate::bytes::{dwords, slice, u8_at, u16_at, u32_at, u64_at};
use crate::{Error, Result};

const XBCH_VERSION: u32 = 3;
const XBCH_STREAM: u64 = 0x18;
const FSSM_VERSION: u32 = 0x101;
const FSSM_PAYLOAD: u64 = 0x10;
const GRAPHICS_SLOTS: u64 = 6;
const ABSENT: u64 = 0xDEAD_BEEF_DEAD_BEEF;
/// Native blobs are kilobytes; refuse to inflate to an absurd size.
const MAX_UNPACKED: u64 = 16 << 20;
const RECORD: u64 = 0x54;
const ENTRY: u64 = 20;
const MAX_SEMANTICS: u32 = 32;
const RENDER_TARGETS: u64 = 8;
const PATCH_VARIANTS: usize = 10;
const PATCH_VARIANT_DWORDS: u64 = 10;
const PATCH_BYTES: u64 = 4 + PATCH_VARIANTS as u64 * PATCH_VARIANT_DWORDS * 4;

/// Where each hardware stage's record offset sits in the payload.
const SLOTS: [(HwStage, u64); 8] = [
    (HwStage::Ls, 0x08),
    (HwStage::Hs, 0x10),
    (HwStage::Es, 0x18),
    (HwStage::Gs, 0x20),
    (HwStage::Vs, 0x28),
    (HwStage::Ps, 0x30),
    (HwStage::Ms, 0x48),
    (HwStage::Cs, 0x60),
];

/// The hardware stage a native program runs as.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HwStage {
    Ls,
    Hs,
    Es,
    Gs,
    Vs,
    Ps,
    /// A mesh shader, run as one NGG stage.
    Ms,
    Cs,
}

impl HwStage {
    pub const ALL: [HwStage; 8] = [HwStage::Ls, HwStage::Hs, HwStage::Es, HwStage::Gs, HwStage::Vs, HwStage::Ps, HwStage::Ms, HwStage::Cs];

    pub fn label(self) -> &'static str {
        match self {
            HwStage::Ls => "ls",
            HwStage::Hs => "hs",
            HwStage::Es => "es",
            HwStage::Gs => "gs",
            HwStage::Vs => "vs",
            HwStage::Ps => "ps",
            HwStage::Ms => "ms",
            HwStage::Cs => "cs",
        }
    }

    /// The SGPR that holds user-data dword `index`. Merged stages and mesh shaders get 8 system SGPRs first.
    pub fn user_sgpr(self, index: u8) -> u8 {
        match self {
            HwStage::Ls | HwStage::Hs | HwStage::Es | HwStage::Gs | HwStage::Ms => index + 8,
            HwStage::Vs | HwStage::Ps | HwStage::Cs => index,
        }
    }
}

/// Lanes per wave the program was compiled for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Wave {
    W32,
    W64,
}

impl Wave {
    pub fn lanes(self) -> u32 {
        match self {
            Wave::W32 => 32,
            Wave::W64 => 64,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeProgram {
    pub stage: HwStage,
    pub wave: Wave,
    /// VGPRs the program uses: v0 up to this. Bounds indexed register access.
    pub vgprs: u16,
    /// SGPRs the program uses.
    pub sgprs: u16,
    /// LDS bytes per thread group.
    pub lds_bytes: u32,
    /// Where the root signature's parameters arrive (user SGPRs).
    pub layout: Vec<RootParam>,
    /// The descriptors the program reads.
    pub used: Vec<UsedResource>,
    pub io: StageIo,
    /// GFX10 machine code, as stored.
    pub code: Vec<u32>,
}

impl NativeProgram {
    /// The code with each render target's export written for `format(render target)`, as the console patches it when it
    /// creates a pipeline. [`ExportFormat::Abgr32`] exports the shader's values unconverted, which is what a host render
    /// target that converts on write needs.
    pub fn code_with_exports(&self, format: impl Fn(u8) -> ExportFormat) -> Cow<'_, [u32]> {
        let StageIo::Ps { patches, .. } = &self.io else { return Cow::Borrowed(&self.code) };
        if patches.is_empty() {
            return Cow::Borrowed(&self.code);
        }
        let mut code = self.code.clone();
        for p in patches {
            let words = &p.variants[format(p.render_target) as usize];
            let at = p.at as usize;
            code[at..at + words.len()].copy_from_slice(words);
        }
        Cow::Owned(code)
    }
}

/// What the hardware hands a stage on entry and what it exports, from the stage data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageIo {
    Vs {
        inputs: Vec<VsInput>,
        outputs: Vec<VsOutput>,
        /// `PA_CL_VS_OUT_CNTL`, what the position exports past `pos0` are, where the pipeline gives it (a serialized
        /// pipeline's registers); none where it isn't known.
        clip_cntl: Option<u32>,
    },
    Ps {
        inputs: Vec<PsInput>,
        /// SPI_PS_INPUT_ADDR: which system values arrive in VGPRs.
        input_addr: u32,
        /// DB_SHADER_CONTROL: depth and stencil export, kill.
        db_shader_control: u32,
        patches: Vec<ExportPatch>,
        /// The format each colour target's export in the code is written for: [`ExportFormat::Abgr32`] for a
        /// container's, which the translation patches to it, and the pipeline's own for code the console's driver
        /// already finalized (no patches). A compressed (16-bit) export reads its halves in its target's 16-bit format.
        exports: [ExportFormat; RENDER_TARGETS as usize],
    },
    Cs(ComputeIo),
    Ms(MeshIo),
    /// A merged stage (LS, HS, ES, GS), whose stage data isn't read yet.
    Merged,
}

/// What a semantic is, as the stage data names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Usage {
    Generic,
    ClipDistance,
    Other(u8),
}

impl Usage {
    fn from_raw(raw: u8) -> Self {
        match raw {
            6 => Usage::Generic,
            7 => Usage::ClipDistance,
            n => Usage::Other(n),
        }
    }
}

/// A pixel shader input: what `v_interp` of attribute `attr` reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PsInput {
    pub usage: Usage,
    /// Register of the input signature.
    pub row: u8,
    pub mask: u8,
    pub attr: u8,
    pub flat: bool,
    pub linear: bool,
    pub fp16: bool,
    /// Two 16-bit values per dword; `row2` is the second one's register.
    pub pack2: bool,
    pub row2: u8,
}

/// A vertex attribute the fetch loads: channel k into VGPR `vgpr + k`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VsInput {
    pub usage: Usage,
    pub row: u8,
    pub mask: u8,
    pub vgpr: u8,
}

/// A parameter a vertex or mesh program exports with `exp param<param>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VsOutput {
    pub usage: Usage,
    /// Register of the output signature (`PSG1`'s for a per-primitive mesh output).
    pub row: u8,
    /// The export target, `param0` and up.
    pub param: u8,
    /// A mesh output written per primitive.
    pub per_primitive: bool,
    pub fp16: bool,
    pub pack2: bool,
}

/// The export formats a pixel program's colour export can be patched for, in the stage data's variant order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ExportFormat {
    Zero,
    R32,
    Gr32,
    Ar32,
    Fp16,
    Unorm16,
    Snorm16,
    Uint16,
    Sint16,
    #[default]
    Abgr32,
}

/// One render target's export instructions, in each format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportPatch {
    pub render_target: u8,
    /// Where the words go, in code dwords.
    pub at: u32,
    /// The words for each [`ExportFormat`], all of the same length.
    pub variants: [Vec<u32>; PATCH_VARIANTS],
}

/// A compute program's dispatch settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComputeIo {
    /// COMPUTE_PGM_RSRC2: user SGPRs, the system SGPRs and VGPRs that follow them, LDS size.
    pub rsrc2: u32,
    pub threads: [u32; 3],
}

impl ComputeIo {
    pub fn user_sgprs(&self) -> u8 {
        ((self.rsrc2 >> 1) & 0x1F) as u8
    }

    /// The SGPR of each enabled thread-group id component, then the thread-group info SGPR if enabled: they follow the
    /// user SGPRs in that order.
    pub fn system_sgprs(&self) -> ([Option<u8>; 3], Option<u8>) {
        let mut next = self.user_sgprs();
        let mut take = |bit: u32| {
            ((self.rsrc2 >> bit) & 1 != 0).then(|| {
                next += 1;
                next - 1
            })
        };
        let ids = [take(7), take(8), take(9)];
        (ids, take(10))
    }

    /// How many thread-id components arrive in v0, v1, v2 (1 to 3).
    pub fn thread_id_vgprs(&self) -> u8 {
        ((self.rsrc2 >> 11) & 3) as u8 + 1
    }

    pub fn scratch(&self) -> bool {
        self.rsrc2 & 1 != 0
    }

    /// LDS bytes per thread group (granules of 512).
    pub fn lds_bytes(&self) -> u32 {
        ((self.rsrc2 >> 15) & 0x1FF) * 512
    }
}

/// A mesh program's outputs and limits. Lane n of the group exports vertex n and primitive n.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeshIo {
    pub outputs: Vec<VsOutput>,
    /// PA_CL_VS_OUT_CNTL: which clip and cull distances the position exports carry.
    pub clip_cntl: u32,
    pub threads: u32,
    pub max_vertices: u32,
    pub max_primitives: u32,
    /// 1 lines, 2 triangles.
    pub topology: u8,
}

/// How a root parameter reaches the program.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RootType {
    Constants,
    /// A 64-bit buffer address.
    Descriptor,
    /// The 32-bit heap address of a descriptor table range.
    Table,
    /// A sampler the root signature fixes; the code holds its words.
    StaticSampler,
    /// The 32-bit address of the CBV/SRV/UAV heap (dynamic resources).
    ResourceHeap,
    SamplerHeap,
    /// The driver's own user SGPRs, which a pipeline finalized by the console's driver (a serialized pipeline) reads and
    /// no container names. A vertex program's vertex-buffer table (two SGPRs: the address of a V# per input-assembler
    /// slot, slot `n` 16 bytes in), which reads [`crate::binding::Bindings::vertex_buffers`]; its base vertex (one SGPR,
    /// [`crate::binding::Bindings::first_vertex`], which the vertex index holds too); and its start instance (one SGPR,
    /// [`crate::binding::Bindings::start_instance`]).
    VertexBuffers,
    BaseVertex,
    StartInstance,
    Other(u32),
}

impl RootType {
    fn from_raw(raw: u32) -> Self {
        match raw {
            0 => RootType::Constants,
            1 => RootType::Descriptor,
            3 => RootType::Table,
            4 => RootType::StaticSampler,
            5 => RootType::ResourceHeap,
            6 => RootType::SamplerHeap,
            n => RootType::Other(n),
        }
    }
}

/// One root parameter (or table range) and the user SGPRs it arrives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootParam {
    pub root: RootType,
    pub table_offset_dwords: u32,
    pub sgprs: u32,
    /// Shader register of the first descriptor (the `b`/`t`/`u`/`s` number).
    pub base_register: u32,
    /// First user-data dword ([`HwStage::user_sgpr`] turns it into an SGPR).
    pub user_data: u8,
    /// The parameter's index in the root signature.
    pub slot: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResourceKind {
    Srv,
    Sampler,
    Cbv,
    Uav,
    Other(u8),
}

impl ResourceKind {
    fn from_raw(raw: u8) -> Self {
        match raw {
            0 => ResourceKind::Srv,
            1 => ResourceKind::Sampler,
            2 => ResourceKind::Cbv,
            3 => ResourceKind::Uav,
            n => ResourceKind::Other(n),
        }
    }
}

/// A descriptor range the program reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsedResource {
    pub kind: ResourceKind,
    pub root: RootType,
    pub table_offset_dwords: u32,
    /// Shader register of the first descriptor read.
    pub lower_bound: u32,
    pub stride: u32,
    /// Descriptor size in dwords (4 or 8).
    pub dwords: u8,
    pub user_data: u8,
    pub slot: u8,
}

/// The native programs a program's `XDAT` index holds; none for the PC layout.
pub fn from_index(program: &Program<'_>) -> Result<Vec<NativeProgram>> {
    let mut out = Vec::new();
    for e in &program.index {
        match e.kind {
            IndexEntry::NATIVE => out.extend(fssm(e.data)?),
            IndexEntry::NATIVE_PACKED => out.extend(fssm(&unpack(e.data)?)?),
            _ => {}
        }
    }
    Ok(out)
}

/// An `XBCH` blob's zlib stream, inflated to exactly its stated size.
pub fn unpack(blob: &[u8]) -> Result<Vec<u8>> {
    if slice(blob, 0, 4) != Some(b"XBCH") {
        return Err(Error::Malformed("packed native blob lacks its XBCH magic"));
    }
    let header = |at| u64_at(blob, at).ok_or(Error::Malformed("XBCH header truncated"));
    if u32_at(blob, 4) != Some(XBCH_VERSION) {
        return Err(Error::Unsupported("XBCH version"));
    }
    let (packed, unpacked) = (header(8)?, header(16)?);
    if unpacked > MAX_UNPACKED {
        return Err(Error::Malformed("implausible XBCH unpacked size"));
    }
    let stream = slice(blob, XBCH_STREAM, packed).ok_or(Error::Malformed("XBCH stream runs past its blob"))?;
    let out = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(stream, unpacked as usize)
        .map_err(|_| Error::Malformed("XBCH stream doesn't inflate to its stated size"))?;
    if out.len() as u64 != unpacked {
        return Err(Error::Malformed("XBCH stream doesn't inflate to its stated size"));
    }
    Ok(out)
}

/// The programs of an `FSSM` blob, in stage order.
pub fn fssm(blob: &[u8]) -> Result<Vec<NativeProgram>> {
    if slice(blob, 0, 4) != Some(b"FSSM") {
        return Err(Error::Malformed("native blob lacks its FSSM magic"));
    }
    if u32_at(blob, 4) != Some(FSSM_VERSION) {
        return Err(Error::Unsupported("FSSM version"));
    }
    let payload = blob.get(FSSM_PAYLOAD as usize..).unwrap_or_default();
    if u64_at(blob, 8) != Some(payload.len() as u64) {
        return Err(Error::Malformed("FSSM payload size disagrees with its blob"));
    }
    let word = |at| u64_at(payload, at).ok_or(Error::Malformed("FSSM payload truncated"));
    if word(0)? != GRAPHICS_SLOTS {
        return Err(Error::Unsupported("FSSM graphics slot count"));
    }
    let mut out = Vec::new();
    for (stage, at) in SLOTS {
        let start = word(at)?;
        if start != ABSENT {
            out.push(record(payload, stage, start)?);
        }
    }
    Ok(out)
}

fn record(payload: &[u8], stage: HwStage, start: u64) -> Result<NativeProgram> {
    let rec = slice(payload, start, RECORD).ok_or(Error::Malformed("FSSM record runs past its payload"))?;
    let r32 = |at| u32_at(rec, at).expect("inside the record");
    let r64 = |at| u64_at(rec, at).expect("inside the record");
    let code = slice(payload, r64(0), r64(8)).ok_or(Error::Malformed("native code runs past its payload"))?;
    let code = dwords(code).ok_or(Error::Malformed("native code isn't whole dwords"))?;
    let regs = r32(0x50);
    let vgprs = (regs & 0x3FF) as u16;
    if vgprs > 256 {
        return Err(Error::Malformed("implausible VGPR count"));
    }
    let table = |at, count_at| -> Result<Vec<[u8; ENTRY as usize]>> {
        let count = r32(count_at);
        if count == 0 {
            return Ok(Vec::new());
        }
        let bytes = slice(payload, r64(at), ENTRY * u64::from(count)).ok_or(Error::Malformed("root table runs past its payload"))?;
        Ok(bytes.as_chunks::<{ ENTRY as usize }>().0.to_vec())
    };
    let layout = table(0x28, 0x38)?
        .iter()
        .map(|e| RootParam {
            root: RootType::from_raw(le32(e, 0)),
            table_offset_dwords: le32(e, 4),
            sgprs: le32(e, 8),
            base_register: le32(e, 12),
            user_data: e[16],
            slot: e[17],
        })
        .collect();
    let used = table(0x30, 0x3C)?
        .iter()
        .map(|e| UsedResource {
            kind: ResourceKind::from_raw(e[0]),
            root: RootType::from_raw(e[1].into()),
            table_offset_dwords: le32(e, 4),
            lower_bound: le32(e, 8),
            stride: le32(e, 12),
            dwords: e[16],
            user_data: e[17],
            slot: e[18],
        })
        .collect();
    let data = &payload[(start + RECORD) as usize..];
    let lds_bytes = r32(0x4C);
    let io = match stage {
        HwStage::Vs => StageIo::Vs { inputs: vs_inputs(data)?, outputs: vs_outputs(data)?, clip_cntl: None },
        HwStage::Ps => ps_io(data, code.len())?,
        HwStage::Cs => StageIo::Cs(ComputeIo {
            rsrc2: stage_u32(data, 0x24)?,
            threads: [stage_u32(data, 0x28)?, stage_u32(data, 0x2C)?, stage_u32(data, 0x30)?],
        }),
        HwStage::Ms => ms_io(data)?,
        HwStage::Ls | HwStage::Hs | HwStage::Es | HwStage::Gs => StageIo::Merged,
    };
    Ok(NativeProgram {
        stage,
        wave: if r32(0x14) & (1 << 5) != 0 { Wave::W32 } else { Wave::W64 },
        vgprs,
        sgprs: ((regs >> 20) & 0xFF) as u16,
        lds_bytes,
        layout,
        used,
        io,
        code,
    })
}

fn le32(e: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(e[at..at + 4].try_into().expect("inside the entry"))
}

fn stage_u32(data: &[u8], at: u64) -> Result<u32> {
    u32_at(data, at).ok_or(Error::Malformed("stage data truncated"))
}

/// `count` (at `count_at`) entries of `size` bytes from `at`.
fn semantics(data: &[u8], at: u64, size: u64, count_at: u64) -> Result<Vec<&[u8]>> {
    let count = stage_u32(data, count_at)?;
    if count > MAX_SEMANTICS {
        return Err(Error::Malformed("implausible semantic count"));
    }
    let bytes = slice(data, at, size * u64::from(count)).ok_or(Error::Malformed("stage data truncated"))?;
    Ok(bytes.chunks_exact(size as usize).collect())
}

fn vs_inputs(data: &[u8]) -> Result<Vec<VsInput>> {
    Ok(semantics(data, 0x24, 5, 0xC4)?
        .into_iter()
        .map(|e| VsInput { usage: Usage::from_raw(e[0]), row: e[1], mask: e[2] & 0xF, vgpr: e[3] })
        .collect())
}

fn vs_outputs(data: &[u8]) -> Result<Vec<VsOutput>> {
    Ok(semantics(data, 0xC8, 6, 0x188)?
        .into_iter()
        .map(|e| VsOutput {
            usage: Usage::from_raw(e[0]),
            row: e[1],
            param: e[2] & 0x7F,
            per_primitive: e[2] & 0x80 != 0,
            fp16: e[5] & 1 != 0,
            pack2: e[5] & 2 != 0,
        })
        .collect())
}

fn ps_io(data: &[u8], code_dwords: usize) -> Result<StageIo> {
    let inputs = semantics(data, 0x24, 8, 0x124)?
        .into_iter()
        .map(|e| PsInput {
            usage: Usage::from_raw(e[0]),
            row: e[1],
            mask: e[2] & 0xF,
            attr: e[3],
            row2: e[5],
            flat: e[7] & 1 != 0,
            linear: e[7] & 2 != 0,
            fp16: e[7] & 8 != 0,
            pack2: e[7] & 0x10 != 0,
        })
        .collect();
    let size = u64::from(stage_u32(data, 0x148)?);
    if size > PATCH_VARIANT_DWORDS {
        return Err(Error::Malformed("implausible export patch size"));
    }
    let mut patches = Vec::new();
    for rt in 0..RENDER_TARGETS {
        let at = 0x14C + rt * PATCH_BYTES;
        let offset = stage_u32(data, at)?;
        if offset == u32::MAX {
            continue;
        }
        if u64::from(offset) + size > code_dwords as u64 {
            return Err(Error::Malformed("export patch outside the code"));
        }
        let variant = |v: u64| -> Result<Vec<u32>> {
            let from = at + 4 + v * PATCH_VARIANT_DWORDS * 4;
            (0..size).map(|i| stage_u32(data, from + 4 * i)).collect()
        };
        let variants = [
            variant(0)?,
            variant(1)?,
            variant(2)?,
            variant(3)?,
            variant(4)?,
            variant(5)?,
            variant(6)?,
            variant(7)?,
            variant(8)?,
            variant(9)?,
        ];
        patches.push(ExportPatch { render_target: rt as u8, at: offset, variants });
    }
    Ok(StageIo::Ps {
        inputs,
        input_addr: stage_u32(data, 0x134)?,
        db_shader_control: stage_u32(data, 0x138)?,
        patches,
        exports: Default::default(),
    })
}

fn ms_io(data: &[u8]) -> Result<StageIo> {
    let half = |at| u16_at(data, at).map(u32::from).ok_or(Error::Malformed("stage data truncated"));
    Ok(StageIo::Ms(MeshIo {
        outputs: vs_outputs(data)?,
        clip_cntl: stage_u32(data, 0x194)?,
        threads: half(0x448)?,
        max_vertices: half(0x44A)?,
        max_primitives: half(0x44C)?,
        topology: u8_at(data, 0x44F).ok_or(Error::Malformed("stage data truncated"))?,
    }))
}

/// The compute program of an `ACCC` part, the ACO backend's code, beside the original backend's program or in place of
/// it. Layout as observed (offsets from "FSPX"):
///
/// ```text
/// +0x00 "FSPX", u32 version (1), u32 entry count, u32 size; 16-byte entries from +0x10: u32 kind, u32 offset, u32 size, u32 0
/// kind 0  pipeline registers, 0x1C B: +0x0C u16 x3 thread-group size, +0x12 u16 flags (bit 4 wave32),
///         +0x14 COMPUTE_PGM_RSRC1, +0x18 COMPUTE_PGM_RSRC2
/// kind 6  the GFX10 code
/// kind 7  program metadata: u32, u32, u32 code dwords, u64 0, u32; then 32-byte records from +0x18, each tagged by its
///         first byte: 0x41 a resource the code reads (u8 resource type and u8 root type at +4, u32 table offset at +8,
///         u32 register at +12, u8 descriptor dwords at +20, u8 user-data dword at +21, u8 root parameter at +22),
///         0x42 a view declaration (skipped), 0x43 the shader's hash, which ends them
/// ```
pub fn fspx(part: &[u8]) -> Result<NativeProgram> {
    if slice(part, 0, 4) != Some(b"FSPX") {
        return Err(Error::Malformed("ACCC part lacks its FSPX magic"));
    }
    if u32_at(part, 4) != Some(1) {
        return Err(Error::Unsupported("FSPX version"));
    }
    let count = u32_at(part, 8).ok_or(Error::Malformed("FSPX header truncated"))?;
    if count > 64 {
        return Err(Error::Malformed("implausible FSPX entry count"));
    }
    let entry = |kind: u32| -> Result<&[u8]> {
        for i in 0..u64::from(count) {
            let at = 0x10 + 16 * i;
            let word = |k: u64| u32_at(part, at + 4 * k).ok_or(Error::Malformed("FSPX entries truncated"));
            if word(0)? == kind {
                return slice(part, word(1)?.into(), word(2)?.into()).ok_or(Error::Malformed("FSPX entry runs past its part"));
            }
        }
        Err(Error::Malformed("FSPX entry missing"))
    };
    let (packet, code, meta) = (entry(0)?, entry(6)?, entry(7)?);
    let code = dwords(code).ok_or(Error::Malformed("native code isn't whole dwords"))?;
    let field = |b: &[u8], at| u32_at(b, at).ok_or(Error::Malformed("FSPX entry truncated"));
    if field(meta, 8)? as usize != code.len() {
        return Err(Error::Malformed("FSPX code size disagrees with its metadata"));
    }
    let half = |at| u16_at(packet, at).map(u32::from).ok_or(Error::Malformed("FSPX entry truncated"));
    let wave = if half(0x12)? & (1 << 4) != 0 { Wave::W32 } else { Wave::W64 };
    let granules = (field(packet, 0x14)? & 0x3F) + 1;
    let rsrc2 = field(packet, 0x18)?;
    let (layout, used) = fspx_records(meta, ((rsrc2 >> 1) & 0x1F) as u8)?;
    let io = ComputeIo { rsrc2, threads: [half(0x0C)?, half(0x0E)?, half(0x10)?] };
    Ok(NativeProgram {
        stage: HwStage::Cs,
        wave,
        vgprs: (granules * if wave == Wave::W64 { 4 } else { 8 }).min(256) as u16,
        // GFX10 gives every wave all of its addressable SGPRs.
        sgprs: 106,
        lds_bytes: io.lds_bytes(),
        layout,
        used,
        io: StageIo::Cs(io),
        code,
    })
}

/// The root layout and resources of FSPX metadata records, for a program with `user_sgprs` user SGPRs. A record's
/// descriptor dwords aren't a root-constants parameter's SGPR count (a CBV's is 4): its constants run to the next
/// parameter's user data, or to the last user SGPR, as the same program's FSSM layout says.
fn fspx_records(meta: &[u8], user_sgprs: u8) -> Result<(Vec<RootParam>, Vec<UsedResource>)> {
    let mut layout: Vec<RootParam> = Vec::new();
    let mut used = Vec::new();
    for e in meta.get(0x18..).unwrap_or_default().as_chunks::<32>().0 {
        match e[0] {
            0x41 => {}
            0x42 => continue,
            0x43 => break,
            _ => return Err(Error::Malformed("unknown FSPX metadata record")),
        }
        let u = UsedResource {
            kind: ResourceKind::from_raw(e[4]),
            root: RootType::from_raw(e[5].into()),
            table_offset_dwords: le32(e, 8),
            lower_bound: le32(e, 12),
            stride: 0,
            dwords: e[20],
            user_data: e[21],
            slot: e[22],
        };
        let sgprs = match u.root {
            RootType::Table => 1,
            RootType::Descriptor => 2,
            RootType::Constants => 1,
            RootType::StaticSampler => 0,
            _ => return Err(Error::Unsupported("FSPX resource of this root type")),
        };
        if sgprs > 0 && !layout.iter().any(|p| p.slot == u.slot) {
            layout.push(RootParam {
                root: u.root,
                table_offset_dwords: 0,
                sgprs,
                base_register: u.lower_bound,
                user_data: u.user_data,
                slot: u.slot,
            });
        }
        used.push(u);
    }
    let starts: Vec<u8> = layout.iter().map(|p| p.user_data).collect();
    for p in layout.iter_mut().filter(|p| p.root == RootType::Constants) {
        let end = starts.iter().copied().filter(|&s| s > p.user_data).min().unwrap_or(user_sgprs);
        p.sgprs = u32::from(end.saturating_sub(p.user_data)).max(1);
    }
    Ok((layout, used))
}

#[cfg(any(test, feature = "testing"))]
pub mod build {
    //! Native blobs written from the layout above.

    use super::*;

    /// Stage data long enough for every stage's fields, with no semantics and every export patch absent.
    pub fn stage_data() -> Vec<u8> {
        let mut d = vec![0; 0xE00];
        for rt in 0..RENDER_TARGETS {
            let at = (0x14C + rt * PATCH_BYTES) as usize;
            d[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        }
        d
    }

    pub struct Stage {
        pub stage: HwStage,
        pub wave32: bool,
        pub vgprs: u32,
        pub sgprs: u32,
        pub code: Vec<u32>,
        pub layout: Vec<[u8; 20]>,
        pub used: Vec<[u8; 20]>,
        pub data: Vec<u8>,
    }

    impl Stage {
        pub fn new(stage: HwStage, code: &[u32]) -> Self {
            Stage {
                stage,
                wave32: false,
                vgprs: 24,
                sgprs: 40,
                code: code.to_vec(),
                layout: Vec::new(),
                used: Vec::new(),
                data: stage_data(),
            }
        }
    }

    /// An FSSM blob holding these stages.
    pub fn fssm_blob(stages: &[Stage]) -> Vec<u8> {
        let mut payload = vec![0u8; 0x68];
        payload[0..8].copy_from_slice(&GRAPHICS_SLOTS.to_le_bytes());
        for (_, at) in SLOTS {
            payload[at as usize..at as usize + 8].copy_from_slice(&ABSENT.to_le_bytes());
        }
        for s in stages {
            let code_at = payload.len() as u64;
            for w in &s.code {
                payload.extend_from_slice(&w.to_le_bytes());
            }
            let layout_at = payload.len() as u64;
            payload.extend(s.layout.iter().flatten());
            let used_at = payload.len() as u64;
            payload.extend(s.used.iter().flatten());
            let rec_at = payload.len() as u64;
            let mut rec = vec![0u8; RECORD as usize];
            rec[0..8].copy_from_slice(&code_at.to_le_bytes());
            rec[8..16].copy_from_slice(&(4 * s.code.len() as u64).to_le_bytes());
            rec[0x14..0x18].copy_from_slice(&(u32::from(s.wave32) << 5).to_le_bytes());
            rec[0x28..0x30].copy_from_slice(&layout_at.to_le_bytes());
            rec[0x30..0x38].copy_from_slice(&used_at.to_le_bytes());
            rec[0x38..0x3C].copy_from_slice(&(s.layout.len() as u32).to_le_bytes());
            rec[0x3C..0x40].copy_from_slice(&(s.used.len() as u32).to_le_bytes());
            rec[0x4C..0x50].copy_from_slice(&4096u32.to_le_bytes());
            rec[0x50..0x54].copy_from_slice(&(s.vgprs | (s.sgprs << 20)).to_le_bytes());
            payload.extend_from_slice(&rec);
            payload.extend_from_slice(&s.data);
            let slot = SLOTS.iter().find(|x| x.0 == s.stage).unwrap().1 as usize;
            payload[slot..slot + 8].copy_from_slice(&rec_at.to_le_bytes());
        }
        let mut out = b"FSSM".to_vec();
        out.extend_from_slice(&FSSM_VERSION.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    /// `blob` packed as XBCH.
    pub fn xbch(blob: &[u8]) -> Vec<u8> {
        let stream = miniz_oxide::deflate::compress_to_vec_zlib(blob, 6);
        let mut out = b"XBCH".to_vec();
        out.extend_from_slice(&XBCH_VERSION.to_le_bytes());
        out.extend_from_slice(&(stream.len() as u64).to_le_bytes());
        out.extend_from_slice(&(blob.len() as u64).to_le_bytes());
        out.extend_from_slice(&stream);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::build::*;
    use super::*;
    use crate::container::program;

    fn layout_entry(root: u32, sgprs: u32, base: u32, user_data: u8, slot: u8) -> [u8; 20] {
        let mut e = [0u8; 20];
        e[0..4].copy_from_slice(&root.to_le_bytes());
        e[8..12].copy_from_slice(&sgprs.to_le_bytes());
        e[12..16].copy_from_slice(&base.to_le_bytes());
        e[16] = user_data;
        e[17] = slot;
        e
    }

    #[test]
    fn a_compute_blob_reads_back_with_its_layout_and_dispatch() {
        let mut cs = Stage::new(HwStage::Cs, &[0xBF81_0000]);
        cs.wave32 = true;
        cs.layout = vec![layout_entry(3, 1, 0, 0, 0), layout_entry(1, 2, 2, 1, 1)];
        let mut used = [0u8; 20];
        used[0] = 3;
        used[1] = 3;
        used[8..12].copy_from_slice(&5u32.to_le_bytes());
        used[16] = 8;
        cs.used = vec![used];
        // USER_SGPR 2, TGID_X and TGID_Y, TG_SIZE, two thread-id components, 2 KiB LDS.
        let rsrc2: u32 = (2 << 1) | (1 << 7) | (1 << 8) | (1 << 10) | (1 << 11) | (4 << 15);
        cs.data[0x24..0x28].copy_from_slice(&rsrc2.to_le_bytes());
        for (i, n) in [64u32, 2, 1].into_iter().enumerate() {
            cs.data[0x28 + 4 * i..0x2C + 4 * i].copy_from_slice(&n.to_le_bytes());
        }
        let programs = fssm(&fssm_blob(&[cs])).unwrap();
        let [p] = &programs[..] else { panic!("one program") };
        assert_eq!((p.stage, p.wave, p.vgprs, p.sgprs, p.lds_bytes), (HwStage::Cs, Wave::W32, 24, 40, 4096));
        assert_eq!(p.code, [0xBF81_0000]);
        assert_eq!(p.layout.len(), 2);
        assert_eq!(
            (p.layout[1].root, p.layout[1].sgprs, p.layout[1].base_register, p.layout[1].user_data),
            (RootType::Descriptor, 2, 2, 1)
        );
        assert_eq!((p.used[0].kind, p.used[0].root, p.used[0].lower_bound, p.used[0].dwords), (ResourceKind::Uav, RootType::Table, 5, 8));
        let StageIo::Cs(io) = p.io else { panic!("compute io") };
        assert_eq!(io.threads, [64, 2, 1]);
        assert_eq!(io.user_sgprs(), 2);
        assert_eq!(io.system_sgprs(), ([Some(2), Some(3), None], Some(4)));
        assert_eq!(io.thread_id_vgprs(), 2);
        assert_eq!(io.lds_bytes(), 2048);
        assert!(!io.scratch());
    }

    #[test]
    fn a_root_table_is_bounded_by_its_payload_not_by_a_count() {
        let mut cs = Stage::new(HwStage::Cs, &[0xBF81_0000]);
        cs.used = vec![[0u8; 20]; 1000];
        let programs = fssm(&fssm_blob(&[cs])).unwrap();
        assert_eq!(programs[0].used.len(), 1000);
        let mut blob = fssm_blob(&[Stage::new(HwStage::Cs, &[0xBF81_0000])]);
        let rec = blob.len() - RECORD as usize - stage_data().len();
        blob[rec + 0x3C..rec + 0x40].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(fssm(&blob).err(), Some(Error::Malformed("root table runs past its payload")));
    }

    #[test]
    fn a_vertex_and_pixel_pair_reads_back_in_stage_order() {
        let mut vs = Stage::new(HwStage::Vs, &[1, 2]);
        vs.data[0x24..0x29].copy_from_slice(&[6, 0, 0xF, 4, 3]);
        vs.data[0xC4] = 1;
        vs.data[0xC8..0xCE].copy_from_slice(&[6, 1, 0, 1, 0, 2]);
        vs.data[0x188] = 1;
        let mut ps = Stage::new(HwStage::Ps, &[3, 4, 5, 6]);
        ps.data[0x24..0x2C].copy_from_slice(&[6, 1, 0x3, 0, 0, 0, 0, 0x1]);
        ps.data[0x124] = 1;
        ps.data[0x134..0x138].copy_from_slice(&0x2u32.to_le_bytes());
        ps.data[0x148] = 2;
        // Render target 1 patched at dword 2; variant v's words are v * 10 + i.
        let at = (0x14C + PATCH_BYTES) as usize;
        ps.data[at..at + 4].copy_from_slice(&2u32.to_le_bytes());
        for v in 0..10usize {
            for i in 0..2usize {
                let w = at + 4 + v * 40 + 4 * i;
                ps.data[w..w + 4].copy_from_slice(&((v * 10 + i) as u32).to_le_bytes());
            }
        }
        let blob = fssm_blob(&[ps, vs]);
        let programs = fssm(&blob).unwrap();
        assert_eq!(programs.iter().map(|p| p.stage).collect::<Vec<_>>(), [HwStage::Vs, HwStage::Ps]);
        let StageIo::Vs { inputs, outputs, .. } = &programs[0].io else { panic!("vertex io") };
        assert_eq!(inputs[0], VsInput { usage: Usage::Generic, row: 0, mask: 0xF, vgpr: 4 });
        assert_eq!(outputs[0], VsOutput { usage: Usage::Generic, row: 1, param: 0, per_primitive: false, fp16: false, pack2: true });
        let ps = &programs[1];
        let StageIo::Ps { inputs, input_addr, patches, .. } = &ps.io else { panic!("pixel io") };
        assert!(inputs[0].flat && inputs[0].mask == 3);
        assert_eq!(*input_addr, 2);
        assert_eq!(patches.len(), 1);
        assert_eq!((patches[0].render_target, patches[0].at), (1, 2));
        assert_eq!(ps.code_with_exports(|_| ExportFormat::Abgr32).as_ref(), [3, 4, 90, 91]);
        assert_eq!(ps.code_with_exports(|_| ExportFormat::Zero).as_ref(), [3, 4, 0, 1]);
        assert_eq!(programs[0].code_with_exports(|_| ExportFormat::Zero).as_ref(), [1, 2]);
    }

    #[test]
    fn packed_blobs_inflate_through_the_index() {
        let blob = fssm_blob(&[Stage::new(HwStage::Cs, &[7, 8, 9])]);
        let packed = xbch(&blob);
        let part = program::build::part(5, (6, 5), &[], &[(0x0d, &packed), (0x10, &[0; 16])]);
        let p = Program::parse(&part).unwrap();
        let native = from_index(&p).unwrap();
        assert_eq!(native.len(), 1);
        assert_eq!(native[0].code, [7, 8, 9]);

        let mut short = packed.clone();
        short[16..24].copy_from_slice(&(blob.len() as u64 + 1).to_le_bytes());
        assert_eq!(unpack(&short).unwrap_err(), Error::Malformed("XBCH stream doesn't inflate to its stated size"));
        let mut long = packed.clone();
        long[16..24].copy_from_slice(&(blob.len() as u64 - 1).to_le_bytes());
        assert!(unpack(&long).is_err());
        let mut huge = packed.clone();
        huge[16..24].copy_from_slice(&(MAX_UNPACKED + 1).to_le_bytes());
        assert!(unpack(&huge).is_err());
        let mut corrupt = packed.clone();
        let mid = 0x18 + (packed.len() - 0x18) / 2;
        corrupt[mid] ^= 0xFF;
        assert!(unpack(&corrupt).is_err() || unpack(&corrupt).unwrap() != blob);
        for len in 0..packed.len() {
            assert!(unpack(&packed[..len]).is_err(), "{len}");
        }
    }

    #[test]
    fn broken_blobs_are_errors_not_panics() {
        let mut cs = Stage::new(HwStage::Cs, &[1, 2, 3]);
        cs.layout = vec![layout_entry(0, 4, 0, 0, 0)];
        let mut ps = Stage::new(HwStage::Ps, &[1]);
        ps.data[0x148] = 1;
        let blob = fssm_blob(&[cs, ps]);
        assert!(fssm(&blob).is_ok());
        for len in 0..blob.len() {
            assert!(fssm(&blob[..len]).is_err(), "{len}");
        }
        // Flip every byte of the slot table and the records' offsets: an error or a parse, never a panic.
        for at in 0..blob.len().min(0x200) {
            let mut bad = blob.clone();
            bad[at] ^= 0xFF;
            let _ = fssm(&bad);
        }
        let mut bad = blob.clone();
        bad[4] = 0;
        assert_eq!(fssm(&bad).unwrap_err(), Error::Unsupported("FSSM version"));
    }

    #[test]
    fn an_export_patch_past_the_code_is_refused() {
        let mut ps = Stage::new(HwStage::Ps, &[1, 2]);
        ps.data[0x148] = 2;
        ps.data[0x14C..0x150].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(fssm(&fssm_blob(&[ps])).unwrap_err(), Error::Malformed("export patch outside the code"));
    }

    #[test]
    fn merged_and_mesh_stages_read() {
        let mut ms = Stage::new(HwStage::Ms, &[0]);
        ms.data[0xC8..0xCE].copy_from_slice(&[6, 2, 0x81, 2, 0, 1]);
        ms.data[0x188] = 1;
        ms.data[0x448..0x450].copy_from_slice(&[128, 0, 64, 0, 126, 0, 3, 2]);
        let p = fssm(&fssm_blob(&[Stage::new(HwStage::Gs, &[0]), ms])).unwrap();
        assert_eq!(p[0].io, StageIo::Merged);
        assert_eq!(p[0].stage.user_sgpr(0), 8);
        let StageIo::Ms(io) = &p[1].io else { panic!("mesh io") };
        assert_eq!((io.threads, io.max_vertices, io.max_primitives, io.topology), (128, 64, 126, 2));
        assert!(io.outputs[0].per_primitive && io.outputs[0].param == 1 && io.outputs[0].fp16);
    }

    fn fspx_part(meta_dwords: u32, records: &[[u8; 32]]) -> Vec<u8> {
        fspx_part_with(meta_dwords, records, 1)
    }

    fn fspx_part_with(meta_dwords: u32, records: &[[u8; 32]], user_sgprs: u32) -> Vec<u8> {
        let mut packet = vec![0u8; 0x1C];
        packet[0x0C..0x12].copy_from_slice(&[8, 0, 8, 0, 1, 0]);
        packet[0x12] = 1 << 4;
        packet[0x14..0x18].copy_from_slice(&3u32.to_le_bytes());
        packet[0x18..0x1C].copy_from_slice(&((user_sgprs << 1) | (1 << 7)).to_le_bytes());
        let code: Vec<u8> = [0xBF81_0000u32, 0].iter().flat_map(|w| w.to_le_bytes()).collect();
        let mut meta = vec![0u8; 0x18];
        meta[8..12].copy_from_slice(&meta_dwords.to_le_bytes());
        meta.extend(records.iter().flatten());
        let entries: [(u32, &[u8]); 3] = [(0, &packet), (6, &code), (7, &meta)];
        let mut out = b"FSPX".to_vec();
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        let mut at = 0x10 + 16 * entries.len();
        for (kind, data) in entries {
            for w in [kind, at as u32, data.len() as u32, 0] {
                out.extend_from_slice(&w.to_le_bytes());
            }
            at += data.len();
        }
        for (_, data) in entries {
            out.extend_from_slice(data);
        }
        out
    }

    #[test]
    fn aco_code_beside_the_original_backends_is_its_own_form_and_comes_second() {
        use crate::container::{Dxbc, Form, Shader, build::dxbc};
        let mut hash = [0u8; 32];
        hash[0] = 0x43;
        let accc = fspx_part(2, &[hash]);
        let case = crate::testing::cases().into_iter().next().unwrap();
        let original = crate::testing::container(&case.native());
        let parts: Vec<([u8; 4], Vec<u8>)> = Dxbc::parse(&original).unwrap().parts.iter().map(|p| (p.tag.0, p.data.to_vec())).collect();
        let with = |extra: &[(&[u8; 4], &[u8])]| {
            let mut all: Vec<(&[u8; 4], &[u8])> = parts.iter().map(|(t, d)| (t, d.as_slice())).collect();
            all.extend_from_slice(extra);
            dxbc(&all)
        };
        let form = |bytes: &[u8]| Shader::parse(bytes).unwrap().form();
        assert_eq!(form(&original), Form::Native);
        let both = with(&[(b"ACCC", &accc)]);
        let shader = Shader::parse(&both).unwrap();
        assert_eq!(shader.form(), Form::NativeAndAco);
        assert_eq!(shader.native.len(), 2);
        assert_eq!(shader.native[0].code, case.native().code, "the original backend's program first");
        assert_eq!(form(&with(&[(b"ACGS", &[0; 16])])), Form::NativeAndAco);
        assert_eq!(form(&dxbc(&[(b"ACCC", &accc)])), Form::Aco);
        assert_eq!(form(&dxbc(&[(b"ACGS", &[0; 16])])), Form::Aco);
        assert!(Shader::parse(&dxbc(&[(b"ACGS", &[0; 16])])).unwrap().native.is_empty(), "ACGS isn't read");
    }

    #[test]
    fn aco_compute_programs_read() {
        let mut uav = [0u8; 32];
        uav[0] = 0x41;
        uav[4] = 3;
        uav[5] = 3;
        uav[12] = 1;
        uav[20] = 8;
        uav[22] = 2;
        let mut hash = [0u8; 32];
        hash[0] = 0x43;
        let p = fspx(&fspx_part(2, &[uav, hash, uav])).unwrap();
        assert_eq!((p.stage, p.wave, p.vgprs), (HwStage::Cs, Wave::W32, 32));
        assert_eq!(p.used.len(), 1, "records end at the hash");
        assert_eq!(
            p.layout,
            [RootParam { root: RootType::Table, table_offset_dwords: 0, sgprs: 1, base_register: 1, user_data: 0, slot: 2 }]
        );
        let StageIo::Cs(io) = p.io else { panic!("compute io") };
        assert_eq!(io.threads, [8, 8, 1]);
        assert_eq!(fspx(&fspx_part(3, &[])).unwrap_err(), Error::Malformed("FSPX code size disagrees with its metadata"));
        let mut junk = [0u8; 32];
        junk[0] = 0x55;
        assert!(fspx(&fspx_part(2, &[junk])).is_err());
        let part = fspx_part(2, &[uav]);
        for len in 0..part.len() {
            assert!(fspx(&part[..len]).is_err(), "{len}");
        }
    }

    /// A root-constants parameter's SGPRs run to the next parameter's user data or the last user SGPR, whatever its
    /// record's descriptor dwords say.
    #[test]
    fn aco_root_constants_take_the_user_sgprs_up_to_the_next_parameter() {
        let record = |root: u8, dwords: u8, user_data: u8, slot: u8| {
            let mut r = [0u8; 32];
            r[0] = 0x41;
            r[4] = 1;
            r[5] = root;
            r[20] = dwords;
            r[21] = user_data;
            r[22] = slot;
            r
        };
        let p = fspx(&fspx_part_with(2, &[record(3, 8, 0, 0), record(0, 4, 1, 1), record(0, 4, 5, 2)], 6)).unwrap();
        let sgprs: Vec<(u8, u32)> = p.layout.iter().map(|r| (r.user_data, r.sgprs)).collect();
        assert_eq!(sgprs, [(0, 1), (1, 4), (5, 1)]);
    }
}
