//! Graphics pipelines in plain Rust: what a title's description or pipeline-state stream asks for, read into one form
//! that `pipeline.rs` builds on the host. Both have the PC's layouts, the stream with the console's subobject numbering
//! (`compute::subobject`); a value only the console has, which the host can't express, is refused by name.

use super::com::{E_INVALIDARG, E_NOTIMPL};
use xsemu_shader::container::HwStage;

use super::compute::{Refused, subobject};

/// A shader's bytecode as the title passes it: its address and size, 0 for none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bytecode {
    pub at: u64,
    pub bytes: u64,
}

/// `D3D12_RENDER_TARGET_BLEND_DESC`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TargetBlend {
    pub enable: u32,
    pub logic_enable: u32,
    pub src: u32,
    pub dst: u32,
    pub op: u32,
    pub src_alpha: u32,
    pub dst_alpha: u32,
    pub op_alpha: u32,
    pub logic_op: u32,
    pub write_mask: u8,
    pub _pad: [u8; 3],
}

/// `D3D12_BLEND_DESC`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Blend {
    pub alpha_to_coverage: u32,
    pub independent: u32,
    pub targets: [TargetBlend; 8],
}

/// `D3D12_RASTERIZER_DESC`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rasterizer {
    pub fill: u32,
    pub cull: u32,
    pub front_ccw: u32,
    pub depth_bias: i32,
    pub depth_bias_clamp: f32,
    pub slope_scaled_depth_bias: f32,
    pub depth_clip: u32,
    pub multisample: u32,
    pub antialiased_lines: u32,
    pub forced_sample_count: u32,
    pub conservative: u32,
}

/// One face of `D3D12_DEPTH_STENCIL_DESC2`, `D3D12_DEPTH_STENCILOP_DESC1`: the older descriptions' faces with
/// their desc's two masks.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Face {
    pub fail: u32,
    pub depth_fail: u32,
    pub pass: u32,
    pub func: u32,
    pub read_mask: u8,
    pub write_mask: u8,
    pub _pad: [u8; 2],
}

/// `D3D12_DEPTH_STENCIL_DESC2`, which every older depth-stencil description is a case of.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DepthStencil {
    pub depth_enable: u32,
    pub depth_write_mask: u32,
    pub depth_func: u32,
    pub stencil_enable: u32,
    pub front: Face,
    pub back: Face,
    pub depth_bounds: u32,
}

/// A graphics pipeline as the title describes it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Graphics {
    /// The console root signature's pointer, 0 for none.
    pub root_signature: u64,
    pub vs: Bytecode,
    pub ps: Bytecode,
    pub ds: Bytecode,
    pub hs: Bytecode,
    pub gs: Bytecode,
    pub amplification: Bytecode,
    pub mesh: Bytecode,
    /// Stream output declarations: their number.
    pub stream_output_entries: u32,
    pub blend: Blend,
    pub sample_mask: u32,
    pub rasterizer: Rasterizer,
    pub depth_stencil: DepthStencil,
    /// `D3D12_INPUT_ELEMENT_DESC`s: their address and number.
    pub input_layout: (u64, u32),
    pub strip_cut: u32,
    pub topology: u32,
    pub targets: u32,
    pub target_formats: [u32; 8],
    pub depth_format: u32,
    /// `DXGI_SAMPLE_DESC`: count and quality.
    pub samples: [u32; 2],
    /// View instances asked for, 0 for none.
    pub view_instances: u32,
    /// The pipeline's flags, the console's included.
    pub flags: u32,
}

/// The console's primitive topology types the PC doesn't have, rectangles and quads: [`Expanded`].
const TOPOLOGY_RECT: u32 = 0x13;
const TOPOLOGY_QUAD: u32 = 0x20;
const TOPOLOGY_LINE: u32 = 2;
const TOPOLOGY_TRIANGLE: u32 = 3;

/// The topology type a mesh program of `topology` (`MeshIo::topology`: 1 lines, 2 triangles) draws. A mesh pipeline
/// names it: D3D12 takes one without, but then turns down every compiled form of it it gave back (`CachedPSO`).
pub fn mesh_topology_type(topology: u8) -> u32 {
    if topology == 1 { TOPOLOGY_LINE } else { TOPOLOGY_TRIANGLE }
}

/// The console's primitives the host draws through a geometry shader: a rectangle list as a triangle list, each
/// rectangle's fourth corner added; a quad list as a line list with adjacency, four vertices a primitive, indexed or
/// not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Expanded {
    #[default]
    None,
    Rectangles,
    Quads,
}

impl Expanded {
    /// The host's primitive topology type for the pipeline.
    fn topology_type(self) -> Option<u32> {
        match self {
            Expanded::None => None,
            Expanded::Rectangles => Some(TOPOLOGY_TRIANGLE),
            Expanded::Quads => Some(TOPOLOGY_LINE),
        }
    }

    /// The host's `D3D_PRIMITIVE_TOPOLOGY` for its draws, whatever the title set: none keeps the title's.
    pub fn draw_topology(self) -> Option<i32> {
        match self {
            Expanded::None => None,
            Expanded::Rectangles => Some(4),
            Expanded::Quads => Some(10),
        }
    }
}

/// The PC's last stencil operation, `DECR`; the console's `ONE` to `XNOR` follow it.
const LAST_PC_STENCIL_OP: u32 = 8;

fn refuse<T>(hr: i32, why: impl Into<String>) -> Result<T, Refused> {
    Err(Refused { hr, why: why.into() })
}

/// A plain value of the PC's layout at `at` in `bytes`, any bit pattern valid.
fn value<T: Copy + Default>(bytes: &[u8], at: usize) -> Option<T> {
    let b = bytes.get(at..at + size_of::<T>())?;
    let mut v = T::default();
    // SAFETY: `b` holds size_of::<T>() bytes and every T this module reads is plain integers and floats.
    unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), (&raw mut v).cast::<u8>(), b.len()) };
    Some(v)
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    value(bytes, at)
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    value(bytes, at)
}

fn bytecode_at(bytes: &[u8], at: usize) -> Option<Bytecode> {
    Some(Bytecode { at: u64_at(bytes, at)?, bytes: u64_at(bytes, at + 8)? })
}

/// `D3D12_GRAPHICS_PIPELINE_STATE_DESC`'s size and its fields' offsets.
pub const DESC_BYTES: usize = 656;
mod at {
    pub const SHADERS: usize = 8;
    pub const STREAM_OUTPUT_ENTRIES: usize = 96;
    pub const BLEND: usize = 120;
    pub const SAMPLE_MASK: usize = 448;
    pub const RASTERIZER: usize = 452;
    pub const DEPTH_STENCIL: usize = 496;
    pub const INPUT_LAYOUT: usize = 552;
    pub const STRIP_CUT: usize = 568;
    pub const TOPOLOGY: usize = 572;
    pub const TARGETS: usize = 576;
    pub const TARGET_FORMATS: usize = 580;
    pub const DEPTH_FORMAT: usize = 612;
    pub const SAMPLES: usize = 616;
    pub const FLAGS: usize = 648;
}

/// The PC's layouts, which the console shares, are what this module reads.
#[cfg(windows)]
const _: () = {
    use std::mem::offset_of;
    use windows::Win32::Graphics::Direct3D12::*;
    type D = D3D12_GRAPHICS_PIPELINE_STATE_DESC;
    assert!(size_of::<D>() == DESC_BYTES);
    assert!(offset_of!(D, VS) == at::SHADERS && offset_of!(D, StreamOutput) + 8 == at::STREAM_OUTPUT_ENTRIES);
    assert!(offset_of!(D, BlendState) == at::BLEND && offset_of!(D, SampleMask) == at::SAMPLE_MASK);
    assert!(offset_of!(D, RasterizerState) == at::RASTERIZER && offset_of!(D, DepthStencilState) == at::DEPTH_STENCIL);
    assert!(offset_of!(D, InputLayout) == at::INPUT_LAYOUT && offset_of!(D, IBStripCutValue) == at::STRIP_CUT);
    assert!(offset_of!(D, PrimitiveTopologyType) == at::TOPOLOGY && offset_of!(D, NumRenderTargets) == at::TARGETS);
    assert!(offset_of!(D, RTVFormats) == at::TARGET_FORMATS && offset_of!(D, DSVFormat) == at::DEPTH_FORMAT);
    assert!(offset_of!(D, SampleDesc) == at::SAMPLES && offset_of!(D, Flags) == at::FLAGS);
    assert!(size_of::<D3D12_BLEND_DESC>() == size_of::<Blend>() && size_of::<D3D12_RASTERIZER_DESC>() == size_of::<Rasterizer>());
    assert!(size_of::<D3D12_RASTERIZER_DESC1>() == 44 && size_of::<D3D12_RASTERIZER_DESC2>() == 40);
    assert!(size_of::<D3D12_DEPTH_STENCIL_DESC>() == 52 && size_of::<D3D12_DEPTH_STENCIL_DESC1>() == 56);
    assert!(size_of::<D3D12_DEPTH_STENCIL_DESC2>() == size_of::<DepthStencil>());
    assert!(size_of::<D3D12_STREAM_OUTPUT_DESC>() == 32 && size_of::<D3D12_RT_FORMAT_ARRAY>() == 36);
    assert!(size_of::<D3D12_VIEW_INSTANCING_DESC>() == 24 && size_of::<D3D12_INPUT_LAYOUT_DESC>() == 16);
};

/// `D3D12_DEPTH_STENCIL_DESC`'s two masks applied to both faces, from its 52 bytes at `at` (and the depth bounds
/// test after them for `D3D12_DEPTH_STENCIL_DESC1`).
fn depth_stencil(bytes: &[u8], at: usize, bounds: bool) -> Option<DepthStencil> {
    let face = |f: usize, read_mask, write_mask| -> Option<Face> {
        let w = |k: usize| u32_at(bytes, at + f + 4 * k);
        Some(Face { fail: w(0)?, depth_fail: w(1)?, pass: w(2)?, func: w(3)?, read_mask, write_mask, _pad: [0; 2] })
    };
    let (read, write) = (*bytes.get(at + 16)?, *bytes.get(at + 17)?);
    Some(DepthStencil {
        depth_enable: u32_at(bytes, at)?,
        depth_write_mask: u32_at(bytes, at + 4)?,
        depth_func: u32_at(bytes, at + 8)?,
        stencil_enable: u32_at(bytes, at + 12)?,
        front: face(20, read, write)?,
        back: face(36, read, write)?,
        depth_bounds: if bounds { u32_at(bytes, at + 52)? } else { 0 },
    })
}

/// A `D3D12_RASTERIZER_DESC1` or `2` at `at` (`DESC1` the PC's fields with a float depth bias, `DESC2` with a line
/// rasterization mode for the multisample and antialiased-line switches and no forced sample count's neighbour moved),
/// as a `D3D12_RASTERIZER_DESC`: the bias rounded to whole steps of the depth format's resolution, and both quadrilateral
/// line modes the multisample switch (its 1.4-pixel lines).
fn rasterizer_float(bytes: &[u8], at: usize, line_mode: bool) -> Option<Rasterizer> {
    let w = |k: usize| u32_at(bytes, at + 4 * k);
    let f = |k: usize| Some(f32::from_bits(w(k)?));
    let (multisample, antialiased_lines, rest) = match line_mode {
        false => (w(7)?, w(8)?, 9),
        true => match w(7)? {
            1 => (0, 1, 8),
            2 | 3 => (1, 0, 8),
            _ => (0, 0, 8),
        },
    };
    Some(Rasterizer {
        fill: w(0)?,
        cull: w(1)?,
        front_ccw: w(2)?,
        depth_bias: f(3)?.round() as i32,
        depth_bias_clamp: f(4)?,
        slope_scaled_depth_bias: f(5)?,
        depth_clip: w(6)?,
        multisample,
        antialiased_lines,
        forced_sample_count: w(rest)?,
        conservative: w(rest + 1)?,
    })
}

/// Reads a `D3D12_GRAPHICS_PIPELINE_STATE_DESC`, checked.
pub fn desc(d: &[u8]) -> Result<Graphics, Refused> {
    let read = || -> Option<Graphics> {
        let shader = |k: usize| bytecode_at(d, at::SHADERS + 16 * k);
        let mut target_formats = [0; 8];
        for (k, f) in target_formats.iter_mut().enumerate() {
            *f = u32_at(d, at::TARGET_FORMATS + 4 * k)?;
        }
        Some(Graphics {
            root_signature: u64_at(d, 0)?,
            vs: shader(0)?,
            ps: shader(1)?,
            ds: shader(2)?,
            hs: shader(3)?,
            gs: shader(4)?,
            stream_output_entries: u32_at(d, at::STREAM_OUTPUT_ENTRIES)?,
            blend: value(d, at::BLEND)?,
            sample_mask: u32_at(d, at::SAMPLE_MASK)?,
            rasterizer: value(d, at::RASTERIZER)?,
            depth_stencil: depth_stencil(d, at::DEPTH_STENCIL, false)?,
            input_layout: (u64_at(d, at::INPUT_LAYOUT)?, u32_at(d, at::INPUT_LAYOUT + 8)?),
            strip_cut: u32_at(d, at::STRIP_CUT)?,
            topology: u32_at(d, at::TOPOLOGY)?,
            targets: u32_at(d, at::TARGETS)?,
            target_formats,
            depth_format: u32_at(d, at::DEPTH_FORMAT)?,
            samples: [u32_at(d, at::SAMPLES)?, u32_at(d, at::SAMPLES + 4)?],
            flags: u32_at(d, at::FLAGS)?,
            ..Graphics::default()
        })
    };
    let Some(g) = read() else { return refuse(E_INVALIDARG, format!("the description is shorter than {DESC_BYTES} bytes")) };
    check(g)
}

/// A subobject's value: its size and alignment in the stream, or `None` for a type whose layout isn't known.
fn shape(kind: u32) -> Option<(usize, usize)> {
    use subobject::*;
    Some(match kind {
        ROOT_SIGNATURE => (8, 8),
        VS | PS | DS | HS | GS | CS | AS | MS => (16, 8),
        STREAM_OUTPUT => (32, 8),
        BLEND => (328, 4),
        SAMPLE_MASK | IB_STRIP_CUT_VALUE | PRIMITIVE_TOPOLOGY | DEPTH_STENCIL_FORMAT | NODE_MASK | FLAGS => (4, 4),
        RASTERIZER | RASTERIZER1 => (44, 4),
        RASTERIZER2 => (40, 4),
        DEPTH_STENCIL => (52, 4),
        DEPTH_STENCIL1 => (56, 4),
        DEPTH_STENCIL2 => (60, 4),
        INPUT_LAYOUT | CACHED_PSO => (16, 8),
        RENDER_TARGET_FORMATS => (36, 4),
        SAMPLE_DESC => (8, 4),
        VIEW_INSTANCING => (24, 8),
        PIXEL_SHADER_OPTIONS => (32, 4),
        DEPTH_STENCIL_OPTIONS => (24, 4),
        GRAPHICS_SHADER_LIMITS => (60, 4),
        TESSELLATION_PARAMETERS => (12, 4),
        COMPUTE_SHADER_LIMITS => (24, 4),
        _ => return None,
    })
}

/// A pipeline-state stream's subobjects in order, each its type and value, without allocating. Each is its type, then
/// its value at the value's alignment, the whole padded to 8 bytes. A type whose layout isn't known ends the stream with
/// `E_INVALIDARG`.
pub fn subobjects(stream: &[u8]) -> impl Iterator<Item = Result<(u32, &[u8]), Refused>> {
    let mut at = 0;
    std::iter::from_fn(move || {
        if at >= stream.len() {
            return None;
        }
        let next = (|| {
            let Some(kind) = u32_at(stream, at) else { return refuse(E_INVALIDARG, "the stream ends inside a subobject") };
            let Some((size, align)) = shape(kind) else {
                return refuse(E_INVALIDARG, format!("unknown stream subobject {kind:#x}"));
            };
            let start = (at + 4).next_multiple_of(align);
            let Some(v) = stream.get(start..start + size) else {
                return refuse(E_INVALIDARG, format!("the stream ends inside subobject {kind:#x}"));
            };
            at = (start + size).next_multiple_of(8);
            Ok((kind, v))
        })();
        if next.is_err() {
            at = stream.len();
        }
        Some(next)
    })
}

/// Reads a graphics pipeline-state stream, checked. Subobjects the stream doesn't hold keep the PC's defaults: no
/// blending, writes of every channel, every sample, solid back-face culling with depth clip, depth testing with
/// `LESS`, stencil off, triangles, one sample.
pub fn stream(stream: &[u8]) -> Result<Graphics, Refused> {
    use subobject::*;
    let mut g = Graphics { sample_mask: u32::MAX, samples: [1, 0], topology: 3, ..Graphics::default() };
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
    g.rasterizer = Rasterizer { fill: 3, cull: 3, depth_clip: 1, ..Rasterizer::default() };
    let face = Face { fail: 1, depth_fail: 1, pass: 1, func: 8, read_mask: 0xFF, write_mask: 0xFF, _pad: [0; 2] };
    g.depth_stencil =
        DepthStencil { depth_enable: 1, depth_write_mask: 1, depth_func: 2, front: face, back: face, ..DepthStencil::default() };
    let (mut ds_options, mut ps_options) = (None, None);
    for sub in subobjects(stream) {
        let (kind, v) = sub?;
        let w = |k: usize| u32_at(v, 4 * k).expect("in the subobject");
        let shader = || bytecode_at(v, 0).expect("in the subobject");
        match kind {
            ROOT_SIGNATURE => g.root_signature = u64_at(v, 0).expect("in the subobject"),
            VS => g.vs = shader(),
            PS => g.ps = shader(),
            DS => g.ds = shader(),
            HS => g.hs = shader(),
            GS => g.gs = shader(),
            AS => g.amplification = shader(),
            MS => g.mesh = shader(),
            CS => return refuse(E_INVALIDARG, "a compute shader in a graphics stream"),
            STREAM_OUTPUT => g.stream_output_entries = w(2),
            BLEND => g.blend = value(v, 0).expect("in the subobject"),
            SAMPLE_MASK => g.sample_mask = w(0),
            RASTERIZER => g.rasterizer = value(v, 0).expect("in the subobject"),
            RASTERIZER1 => g.rasterizer = rasterizer_float(v, 0, false).expect("in the subobject"),
            RASTERIZER2 => g.rasterizer = rasterizer_float(v, 0, true).expect("in the subobject"),
            DEPTH_STENCIL => g.depth_stencil = depth_stencil(v, 0, false).expect("in the subobject"),
            DEPTH_STENCIL1 => g.depth_stencil = depth_stencil(v, 0, true).expect("in the subobject"),
            DEPTH_STENCIL2 => g.depth_stencil = value(v, 0).expect("in the subobject"),
            INPUT_LAYOUT => g.input_layout = (u64_at(v, 0).expect("in the subobject"), w(2)),
            IB_STRIP_CUT_VALUE => g.strip_cut = w(0),
            PRIMITIVE_TOPOLOGY => g.topology = w(0),
            RENDER_TARGET_FORMATS => {
                g.target_formats = std::array::from_fn(w);
                g.targets = w(8);
            }
            DEPTH_STENCIL_FORMAT => g.depth_format = w(0),
            SAMPLE_DESC => g.samples = [w(0), w(1)],
            FLAGS => g.flags = w(0),
            VIEW_INSTANCING => g.view_instances = w(0),
            DEPTH_STENCIL_OPTIONS => ds_options = Some(&v[..DEPTH_STENCIL_OPTIONS_BYTES]),
            PIXEL_SHADER_OPTIONS => ps_options = Some(std::array::from_fn(w)),
            _ => {}
        }
    }
    if let Some(o) = ds_options {
        depth_stencil_options(&mut g, o)?;
    }
    if let Some(o) = ps_options {
        pixel_shader_options(&g, o)?;
    }
    check(g)
}

/// The kinds of `CreateDerivedGraphicsPipelineStateX` change record, each a `u32` and the state it replaces: a
/// `D3D12_DEPTH_STENCIL_DESC`, a `D3D12_RASTERIZER_DESC`, a `D3D12_BLEND_DESC`, a sample mask, the console's pixel
/// shader options (eight `u32` choices), its depth-stencil options, its shader limits (waves and units per stage) and its
/// tessellation parameters.
pub const CHANGE_DEPTH_STENCIL: u32 = 0;
pub const CHANGE_RASTERIZER: u32 = 1;
pub const CHANGE_BLEND: u32 = 2;
pub const CHANGE_SAMPLE_MASK: u32 = 3;
pub const CHANGE_PIXEL_SHADER_OPTIONS: u32 = 4;
pub const CHANGE_DEPTH_STENCIL_OPTIONS: u32 = 5;
pub const CHANGE_SHADER_LIMITS: u32 = 6;
pub const CHANGE_TESSELLATION: u32 = 7;
/// The bytes from one change record to the next in an array of them: the kind, then room for the largest state, a
/// blend description.
pub const CHANGE_STRIDE: usize = 4 + size_of::<Blend>();

/// `g` with `CreateDerivedGraphicsPipelineStateX`'s change records applied, checked once as [`check`] does. `records`
/// holds them one after another, each [`CHANGE_STRIDE`] bytes (the last may be its kind's own length). Each kind
/// replaces one block of state, so the last record of a kind wins and the order of different kinds doesn't matter:
/// they are applied depth-stencil first, then its options, then the rest. A new depth-stencil state keeps `g`'s depth
/// bounds test, which its description doesn't hold. The depth-stencil options give the back face its own stencil
/// masks, or the front face's state with `BackFaceDisable`, and turn the depth bounds test off with
/// `DepthBoundsDisable`; their colour writes on depth fail or pass, and stencil reference values while the stencil test
/// is on, the host has no form for and are refused by name. The pixel shader options are refused by name where they
/// change what is drawn (shading per sample or per pixel under multisampling against the program's own choice, depth
/// forced before the program, which the host can only ask for in the program, a program's side effects skipped on a
/// failed or no-op test) and ignored where they tune or promise (Z order, kill, conservative depth, out-of-order
/// rasterization); the shader limits and tessellation
/// parameters schedule work and are ignored. A kind the Core doesn't know, or a record too short for its kind, is
/// refused by name.
pub fn derive(g: Graphics, records: &[u8]) -> Result<Graphics, Refused> {
    let mut last: [Option<&[u8]>; 8] = [None; 8];
    for record in records.chunks(CHANGE_STRIDE) {
        let Some(kind) = u32_at(record, 0) else {
            return refuse(E_INVALIDARG, "a change record with no kind");
        };
        let slot = last.get_mut(kind as usize).ok_or_else(|| Refused { hr: E_NOTIMPL, why: format!("a change record of kind {kind}") })?;
        *slot = Some(record);
    }
    let short =
        |kind: u32, record: &[u8]| Refused { hr: E_INVALIDARG, why: format!("a change record of kind {kind} in {} bytes", record.len()) };
    let mut g = g;
    if let Some(r) = last[CHANGE_DEPTH_STENCIL as usize] {
        let ds = depth_stencil(r, 4, false).ok_or_else(|| short(CHANGE_DEPTH_STENCIL, r))?;
        g.depth_stencil = DepthStencil { depth_bounds: g.depth_stencil.depth_bounds, ..ds };
    }
    if let Some(r) = last[CHANGE_DEPTH_STENCIL_OPTIONS as usize] {
        depth_stencil_options(&mut g, r.get(4..4 + DEPTH_STENCIL_OPTIONS_BYTES).ok_or_else(|| short(CHANGE_DEPTH_STENCIL_OPTIONS, r))?)?;
    }
    if let Some(r) = last[CHANGE_RASTERIZER as usize] {
        g.rasterizer = value(r, 4).ok_or_else(|| short(CHANGE_RASTERIZER, r))?;
    }
    if let Some(r) = last[CHANGE_BLEND as usize] {
        g.blend = value(r, 4).ok_or_else(|| short(CHANGE_BLEND, r))?;
    }
    if let Some(r) = last[CHANGE_SAMPLE_MASK as usize] {
        g.sample_mask = u32_at(r, 4).ok_or_else(|| short(CHANGE_SAMPLE_MASK, r))?;
    }
    if let Some(r) = last[CHANGE_PIXEL_SHADER_OPTIONS as usize] {
        pixel_shader_options(&g, value(r, 4).ok_or_else(|| short(CHANGE_PIXEL_SHADER_OPTIONS, r))?)?;
    }
    check(g)
}

/// A pixel shader option's values past the default (0).
const PS_OPTION_ENABLE: u32 = 1;
const PS_OPTION_DISABLE: u32 = 2;

/// The bytes of the console's depth-stencil options: four `BOOL`s (back face disable, depth bounds disable, colour
/// writes on depth fail, none on depth pass), then the back face's stencil read and write masks and the stencil test and
/// operation reference values, front and back, a byte each.
const DEPTH_STENCIL_OPTIONS_BYTES: usize = 22;

/// `g` with the console's depth-stencil options `o` applied ([`derive`] says how).
fn depth_stencil_options(g: &mut Graphics, o: &[u8]) -> Result<(), Refused> {
    let flag = |k: usize| o[4 * k..4 * k + 4] != [0; 4];
    if flag(2) || flag(3) {
        return refuse(E_NOTIMPL, "depth-stencil options with colour writes on a failed depth test or none on a passed one");
    }
    let ds = &mut g.depth_stencil;
    if ds.stencil_enable != 0 && o[18..22] != [0; 4] {
        return refuse(E_NOTIMPL, format!("depth-stencil options with the stencil reference values {:?}", &o[18..22]));
    }
    if flag(0) {
        ds.back = ds.front;
    } else {
        (ds.back.read_mask, ds.back.write_mask) = (o[16], o[17]);
    }
    if flag(1) {
        ds.depth_bounds = 0;
    }
    Ok(())
}

/// Whether the host can draw `g` with the console's pixel shader options `o` ([`derive`] says which it refuses).
fn pixel_shader_options(g: &Graphics, o: [u32; 8]) -> Result<(), Refused> {
    let [per_sample, _z_order, _kill, hier_fail, noop, depth_before, _conservative, _out_of_order] = o;
    if per_sample != 0 && g.samples[0] > 1 {
        return refuse(E_NOTIMPL, format!("pixel shader options that force shading per sample or per pixel ({per_sample})"));
    }
    if depth_before == PS_OPTION_ENABLE {
        return refuse(E_NOTIMPL, "pixel shader options that test depth before the pixel program");
    }
    if hier_fail == PS_OPTION_DISABLE || noop == PS_OPTION_DISABLE {
        return refuse(E_NOTIMPL, "pixel shader options that skip the pixel program on a failed or no-op test");
    }
    Ok(())
}

/// `g`, or the reason the host can't build it: a value only the console has, or stages that don't make a pipeline.
pub fn check(g: Graphics) -> Result<Graphics, Refused> {
    let ds = &g.depth_stencil;
    if ds.stencil_enable != 0 {
        for (side, f) in [("front", &ds.front), ("back", &ds.back)] {
            if let Some(op) = [f.fail, f.depth_fail, f.pass].into_iter().find(|&op| op > LAST_PC_STENCIL_OP) {
                return refuse(E_NOTIMPL, format!("the console's stencil operation {op:#x} on the {side} face"));
            }
        }
    }
    if g.targets > 8 {
        return refuse(E_INVALIDARG, format!("{} render targets", g.targets));
    }
    let mesh = g.mesh.at != 0;
    if mesh && [g.vs, g.ds, g.hs, g.gs].iter().any(|s| s.at != 0) {
        return refuse(E_INVALIDARG, "a mesh shader beside vertex-pipeline stages");
    }
    if !mesh && g.vs.at == 0 {
        return refuse(E_INVALIDARG, "no vertex or mesh shader");
    }
    if !mesh && g.amplification.at != 0 {
        return refuse(E_INVALIDARG, "an amplification shader without a mesh shader");
    }
    Ok(g)
}

/// The graphics stages the Core builds, each with the root parameter of the host's graphics root signature that holds
/// its `b0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Pixel,
    Mesh,
    Amplification,
}

impl Stage {
    pub const ALL: [Stage; 4] = [Stage::Vertex, Stage::Pixel, Stage::Mesh, Stage::Amplification];

    pub fn name(self) -> &'static str {
        match self {
            Stage::Vertex => "vertex",
            Stage::Pixel => "pixel",
            Stage::Mesh => "mesh",
            Stage::Amplification => "amplification",
        }
    }

    /// The hardware stages a container for this stage holds its program as, in the order the Core looks for them: a
    /// vertex program may be compiled as a primitive shader (NGG), which runs as the merged GS stage.
    pub fn hardware(self) -> &'static [HwStage] {
        match self {
            Stage::Vertex => &[HwStage::Vs, HwStage::Gs],
            Stage::Pixel => &[HwStage::Ps],
            Stage::Mesh => &[HwStage::Ms],
            Stage::Amplification => &[HwStage::Cs],
        }
    }

    /// The host stream subobject that carries this stage's DXIL (the PC's numbering).
    fn host_subobject(self) -> u32 {
        match self {
            Stage::Vertex => 1,
            Stage::Pixel => 2,
            Stage::Amplification => 0x18,
            Stage::Mesh => 0x19,
        }
    }
}

impl Graphics {
    /// The stages it has, with their bytecode.
    pub fn stages(&self) -> Vec<(Stage, Bytecode)> {
        let of = |s| match s {
            Stage::Vertex => self.vs,
            Stage::Pixel => self.ps,
            Stage::Mesh => self.mesh,
            Stage::Amplification => self.amplification,
        };
        Stage::ALL.into_iter().map(|s| (s, of(s))).filter(|(_, b)| b.at != 0).collect()
    }

    /// Which of the console's primitives the host draws through a geometry shader for the pipeline, if any.
    pub fn expanded(&self) -> Expanded {
        match self.topology {
            TOPOLOGY_RECT => Expanded::Rectangles,
            TOPOLOGY_QUAD => Expanded::Quads,
            _ => Expanded::None,
        }
    }

    /// Why the Core can't build it yet, a valid pipeline the host could make: tessellation, geometry shaders, stream
    /// output and view instancing.
    pub fn unbuilt(&self) -> Option<&'static str> {
        if [self.hs, self.ds].iter().any(|s| s.at != 0) {
            Some("tessellation stages")
        } else if self.gs.at != 0 {
            Some("a geometry shader")
        } else if self.stream_output_entries != 0 {
            Some("stream output")
        } else if self.view_instances != 0 {
            Some("view instancing")
        } else {
            None
        }
    }
}

/// `g`'s blending with the alpha of each target stored in a wider format than its own (`dxgi::rendered_as`) whose
/// own format has no alpha left unwritten: it reads as 1 from the clear the Core gives those targets.
fn host_blend(g: &Graphics) -> Blend {
    let stored = |k: usize| crate::formats::dxgi::stored_without_alpha(g.target_formats[k]);
    let mut b = g.blend;
    if !(0..8).any(stored) {
        return b;
    }
    if b.independent == 0 {
        b.targets = [b.targets[0]; 8];
        b.independent = 1;
    }
    for (k, t) in b.targets.iter_mut().enumerate() {
        if stored(k) {
            t.write_mask &= !8;
        }
    }
    b
}

/// The host's pipeline-state stream for `g` with the root signature `root` and each stage's translated DXIL (address
/// and size), as 8-byte words so the stream is aligned. It has no input layout, since translated vertex programs fetch
/// their own vertices, and no topology or strip cut for a mesh pipeline. Its depth-stencil state is
/// `D3D12_DEPTH_STENCIL_DESC1` when both faces share their masks, which every host takes, else `DESC2`. A target
/// format the host doesn't render to is the one its textures are stored in (`dxgi::rendered_as`), and a depth format
/// the host lacks the one its depth textures are (`dxgi::host_depth`).
pub fn host_stream(g: &Graphics, root: u64, shaders: &[(Stage, u64, u64)], geometry: Option<(u64, u64)>) -> Vec<u64> {
    fn push(s: &mut Vec<u8>, kind: u32, align: usize, value: &[u8]) {
        s.extend_from_slice(&kind.to_le_bytes());
        s.resize(s.len().next_multiple_of(align), 0);
        s.extend_from_slice(value);
        s.resize(s.len().next_multiple_of(8), 0);
    }
    fn raw<T: Copy>(v: &T) -> &[u8] {
        // SAFETY: a plain value's bytes, for its size.
        unsafe { std::slice::from_raw_parts((v as *const T).cast::<u8>(), size_of::<T>()) }
    }
    let words = |w: &[u32]| w.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>();
    let mut s = Vec::new();
    push(&mut s, 0, 8, &root.to_le_bytes());
    for &(stage, at, bytes) in shaders {
        push(&mut s, stage.host_subobject(), 8, &[at.to_le_bytes(), bytes.to_le_bytes()].concat());
    }
    if let Some((at, bytes)) = geometry {
        push(&mut s, subobject::GS, 8, &[at.to_le_bytes(), bytes.to_le_bytes()].concat());
    }
    push(&mut s, 8, 4, raw(&host_blend(g)));
    push(&mut s, 9, 4, &g.sample_mask.to_le_bytes());
    push(&mut s, 10, 4, raw(&g.rasterizer));
    let ds = &g.depth_stencil;
    let (f, b) = (&ds.front, &ds.back);
    if (f.read_mask, f.write_mask) == (b.read_mask, b.write_mask) {
        let masks = u32::from(f.read_mask) | u32::from(f.write_mask) << 8;
        let head = [ds.depth_enable, ds.depth_write_mask, ds.depth_func, ds.stencil_enable, masks];
        let faces = [f.fail, f.depth_fail, f.pass, f.func, b.fail, b.depth_fail, b.pass, b.func, ds.depth_bounds];
        push(&mut s, 21, 4, &words(&[&head[..], &faces[..]].concat()));
    } else {
        push(&mut s, 0x1a, 4, raw(ds));
    }
    if g.mesh.at == 0 {
        push(&mut s, 13, 4, &g.strip_cut.to_le_bytes());
    }
    let topology = g.expanded().topology_type().unwrap_or(g.topology);
    push(&mut s, 14, 4, &topology.to_le_bytes());
    let stored = |f: u32| crate::formats::dxgi::rendered_as(f).unwrap_or(f);
    let formats: Vec<u32> = g.target_formats.iter().map(|&f| stored(f)).chain([g.targets]).collect();
    push(&mut s, 15, 4, &words(&formats));
    push(&mut s, 16, 4, &crate::formats::dxgi::host_depth(g.depth_format).to_le_bytes());
    push(&mut s, 17, 4, &words(&g.samples));
    s.chunks(8).map(|c| u64::from_le_bytes(c.try_into().expect("8-byte padded"))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const _: () = assert!(size_of::<Blend>() == 328 && size_of::<Rasterizer>() == 44 && size_of::<DepthStencil>() == 60);

    fn put(d: &mut [u8], at: usize, words: &[u32]) {
        for (k, w) in words.iter().enumerate() {
            d[at + 4 * k..at + 4 * k + 4].copy_from_slice(&w.to_le_bytes());
        }
    }

    /// A description of a vertex and a pixel shader, one target, a depth buffer with stencil, blending on target 0.
    fn described() -> Vec<u8> {
        let mut d = vec![0u8; DESC_BYTES];
        put(&mut d, 0, &[0x1000, 0]);
        put(&mut d, at::SHADERS, &[0x2000, 0, 64, 0, 0x3000, 0, 32, 0]);
        put(&mut d, at::BLEND, &[1, 0, 1, 0, 5, 6, 1, 2, 1, 1, 4, 0xF]);
        put(&mut d, at::SAMPLE_MASK, &[u32::MAX, 3, 3, 1, (-4i32) as u32, 0.5f32.to_bits(), 2.0f32.to_bits(), 1, 0, 0, 0, 0]);
        put(&mut d, at::DEPTH_STENCIL, &[1, 1, 4, 1, 0x0F_F0, 1, 3, 3, 8, 2, 1, 1, 7]);
        put(&mut d, at::INPUT_LAYOUT, &[0x4000, 0, 2, 0, 0, 3, 1, 28]);
        put(&mut d, at::DEPTH_FORMAT, &[45, 4, 0]);
        put(&mut d, at::FLAGS, &[0x10_0000]);
        d
    }

    #[test]
    fn a_derived_pipeline_takes_its_change_records_blend_state() {
        let g = Graphics { vs: Bytecode { at: 1, bytes: 4 }, targets: 1, ..Graphics::default() };
        let head = [2u32, 0, 0, 1, 0, 5, 2, 1, 1, 2, 1, 4, 0xF];
        let mut record: Vec<u8> = head.iter().flat_map(|w| w.to_le_bytes()).collect();
        record.resize(CHANGE_STRIDE, 0);
        let derived = derive(g, &record).unwrap();
        let t = derived.blend.targets[0];
        assert_eq!(
            (derived.blend.independent, t.enable, t.src, t.dst, t.op, t.src_alpha, t.dst_alpha, t.op_alpha, t.logic_op, t.write_mask),
            (0, 1, 5, 2, 1, 1, 2, 1, 4, 0xF),
            "additive blending: SRC_ALPHA + ONE, the alpha ZERO + ONE"
        );
        assert_eq!(Graphics { blend: g.blend, ..derived }, g, "only the blend state changes");
        let why = |r: &[u8]| derive(g, r).unwrap_err();
        assert!(why(&record[..100]).why.contains("a change record of kind 2 in 100 bytes"));
        assert!(why(&[8, 0, 0, 0]).why.contains("a change record of kind 8"));
        assert!(why(&[2, 0]).why.contains("no kind"));
    }

    #[test]
    fn a_derived_pipeline_takes_its_change_records_depth_stencil_state() {
        let mut g = Graphics { vs: Bytecode { at: 1, bytes: 4 }, targets: 1, ..Graphics::default() };
        g.depth_stencil.depth_bounds = 1;
        let words = [0u32, 0, 0, 8, 1, 0xFF, 1, 1, 7, 3, 1, 1, 1, 4];
        let record: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        assert_eq!(record.len(), 4 + 52);
        let derived = derive(g, &record).unwrap();
        let ds = derived.depth_stencil;
        assert_eq!((ds.depth_enable, ds.depth_write_mask, ds.depth_func, ds.stencil_enable, ds.depth_bounds), (0, 0, 8, 1, 1));
        let face = |f: Face| (f.fail, f.depth_fail, f.pass, f.func, f.read_mask, f.write_mask);
        assert_eq!((face(ds.front), face(ds.back)), ((1, 1, 7, 3, 0xFF, 0), (1, 1, 1, 4, 0xFF, 0)), "INCR on EQUAL in front");
        assert_eq!(Graphics { depth_stencil: g.depth_stencil, ..derived }, g, "only the depth-stencil state changes");
        assert!(derive(g, &record[..40]).unwrap_err().why.contains("a change record of kind 0 in 40 bytes"));
    }

    fn record(kind: u32, state: &[u8]) -> Vec<u8> {
        let mut r = kind.to_le_bytes().to_vec();
        r.extend_from_slice(state);
        r.resize(CHANGE_STRIDE, 0);
        r
    }

    #[test]
    fn a_derived_pipeline_takes_its_rasterizer_and_sample_mask_and_ignores_scheduling_hints() {
        let g = Graphics { vs: Bytecode { at: 1, bytes: 4 }, targets: 1, sample_mask: u32::MAX, ..Graphics::default() };
        let words = [3u32, 2, 1, (-4i32) as u32, 0, 2.0f32.to_bits(), 1, 0, 0, 0, 0];
        let raster: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let derived = derive(g, &record(CHANGE_RASTERIZER, &raster)).unwrap();
        let r = derived.rasterizer;
        assert_eq!((r.fill, r.cull, r.front_ccw, r.depth_bias, r.slope_scaled_depth_bias, r.depth_clip), (3, 2, 1, -4, 2.0, 1));
        assert_eq!(Graphics { rasterizer: g.rasterizer, ..derived }, g, "only the rasterizer state changes");
        let derived = derive(g, &record(CHANGE_SAMPLE_MASK, &0xFu32.to_le_bytes())).unwrap();
        assert_eq!(Graphics { sample_mask: 0xF, ..g }, derived);
        for kind in [CHANGE_SHADER_LIMITS, CHANGE_TESSELLATION] {
            assert_eq!(derive(g, &record(kind, &[0xFF; 64])).unwrap(), g, "kind {kind} schedules work alone");
        }
        let options = |o: [u32; 8]| record(CHANGE_PIXEL_SHADER_OPTIONS, &o.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>());
        assert_eq!(derive(g, &options([0, 2, 1, 1, 1, 2, 1, 1])).unwrap(), g, "Z order, kill, conservative depth and order are hints");
        let why = |g: Graphics, o| derive(g, &options(o)).unwrap_err().why;
        assert!(why(g, [0, 0, 0, 0, 0, 1, 0, 0]).contains("test depth before the pixel program"));
        assert!(why(g, [0, 0, 0, 2, 0, 0, 0, 0]).contains("skip the pixel program"));
        assert!(why(g, [0, 0, 0, 0, 2, 0, 0, 0]).contains("skip the pixel program"));
        assert!(derive(g, &options([1, 0, 0, 0, 0, 0, 0, 0])).is_ok(), "per-sample shading with one sample");
        assert!(why(Graphics { samples: [4, 0], ..g }, [1, 0, 0, 0, 0, 0, 0, 0]).contains("per sample or per pixel (1)"));
    }

    #[test]
    fn a_derived_pipeline_takes_its_depth_stencil_options_where_the_host_has_them() {
        let mut g = Graphics { vs: Bytecode { at: 1, bytes: 4 }, targets: 1, ..Graphics::default() };
        let front = Face { fail: 1, depth_fail: 1, pass: 7, func: 3, read_mask: 0xF0, write_mask: 0x0F, _pad: [0; 2] };
        g.depth_stencil = DepthStencil { stencil_enable: 1, front, back: Face::default(), depth_bounds: 1, ..DepthStencil::default() };
        let options = |flags: [u32; 4], bytes: [u8; 6]| {
            let mut o: Vec<u8> = flags.iter().flat_map(|w| w.to_le_bytes()).collect();
            o.extend_from_slice(&bytes);
            record(CHANGE_DEPTH_STENCIL_OPTIONS, &o)
        };
        let ds = derive(g, &options([0, 1, 0, 0], [0x33, 0x44, 0, 0, 0, 0])).unwrap().depth_stencil;
        assert_eq!((ds.back.read_mask, ds.back.write_mask, ds.depth_bounds, ds.front), (0x33, 0x44, 0, front));
        let ds = derive(g, &options([1, 0, 0, 0], [0x33, 0x44, 0, 0, 0, 0])).unwrap().depth_stencil;
        assert_eq!((ds.back, ds.depth_bounds), (front, 1), "the back face disabled takes the front face's state");
        let why = |r: &[u8]| derive(g, r).unwrap_err().why;
        assert!(why(&options([0, 0, 1, 0], [0; 6])).contains("colour writes on a failed depth test"));
        assert!(why(&options([0, 0, 0, 0], [0, 0, 5, 0, 0, 0])).contains("stencil reference values [5, 0, 0, 0]"));
        g.depth_stencil.stencil_enable = 0;
        assert!(derive(g, &options([0, 0, 0, 0], [0, 0, 5, 0, 0, 0])).is_ok(), "reference values with no stencil test");
        let words = [0u32, 0, 0, 8, 1, 0xFF, 1, 1, 7, 3, 2, 2, 2, 4];
        let stencil_on: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let both = |first: &[u8], second: &[u8]| {
            derive(g, &[record(CHANGE_DEPTH_STENCIL, &stencil_on[4..]), first.to_vec(), second.to_vec()][1..].concat())
        };
        let (ds, opts) = (record(CHANGE_DEPTH_STENCIL, &stencil_on[4..]), options([1, 0, 0, 0], [0; 6]));
        assert_eq!(both(&ds, &opts).unwrap(), both(&opts, &ds).unwrap(), "the order of different kinds doesn't matter");
        assert_eq!(
            both(&opts, &ds).unwrap().depth_stencil.back,
            both(&ds, &opts).unwrap().depth_stencil.front,
            "BackFaceDisable after a new state"
        );
        let refs = options([0, 0, 0, 0], [0, 0, 5, 0, 0, 0]);
        assert!(both(&refs, &ds).unwrap_err().why.contains("stencil reference values"), "checked on the final state");
        let mut last_wins = record(CHANGE_SAMPLE_MASK, &1u32.to_le_bytes());
        last_wins.extend(record(CHANGE_SAMPLE_MASK, &2u32.to_le_bytes()));
        assert_eq!(derive(g, &last_wins).unwrap().sample_mask, 2);
    }

    #[test]
    fn a_description_reads_into_the_pipelines_form() {
        let g = desc(&described()).unwrap();
        assert_eq!((g.root_signature, g.vs, g.ps), (0x1000, Bytecode { at: 0x2000, bytes: 64 }, Bytecode { at: 0x3000, bytes: 32 }));
        assert_eq!((g.ds, g.hs, g.gs, g.mesh), (Bytecode::default(), Bytecode::default(), Bytecode::default(), Bytecode::default()));
        let t = TargetBlend {
            enable: 1,
            src: 5,
            dst: 6,
            op: 1,
            src_alpha: 2,
            dst_alpha: 1,
            op_alpha: 1,
            logic_op: 4,
            write_mask: 0xF,
            ..TargetBlend::default()
        };
        assert_eq!((g.blend.alpha_to_coverage, g.blend.targets[0]), (1, t));
        assert_eq!(g.sample_mask, u32::MAX);
        assert_eq!((g.rasterizer.fill, g.rasterizer.cull, g.rasterizer.front_ccw, g.rasterizer.depth_bias), (3, 3, 1, -4));
        assert_eq!((g.rasterizer.depth_bias_clamp, g.rasterizer.slope_scaled_depth_bias, g.rasterizer.depth_clip), (0.5, 2.0, 1));
        let ds = g.depth_stencil;
        assert_eq!((ds.depth_enable, ds.depth_write_mask, ds.depth_func, ds.stencil_enable), (1, 1, 4, 1));
        assert_eq!(ds.front, Face { fail: 1, depth_fail: 3, pass: 3, func: 8, read_mask: 0xF0, write_mask: 0x0F, _pad: [0; 2] });
        assert_eq!((ds.back.fail, ds.back.func, ds.back.read_mask), (2, 7, 0xF0));
        assert_eq!((g.input_layout, g.strip_cut, g.topology, g.targets), ((0x4000, 2), 0, 3, 1));
        assert_eq!((g.target_formats[0], g.depth_format, g.samples, g.flags), (28, 45, [4, 0], 0x10_0000));

        assert_eq!(desc(&described()[..DESC_BYTES - 8]).unwrap_err().hr, E_INVALIDARG);
    }

    #[test]
    fn values_only_the_console_has_are_refused_by_name() {
        let mut d = described();
        put(&mut d, at::TOPOLOGY, &[TOPOLOGY_QUAD]);
        assert_eq!(desc(&d).unwrap().expanded(), Expanded::Quads, "quads are drawn, not refused");
        let mut d = described();
        put(&mut d, at::DEPTH_STENCIL + 36, &[1, 0xC]);
        let r = desc(&d).unwrap_err();
        assert_eq!((r.hr, r.why.as_str()), (E_NOTIMPL, "the console's stencil operation 0xc on the back face"));
        put(&mut d, at::DEPTH_STENCIL + 12, &[0]);
        assert!(desc(&d).is_ok(), "stencil off: its operations aren't used");
        let mut d = described();
        put(&mut d, at::SHADERS, &[0, 0]);
        assert_eq!(desc(&d).unwrap_err().why, "no vertex or mesh shader");
    }

    /// Appends a subobject: its type, then `words` at `align`, padded to 8 bytes.
    fn sub(s: &mut Vec<u8>, kind: u32, align: usize, words: &[u32]) {
        s.extend_from_slice(&kind.to_le_bytes());
        s.resize((s.len()).next_multiple_of(align), 0);
        for w in words {
            s.extend_from_slice(&w.to_le_bytes());
        }
        s.resize(s.len().next_multiple_of(8), 0);
    }

    #[test]
    fn a_mesh_stream_reads_with_the_pcs_defaults_for_what_it_leaves_out() {
        use subobject::*;
        let mut s = Vec::new();
        sub(&mut s, ROOT_SIGNATURE, 8, &[0x1000, 0]);
        sub(&mut s, AS, 8, &[0x2000, 0, 48, 0]);
        sub(&mut s, MS, 8, &[0x3000, 0, 96, 0]);
        sub(&mut s, PS, 8, &[0x4000, 0, 32, 0]);
        sub(&mut s, RENDER_TARGET_FORMATS, 4, &[28, 10, 0, 0, 0, 0, 0, 0, 2]);
        sub(&mut s, RASTERIZER2, 4, &[2, 1, 0, 1.6f32.to_bits(), 0, 0, 1, 2, 0, 0]);
        sub(&mut s, DEPTH_STENCIL2, 4, &[1, 0, 2, 1, 1, 1, 3, 8, 0x00FF, 1, 1, 1, 3, 0x0F0F, 1]);
        sub(&mut s, FLAGS, 4, &[0]);
        let g = stream(&s).unwrap();
        assert_eq!((g.amplification.at, g.mesh.at, g.ps.bytes, g.vs.at), (0x2000, 0x3000, 32, 0));
        assert_eq!((g.targets, g.target_formats[..2].to_vec()), (2, vec![28, 10]));
        assert_eq!((g.rasterizer.fill, g.rasterizer.depth_bias, g.rasterizer.multisample, g.rasterizer.antialiased_lines), (2, 2, 1, 0));
        let ds = g.depth_stencil;
        assert_eq!(
            (ds.front.pass, ds.front.read_mask, ds.front.write_mask, ds.back.func, ds.back.read_mask, ds.depth_bounds),
            (3, 0xFF, 0, 3, 0x0F, 1)
        );
        assert_eq!((g.sample_mask, g.samples, g.blend.targets[3].write_mask, g.blend.targets[3].src), (u32::MAX, [1, 0], 0xF, 2));
        assert_eq!(g.topology, 3, "triangles");

        let mut vs = Vec::new();
        sub(&mut vs, VS, 8, &[0x2000, 0, 48, 0]);
        sub(&mut vs, DEPTH_STENCIL1, 4, &[1, 1, 4, 0, 0xFF_FF, 1, 1, 1, 8, 1, 1, 1, 8, 1]);
        let g = stream(&vs).unwrap();
        assert_eq!((g.vs.at, g.depth_stencil.depth_func, g.depth_stencil.depth_bounds, g.rasterizer.cull), (0x2000, 4, 1, 3));

        let refused = |extra: &[(u32, usize, &[u32])]| {
            let mut t = s.clone();
            for &(kind, align, words) in extra {
                sub(&mut t, kind, align, words);
            }
            stream(&t).unwrap_err()
        };
        assert_eq!(refused(&[(VS, 8, &[0x5000, 0, 8, 0])]).why, "a mesh shader beside vertex-pipeline stages");
        assert_eq!(refused(&[(0x40, 4, &[0])]).hr, E_INVALIDARG);
        assert_eq!(stream(&s[..s.len() - 6]).unwrap_err().hr, E_INVALIDARG, "cut inside the flags");
    }

    /// The console's own subobjects: its shader limits and tessellation parameters schedule work and change nothing,
    /// its depth-stencil options apply to the stream's depth-stencil state wherever they sit in it, and its pixel shader
    /// options are refused where they change what is drawn, against the stream's sample count wherever that sits.
    #[test]
    fn a_stream_reads_the_consoles_own_subobjects() {
        use subobject::*;
        let mut s = Vec::new();
        sub(&mut s, ROOT_SIGNATURE, 8, &[0x1000, 0]);
        sub(&mut s, VS, 8, &[0x2000, 0, 48, 0]);
        sub(&mut s, PS, 8, &[0x4000, 0, 32, 0]);
        let base = stream(&s).unwrap();
        let with = |extra: &[(u32, &[u32])]| {
            let mut t = s.clone();
            for &(kind, words) in extra {
                sub(&mut t, kind, 4, words);
            }
            stream(&t)
        };
        let limits = with(&[
            (GRAPHICS_SHADER_LIMITS, &[16, 0, 0, 0, 0, 8, 8, 0, 8, 8, 0, 0, 0, 0, 0]),
            (TESSELLATION_PARAMETERS, &[4, 0, 2]),
            (COMPUTE_SHADER_LIMITS, &[0, 40, 4, 0, 8, 1]),
            (PIXEL_SHADER_OPTIONS, &[0, 1, 1, 1, 1, 0, 3, 1]),
        ]);
        assert_eq!(limits, Ok(base), "limits, parameters and options that tune or promise");

        let stencil = [1, 1, 4, 1, 1, 2, 3, 8, 0xF0 | 0x0F << 8, 1, 1, 1, 8, 0xFFFF, 1];
        let back_masks = 0x33 | 0x44 << 8;
        let g = with(&[(DEPTH_STENCIL_OPTIONS, &[0, 1, 0, 0, back_masks, 0]), (DEPTH_STENCIL2, &stencil)]).unwrap();
        let ds = g.depth_stencil;
        assert_eq!((ds.back.read_mask, ds.back.write_mask, ds.back.func, ds.depth_bounds), (0x33, 0x44, 8, 0));
        let g = with(&[(DEPTH_STENCIL2, &stencil), (DEPTH_STENCIL_OPTIONS, &[1, 0, 0, 0, 0, 0])]).unwrap();
        assert_eq!((g.depth_stencil.back, g.depth_stencil.depth_bounds), (g.depth_stencil.front, 1), "the back face disabled");
        let r = with(&[(DEPTH_STENCIL2, &stencil), (DEPTH_STENCIL_OPTIONS, &[0, 0, 0, 0, 7 << 16, 0])]).unwrap_err();
        assert_eq!((r.hr, r.why.as_str()), (E_NOTIMPL, "depth-stencil options with the stencil reference values [7, 0, 0, 0]"));
        assert_eq!(with(&[(DEPTH_STENCIL_OPTIONS, &[0, 0, 1, 0, 0, 0])]).unwrap_err().hr, E_NOTIMPL, "colour writes on depth fail");

        let r = with(&[(PIXEL_SHADER_OPTIONS, &[1, 0, 0, 0, 0, 0, 0, 0]), (SAMPLE_DESC, &[4, 0])]).unwrap_err();
        assert_eq!(r.why, "pixel shader options that force shading per sample or per pixel (1)");
        assert!(with(&[(PIXEL_SHADER_OPTIONS, &[1, 0, 0, 0, 0, 0, 0, 0])]).is_ok(), "one sample shades per pixel either way");
        let r = with(&[(PIXEL_SHADER_OPTIONS, &[0, 0, 0, 0, 0, 1, 0, 0])]).unwrap_err();
        assert_eq!(r.why, "pixel shader options that test depth before the pixel program");
        let r = with(&[(PIXEL_SHADER_OPTIONS, &[0, 0, 0, 0, 2, 0, 0, 0])]).unwrap_err();
        assert_eq!(r.why, "pixel shader options that skip the pixel program on a failed or no-op test");
        let mut cut = s.clone();
        cut.extend([TESSELLATION_PARAMETERS, 4].iter().flat_map(|w| w.to_le_bytes()));
        assert_eq!(stream(&cut).unwrap_err().hr, E_INVALIDARG, "cut inside its value");
    }

    #[test]
    fn rectangles_and_quads_reach_the_host_through_the_geometry_shader() {
        let mut d = described();
        put(&mut d, at::TOPOLOGY, &[TOPOLOGY_RECT]);
        let g = desc(&d).unwrap();
        assert_eq!(g.expanded(), Expanded::Rectangles);
        let shaders = [(Stage::Vertex, 0xA000, 100), (Stage::Pixel, 0xB000, 60)];
        let host: Vec<u8> = host_stream(&g, 0x77, &shaders, Some((0xD000, 40))).iter().flat_map(|w| w.to_le_bytes()).collect();
        let back = stream(&host).unwrap();
        assert_eq!((back.topology, back.gs), (TOPOLOGY_TRIANGLE, Bytecode { at: 0xD000, bytes: 40 }));
        put(&mut d, at::TOPOLOGY, &[TOPOLOGY_QUAD]);
        let g = desc(&d).unwrap();
        let host: Vec<u8> = host_stream(&g, 0x77, &shaders, Some((0xD000, 40))).iter().flat_map(|w| w.to_le_bytes()).collect();
        assert_eq!(stream(&host).unwrap().topology, TOPOLOGY_LINE, "quads as lines with adjacency");
        assert_eq!(
            (Expanded::Rectangles.draw_topology(), Expanded::Quads.draw_topology(), Expanded::None.draw_topology()),
            (Some(4), Some(10), None)
        );
    }

    #[test]
    fn the_host_stream_reads_back_as_the_same_pipeline() {
        let mut g = desc(&described()).unwrap();
        let shaders = [(Stage::Vertex, 0xA000, 100), (Stage::Pixel, 0xB000, 60)];
        let host: Vec<u8> = host_stream(&g, 0x77, &shaders, None).iter().flat_map(|w| w.to_le_bytes()).collect();
        let back = stream(&host).unwrap();
        assert_eq!(
            (back.root_signature, back.vs, back.ps),
            (0x77, Bytecode { at: 0xA000, bytes: 100 }, Bytecode { at: 0xB000, bytes: 60 })
        );
        let same = Graphics { root_signature: 0x77, vs: back.vs, ps: back.ps, input_layout: (0, 0), flags: 0, ..g };
        assert_eq!(back, same, "every state the host gets is the title's");
        let shared_exponent = Graphics { target_formats: [67, 0, 0, 0, 0, 0, 0, 0], ..g };
        let host: Vec<u8> = host_stream(&shared_exponent, 0x77, &shaders, None).iter().flat_map(|w| w.to_le_bytes()).collect();
        let back = stream(&host).unwrap();
        assert_eq!(back.target_formats[0], 10, "a target the host can't render to is its textures' store");
        assert_eq!(
            (back.blend.independent, back.blend.targets[0].write_mask, back.blend.targets[1].write_mask),
            (1, 0x7, g.blend.targets[0].write_mask),
            "its alpha, which the console's format lacks, unwritten"
        );

        let bgr5a1 = Graphics { target_formats: [86, 0, 0, 0, 0, 0, 0, 0], depth_format: 118, ..g };
        let host: Vec<u8> = host_stream(&bgr5a1, 0x77, &shaders, None).iter().flat_map(|w| w.to_le_bytes()).collect();
        let back = stream(&host).unwrap();
        assert_eq!(back.target_formats[0], 28, "a 16-bit BGR target is its textures' RGBA8 store");
        assert_eq!(back.blend, g.blend, "its alpha is the console format's own, so blending keeps it");
        assert_eq!(back.depth_format, 45, "the console's D16_UNORM_S8_UINT is its textures' D24_UNORM_S8_UINT");

        g.depth_stencil.back.write_mask = 0x3;
        g.mesh = Bytecode { at: 0xC000, bytes: 8 };
        g.topology = mesh_topology_type(1);
        let host: Vec<u8> = host_stream(&g, 0, &[(Stage::Mesh, 0xC000, 8)], None).iter().flat_map(|w| w.to_le_bytes()).collect();
        let mut kinds = Vec::new();
        let mut at = 0;
        while at < host.len() {
            let kind = u32_at(&host, at).unwrap();
            let (size, align) = match kind {
                0x19 => (16, 8),
                0x1a => (60, 4),
                k => shape(k).unwrap(),
            };
            kinds.push(kind);
            at = ((at + 4).next_multiple_of(align) + size).next_multiple_of(8);
        }
        assert_eq!(kinds, [0, 0x19, 8, 9, 10, 0x1a, 14, 15, 16, 17], "the PC's MS and depth-stencil 2, a topology and no strip cut");
        let topology = (host.len() - 64).checked_sub(8).unwrap();
        assert_eq!((u32_at(&host, topology), u32_at(&host, topology + 4)), (Some(14), Some(TOPOLOGY_LINE)), "the mesh program's");
    }
}
