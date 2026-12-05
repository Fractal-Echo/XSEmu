//! GFX10 programs to DXIL. One host thread runs one console lane; the console's wave is one host wave of the same size
//! (`WaveSize`), so lane masks are ballots and cross-lane reads are wave reads.
//!
//! - Registers are 32-bit slots (SGPRs, VCC, M0, EXEC, trap temporaries, VGPRs) plus SCC as a bit, put into SSA form
//!   while the blocks are walked ([`ssa`], after Braun et al., "Simple and Efficient Construction of Static Single
//!   Assignment Form"). Every host thread holds the whole wave's scalar state; it is the same in every lane.
//! - EXEC is data: a vector instruction writes `exec & (1 << lane) ? result : old`, or just `result` where [`exec`]
//!   proves EXEC whole. Control flow only ever branches on scalar state, so the host's lanes never diverge and wave
//!   operations always see the whole wave.
//! - A lane mask written by a vector instruction (a compare, a carry) is the ballot of its per-lane bit and EXEC.
//! - A 64-lane program takes one of two layouts ([`Layout`], chosen in [`layout`]). One with nothing reaching across
//!   its halves ([`crate::ir::halves`]) runs as two host waves of 32, one per half (bit 5 of the flattened thread
//!   index, as the host packs 32-lane waves): a lane mask stays a register pair, each half writes its ballot into its
//!   own slot and zero into the other's and reads only its own slot. Any other runs as pairs: each host thread runs two
//!   console lanes, `l` and `l + 32` of one console wave, every vector instruction twice, so a lane mask is two exact
//!   ballots, branches test the whole wave and lane reads, first-lane reads and `v_mbcnt` see it in one host wave.
//!   (Halves would let the scalar state of the two host waves part at any whole-mask test, EXEC skips and loops
//!   included.)
//!
//! What the host binds is `crate::binding`'s contract: the user SGPRs in `b0`, title memory through `b1`'s directory
//! ([`memory`]), images through its tables and resource remap, and samplers through its sampler remap or as static
//! samplers ([`images`]). What isn't in yet is refused: [`Refusal`] names the first instruction a program can't take, which is what the census counts.

pub mod coverage;
pub mod descriptors;
mod dpp;
mod exec;
mod f16;
mod fetch;
mod formats;
mod half;
pub mod hwreg;
mod images;
mod lds;
mod memory;
mod mesh;
mod packed;
mod pixel;
mod rect;
mod scalar;
mod ssa;
mod swizzle;
#[cfg(test)]
mod tests;
mod vector;
mod vertex;

pub use rect::{quad_gs, rect_gs};

use std::collections::{HashMap, HashSet};

use crate::container::native::{ExportFormat, RootType};
use crate::container::{HwStage, NativeProgram, StageIo, Wave};
use crate::dxil::entry::shape;
use crate::dxil::{Attr, BinOp, BlockId, Builder, CastOp, Class, Const, Entry, Kind, Module, Pred, Resource, Type, TypeId, Value};
use crate::ir::cfg::CfgError;
use crate::ir::halves::cross_half;
use crate::ir::{Cond, Program, Term};
use crate::isa::{Fields, Format, Inst, Op, Operand};

/// Why a program wasn't translated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Refusal {
    /// A hardware stage this translator doesn't take yet.
    Stage(HwStage),
    Cfg(CfgError),
    /// The first instruction that can't be translated.
    Op(Op),
    /// An instruction form the translator doesn't take (an operand kind or a modifier), with the instruction.
    Form(Op, &'static str),
    /// A hardware register access the host can't take: the field, the value written when it is a constant, and why.
    Hwreg {
        op: Op,
        field: hwreg::Field,
        value: Option<u32>,
        why: &'static str,
    },
    /// A refusal read back from the translation cache, as its text.
    Kept(&'static str),
    /// A compute program's dispatch settings the host can't run, by name.
    Dispatch(&'static str),
}

impl Refusal {
    /// Whether the refusal holds for the program itself, so the translation cache keeps it: not where the host
    /// couldn't place a static sampler, which may change.
    pub fn lasting(&self) -> bool {
        !matches!(self, Refusal::Form(_, why) if *why == images::UNPLACED)
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Stage(s) => write!(f, "a {} program", s.label()),
            Refusal::Cfg(e) => write!(f, "control flow: {e}"),
            Refusal::Op(op) => write!(f, "{} isn't translated yet", op.name()),
            Refusal::Form(op, why) => write!(f, "{} with {why}", op.name()),
            Refusal::Hwreg { op, field, value: Some(v), why } => write!(f, "{} of {field} = {v:#x} {why}", op.name()),
            Refusal::Hwreg { op, field, value: None, why } => write!(f, "{} of {field} {why}", op.name()),
            Refusal::Kept(text) | Refusal::Dispatch(text) => f.write_str(text),
        }
    }
}

/// A refusal's text as a `'static` one, each distinct text kept once for the process.
pub(crate) fn interned(text: &str) -> &'static str {
    static TEXTS: std::sync::Mutex<Option<std::collections::HashSet<&'static str>>> = std::sync::Mutex::new(None);
    let mut guard = TEXTS.lock().unwrap_or_else(|e| e.into_inner());
    let texts = guard.get_or_insert_with(std::collections::HashSet::new);
    if let Some(&t) = texts.get(text) {
        return t;
    }
    let t: &'static str = Box::leak(text.to_owned().into_boxed_str());
    texts.insert(t);
    t
}

pub type Result<T> = std::result::Result<T, Refusal>;

/// Every reason a program wasn't translated, in the order the translator met them, each with how many instructions it
/// stopped. The walk goes on past an instruction it can't take, so one attempt names all of them; a refusal of the
/// whole program (its stage, its control flow, its setup) ends it there.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Refusals(pub Vec<(Refusal, u32)>);

impl Refusals {
    fn add(&mut self, r: Refusal) {
        match self.0.iter_mut().find(|(seen, _)| *seen == r) {
            Some((_, n)) => *n += 1,
            None => self.0.push((r, 1)),
        }
    }

    fn with(mut self, r: Refusal) -> Refusals {
        self.add(r);
        self
    }
}

impl From<Refusal> for Refusals {
    fn from(r: Refusal) -> Self {
        Refusals(vec![(r, 1)])
    }
}

/// Exactly this one refusal, once.
impl PartialEq<Refusal> for Refusals {
    fn eq(&self, r: &Refusal) -> bool {
        self.0 == [(*r, 1)]
    }
}

impl std::fmt::Display for Refusals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, (r, n)) in self.0.iter().enumerate() {
            let sep = if i == 0 { "" } else { "; " };
            match n {
                1 => write!(f, "{sep}{r}")?,
                _ => write!(f, "{sep}{r} ({n})")?,
            }
        }
        Ok(())
    }
}

/// A translated program: the unsigned DXIL container and what the host binds for it.
#[derive(Clone, Debug)]
pub struct Translated {
    pub container: Vec<u8>,
    /// User SGPRs the program reads from `b0, space 0`.
    pub user_sgprs: u8,
    /// The root slots whose table or heap the program indexes the heap through for images (`crate::binding`): the
    /// binder fails a draw or dispatch by name where one of them is unresolved.
    pub heap_slots: Vec<u32>,
    /// The root constants it reads a table's address from for images, by their entry in `Bindings::tables`, each once:
    /// the binder resolves each there as it does a table (`crate::binding::ConstantTable`).
    pub constant_tables: Vec<crate::binding::ConstantTable>,
    /// Whether the program reads its code's address from `b0` (`crate::binding::CODE_ADDRESS_DWORD`).
    pub code_address: bool,
    /// Whether it loads images through their write views (typed UAV loads, `crate::binding::UavFormats`).
    pub uav_loads: bool,
    /// The S#s of its static samplers, each once: with [`translate`]'s own places, sampler `i` is
    /// `SamplerDescriptorHeap[i]`; [`translate_on_host`] places them where its caller says.
    pub samplers: Vec<[u32; 4]>,
    /// Its sample instructions. Each reads an image of an integer format, which the host doesn't filter, as the texel
    /// under its coordinates, clamped to the image, whatever its sampler says; a compared or cube sample of one reads 0.
    pub samples: u32,
}

/// The shader model the translator writes (6.6: dynamic resources and `WaveSize`), and for pixel programs (6.7: wave
/// operations that count helper lanes).
const MODEL: u32 = 6;
const PIXEL_MODEL: u32 = 7;
/// The shader model of a program with `SampleCmpLevel` (a compared sample at a level), whatever its stage; it also
/// needs the host's advanced texture operations (`D3D12_OPTIONS14`).
const SAMPLE_CMP_LEVEL_MODEL: u32 = 7;

pub use fetch::{APPEND_ALIGNED, Attribute, LayoutElement, attributes};
pub use vertex::link;

/// Where a static sampler with this S# is: its `SamplerDescriptorHeap` index, or none where it has no place.
pub type PlaceSampler<'a> = dyn FnMut(&[u32; 4]) -> Option<u32> + 'a;

/// Where a bind reads a V# the program loads from one place: `offset` bytes into the table or heap root parameter
/// `param` (an index into the program's layout) points at, with no SGPR offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BufferPlace {
    pub param: u32,
    pub offset: u32,
}

/// Descriptor words a bind read from title memory, which the translation takes as the program's: each V#'s word 3
/// (DST_SEL, format, OOB_SELECT) at its place, so its typed accesses and range checks are written for that shape alone
/// and the generic decode of every format and range mode isn't. A pipeline is built again for another shape.
///
/// `buffer_runs` names the places whose V#'s whole range the binder found in one directory run, each with its entry
/// of `Bindings::known_runs` (`crate::binding`'s known runs): an access there whose range check bounds it by that range
/// (its known word 3 says OOB_SELECT 3 and it has no index, or OOB_SELECT 0 and no SGPR offset) reads the entry's
/// views instead of the directory.
///
/// `buffer_guarded` names the places whose V# the binder read from a volatile table, which the title may change until
/// the list runs: an access there checks the V#'s word 3 as it runs against the one the build was written for, and
/// where they differ reaches nothing (its range taken as empty), as a draw whose build isn't ready is dropped. A
/// guarded place takes no known run.
///
/// `image_classes` gives the number class (0 float, 1 UINT, 2 SINT: [`image_class`]) of the T# at each place of
/// [`image_places`] the binder read one at, so an access there reads through that class's view alone, not a switch
/// over all three. Those in `image_guarded` came from where the title may still change them before the list runs (a
/// volatile table or the resource heap): an access there works the class out as it runs too and reaches nothing
/// (reads 0, writes nothing) where it isn't the known one.
///
/// `images_apart` says the binder found every pair of [`image_pairs`] at two different descriptors, so an image read
/// beside a store reads its own view and the write view's copy of it (software filtering for a sample) isn't written.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Known {
    pub buffer_word3: Vec<(BufferPlace, u32)>,
    pub buffer_runs: Vec<(BufferPlace, u8)>,
    pub buffer_guarded: Vec<BufferPlace>,
    pub image_classes: Vec<((u32, i64), u8)>,
    pub image_guarded: Vec<(u32, i64)>,
    pub images_apart: bool,
}

/// An image read and a store whose T#s are at fixed places (a root slot and a byte offset in its table or heap) of
/// different root slots, so whether they are one descriptor depends on the tables bound: a read the translation checks
/// against the store as it runs, unless [`Known::images_apart`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ImagePair {
    pub read: (u32, i64),
    pub store: (u32, i64),
}

/// Every [`ImagePair`] of `native`, each once; none where it can't be built.
pub fn image_pairs(native: &NativeProgram) -> Vec<ImagePair> {
    let code = native.code_with_exports(|_| ExportFormat::Abgr32);
    let Ok(program) = Program::build(&code, native.stage, native.wave) else { return Vec::new() };
    let sources = crate::ir::sources::Sources::new(&program);
    let Ok((bounds, ..)) = images::bind(&sources, native, &mut |_| Some(0), false) else { return Vec::new() };
    let mut pairs: Vec<ImagePair> = bounds.values().flat_map(images::pairs).collect();
    pairs.sort_unstable();
    pairs.dedup();
    pairs
}

/// The root slot and byte offset of each image access's T# in `native` that is read from one place with no SGPR
/// offset (atomics aside), each once: the places a bind reads [`Known::image_classes`] at.
pub fn image_places(native: &NativeProgram) -> Vec<(u32, i64)> {
    let code = native.code_with_exports(|_| ExportFormat::Abgr32);
    let Ok(program) = Program::build(&code, native.stage, native.wave) else { return Vec::new() };
    let sources = crate::ir::sources::Sources::new(&program);
    let Ok((bounds, ..)) = images::bind(&sources, native, &mut |_| Some(0), false) else { return Vec::new() };
    let mut places: Vec<(u32, i64)> = bounds
        .iter()
        .filter(|&(&(b, i), _)| images::classed(program.blocks[b].insts[i].op))
        .filter_map(|(_, bound)| bound.place.fixed())
        .collect();
    places.sort_unstable();
    places.dedup();
    places
}

/// The number class of GFX10 image format `format` as an image access reads it: 0 float, 1 UINT, 2 SINT.
pub fn image_class(format: u32) -> u8 {
    images::class_of_format(format)
}

/// Where the V# of each buffer access (MUBUF, MTBUF) in `native` is read from, where it is read from one place: the
/// places a bind reads [`Known::buffer_word3`] at.
pub fn buffer_places(native: &NativeProgram) -> std::result::Result<Vec<BufferPlace>, Refusals> {
    let code = native.code_with_exports(|_| ExportFormat::Abgr32);
    let program = Program::build(&code, native.stage, native.wave).map_err(Refusal::Cfg)?;
    let sources = crate::ir::sources::Sources::new(&program);
    let mut places: Vec<BufferPlace> = buffers_at(&sources, native).into_values().collect();
    places.sort_unstable();
    places.dedup();
    Ok(places)
}

/// Each buffer access whose V# is read from one place, by block and instruction, with that place.
fn buffers_at(sources: &crate::ir::sources::Sources<'_>, native: &NativeProgram) -> HashMap<(usize, usize), BufferPlace> {
    let mut at = HashMap::new();
    for (b, block) in sources.program.blocks.iter().enumerate() {
        for (i, inst) in block.insts.iter().enumerate() {
            let Fields::Buf(buf) = &inst.fields else { continue };
            if !matches!(inst.op.format(), Format::Mubuf | Format::Mtbuf) {
                continue;
            }
            let origin = descriptors::trace(sources, native, b as u32, i, buf.srsrc, 4);
            if let descriptors::Origin::Indexed {
                param,
                root: RootType::Table | RootType::ResourceHeap,
                offset,
                soffset: None,
                address: None,
                ..
            } = origin
                && let (Ok(param), Ok(offset)) = (u32::try_from(param), u32::try_from(offset))
            {
                at.insert((b, i), BufferPlace { param, offset });
            }
        }
    }
    at
}

/// Whether `native` traces rays (`image_bvh_intersect_ray`, `image_bvh64_intersect_ray`), which the Core runs only with
/// ray tracing on; a program whose code doesn't decode doesn't.
pub fn traces_rays(native: &NativeProgram) -> bool {
    let Ok(program) = Program::build(&native.code, native.stage, native.wave) else { return false };
    program.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i.op, Op::ImageBvhIntersectRay | Op::ImageBvh64IntersectRay))
}

pub fn translate(native: &NativeProgram) -> std::result::Result<Translated, Refusals> {
    translate_with(native, &[], false, None, &[], None, &Known::default())
}

/// [`translate`] for the host: `params` and `attributes` as [`translate_vertex`] takes them, for a vertex program, and
/// each static sampler at the `SamplerDescriptorHeap` index `place` gives its S#, or refused where it gives none.
pub fn translate_on_host(
    native: &NativeProgram,
    params: Option<&[(u8, u8)]>,
    attributes: &[Attribute],
    place: &mut PlaceSampler<'_>,
    known: &Known,
) -> std::result::Result<Translated, Refusals> {
    translate_with(native, &[], false, params, attributes, Some(place), known)
}

/// [`translate`] for a vertex program whose `exp param<n>` feed a pixel program's input rows as `params` pairs them
/// ([`link`]), and whose inputs its fetch loads as `attributes` has them, one per input ([`attributes`]);
/// [`translate`] links each parameter to the row its stage data names, and refuses a program with inputs.
pub fn translate_vertex(
    native: &NativeProgram,
    params: &[(u8, u8)],
    attributes: &[Attribute],
) -> std::result::Result<Translated, Refusals> {
    translate_with(native, &[], false, Some(params), attributes, None, &Known::default())
}

/// [`translate`] for a container's vertex program whose fetch loads its inputs as `attributes` has them, one per
/// input ([`attributes`]), each parameter linked as [`translate`] links it: for the census, which has no pipeline to
/// give the input layout.
pub fn translate_fetching(native: &NativeProgram, attributes: &[Attribute]) -> std::result::Result<Translated, Refusals> {
    translate_with(native, &[], false, None, attributes, None, &Known::default())
}

/// The space of the test dump's UAV, `u0`: a raw buffer.
pub const DUMP_SPACE: u32 = 100;

/// The pixels a row of a pixel program's test dump holds: the width of the target the tests draw.
pub const PIXEL_DUMP_WIDTH: u32 = 64;

/// [`translate`], with an epilogue that writes `dump`'s registers, as each console thread holds them when it ends, to
/// the raw UAV `u0, space 100`: dword `(group.x * threads + thread) * dump.len() + k` for `dump[k]`, for every thread
/// of the group whatever EXEC holds. Groups go along x only. A pixel program writes each pixel that isn't a helper as
/// thread `y * PIXEL_DUMP_WIDTH + x` of group 0. For the dispatch tests.
#[cfg(any(test, feature = "testing"))]
pub fn translate_dumping(native: &NativeProgram, dump: &[Operand]) -> std::result::Result<Translated, Refusals> {
    translate_with(native, dump, false, None, &[], None, &Known::default())
}

/// [`translate_dumping`] with descriptor words a bind would have read ([`Known`]).
#[cfg(any(test, feature = "testing"))]
pub fn translate_dumping_known(native: &NativeProgram, dump: &[Operand], known: &Known) -> std::result::Result<Translated, Refusals> {
    translate_with(native, dump, false, None, &[], None, known)
}

/// [`translate_dumping`] with a 64-lane program in pairs even where [`layout`] would run it in halves, which pairs
/// always can: for measuring what pairs cost against halves. The translator itself only ever uses [`layout`]'s choice.
#[cfg(any(test, feature = "testing"))]
pub fn translate_dumping_in_pairs(native: &NativeProgram, dump: &[Operand]) -> std::result::Result<Translated, Refusals> {
    translate_with(native, dump, true, None, &[], None, &Known::default())
}

fn translate_with(
    native: &NativeProgram,
    dump: &[Operand],
    pairs: bool,
    params: Option<&[(u8, u8)]>,
    attributes: &[Attribute],
    mut host: Option<&mut PlaceSampler<'_>>,
    known: &Known,
) -> std::result::Result<Translated, Refusals> {
    let code = native.code_with_exports(|_| ExportFormat::Abgr32);
    let program = Program::build(&code, native.stage, native.wave).map_err(Refusal::Cfg)?;
    let graphics_layout = if native.wave == Wave::W64 { Layout::Lower } else { Layout::Wave32 };
    let graphics_users = native.layout.iter().map(|p| u32::from(native.stage.user_sgpr(p.user_data)) + p.sgprs).max().unwrap_or(0);
    let graphics_users = graphics_users.min(32) as u8;
    let compute_layout = if pairs && native.wave == Wave::W64 { Layout::Pairs } else { layout(&program) };
    let (layout, pixel, vertex, mesh, user_sgprs) = match &native.io {
        StageIo::Cs(io) => {
            group_threads(io)?;
            (compute_layout, None, None, None, io.user_sgprs())
        }
        StageIo::Ps { inputs, input_addr, exports, .. } => {
            let p = pixel::Pixel::new(&program, inputs, *input_addr, exports, !dump.is_empty())?;
            (graphics_layout, Some(p), None, None, graphics_users)
        }
        StageIo::Vs { inputs, outputs, clip_cntl } if native.stage == HwStage::Vs => {
            let own = vertex::own_rows(outputs);
            let v = vertex::Vertex::new(&program, inputs, params.unwrap_or(&own), attributes, *clip_cntl)?;
            (graphics_layout, None, Some(v), None, graphics_users)
        }
        StageIo::Ms(io) => {
            let own = vertex::own_rows(&io.outputs);
            let m = mesh::Mesh::new(&program, io, params.unwrap_or(&own))?;
            (compute_layout, None, None, Some(m), graphics_users)
        }
        _ => return Err(Refusal::Stage(native.stage).into()),
    };
    let mut samplers: Vec<[u32; 4]> = Vec::new();
    let mut place = |words: &[u32; 4]| {
        let at = samplers.iter().position(|s| s == words).unwrap_or_else(|| {
            samplers.push(*words);
            samplers.len() - 1
        });
        match host.as_mut() {
            Some(host) => host(words),
            None => u32::try_from(at).ok().filter(|&at| at < crate::binding::PLAIN_SAMPLERS),
        }
    };
    let sources = crate::ir::sources::Sources::new(&program);
    let (images, follows, mut constant_tables) = images::bind(&sources, native, &mut place, known.images_apart)?;
    let known_word3: HashMap<(usize, usize), u32> = buffers_at(&sources, native)
        .into_iter()
        .filter_map(|(at, place)| known.buffer_word3.iter().find(|(p, _)| *p == place).map(|&(_, w)| (at, w)))
        .collect();
    let known_runs: HashMap<(usize, usize), u8> = buffers_at(&sources, native)
        .into_iter()
        .filter(|(_, place)| !known.buffer_guarded.contains(place))
        .filter_map(|(at, place)| known.buffer_runs.iter().find(|(p, _)| *p == place).map(|&(_, k)| (at, k)))
        .collect();
    let guarded: HashSet<(usize, usize)> =
        buffers_at(&sources, native).into_iter().filter(|(_, place)| known.buffer_guarded.contains(place)).map(|(at, _)| at).collect();
    constant_tables.sort_unstable_by_key(|t| t.entry);
    let sampler_slots = images.values().flat_map(|b| match &b.sampler {
        Some(images::SamplerAt::Heap(place)) => place.slots(),
        _ => Vec::new(),
    });
    let mut heap_slots: Vec<u32> = images.values().flat_map(|b| b.place.slots()).chain(sampler_slots).collect();
    let samples = images.values().filter(|b| b.sampler.is_some() && !b.gather).count() as u32;
    heap_slots.sort_unstable();
    heap_slots.dedup();
    let uav_loads =
        images.iter().any(|(&(b, i), bound)| bound.view != images::View::Read && !images::writes(program.blocks[b].insts[i].op));
    let code_address = reads_code_address(&program);
    let mut refused = Refusals::default();
    let float = hwreg::scan(&program).unwrap_or_else(|e| {
        refused.add(e);
        hwreg::Float::default()
    });
    let attrs: Vec<Attr> = pixel.iter().flat_map(|_| pixel::MAIN.iter().copied()).chain(float.mode.denorm()).collect();
    let mut m = Module::new();
    let t = Types::new(&mut m);
    let main = {
        let b = m.define("main", t.void, &[], &attrs);
        let mut cx = Ctx::new(b, t, &sources, layout);
        cx.dump = dump.to_vec();
        cx.known_word3 = known_word3;
        cx.known_runs = known_runs;
        cx.guarded = guarded;
        #[cfg(any(test, feature = "testing"))]
        {
            cx.lowered = crate::testing::accesses::tallying().then(Vec::new);
        }
        cx.modes = float.at;
        cx.images = images
            .into_iter()
            .map(|(at, mut bound)| {
                bound.class = bound.place.fixed().filter(|_| images::classed(program.blocks[at.0].insts[at.1].op)).and_then(|place| {
                    let &(_, class) = known.image_classes.iter().find(|(p, _)| *p == place)?;
                    Some((class, known.image_guarded.contains(&place)))
                });
                (at, bound)
            })
            .collect();
        cx.follows = follows;
        cx.reads_code_address = code_address;
        cx.driver_sgprs = native
            .layout
            .iter()
            .filter(|p| matches!(p.root, RootType::VertexBuffers | RootType::BaseVertex | RootType::StartInstance))
            .map(|p| (native.stage.user_sgpr(p.user_data), p.root))
            .collect();
        cx.lds_bytes = native.lds_bytes;
        cx.vgprs = native.vgprs;
        cx.refused = refused;
        let lanes = if native.wave == Wave::W64 { 64 } else { 32 };
        let whole = match (&native.io, &mesh) {
            (StageIo::Cs(io), _) => group_threads(io)? % lanes == 0,
            (_, Some(m)) => m.threads % lanes == 0,
            _ => vertex.is_some(),
        };
        cx.exec_facts = exec::Facts::of(&program, whole);
        match (&native.io, &pixel) {
            (StageIo::Cs(io), _) => {
                cx.threads = group_threads(io)?;
                if let Err(e) = cx.prologue(io) {
                    return Err(std::mem::take(&mut cx.refused).with(e));
                }
            }
            (_, Some(p)) => {
                cx.pixel_prologue(p);
                cx.common_prologue(user_sgprs);
                cx.end_prologue();
            }
            _ if let Some(v) = &vertex => {
                cx.vertex_prologue();
                cx.common_prologue(user_sgprs);
                cx.fetch(&v.fetched);
                cx.end_prologue();
            }
            _ if let Some(m) = &mesh => {
                cx.threads = m.threads;
                cx.mesh_prologue(m, user_sgprs);
            }
            _ => return Err(Refusal::Stage(native.stage).into()),
        }
        cx.pixel = pixel.clone();
        cx.vertex = vertex.clone();
        let exit = mesh.as_ref().map(|_| cx.add_exit());
        cx.mesh_exit = exit;
        cx.mesh_pads = mesh.as_ref().map(|m| m.pads.clone()).unwrap_or_default();
        for block in program.rpo() {
            if let Err(e) = cx.block(block as usize) {
                return Err(std::mem::take(&mut cx.refused).with(e));
            }
        }
        if let (Some(m), Some(exit)) = (&mesh, exit)
            && let Err(e) = cx.mesh_epilogue(m, exit)
        {
            return Err(std::mem::take(&mut cx.refused).with(e));
        }
        if !cx.refused.0.is_empty() {
            return Err(std::mem::take(&mut cx.refused));
        }
        #[cfg(any(test, feature = "testing"))]
        let lowered = cx.lowered.take();
        let main = cx.b.finish();
        #[cfg(any(test, feature = "testing"))]
        if let (Some(lowered), Some(body)) = (&lowered, &m.function(main).body) {
            crate::testing::accesses::tally(body, lowered);
        }
        main
    };
    let mut entry = match (&pixel, &vertex) {
        _ if let Some(m) = &mesh => {
            let mut entry = Entry::new(Kind::Mesh, MODEL);
            entry.threads = [host_threads(layout, m.threads), 1, 1];
            entry.mesh = m.info;
            entry.outputs = m.outputs.clone();
            entry.primitive_outputs = m.primitive_outputs.clone();
            entry.output_position = m.position();
            entry
        }
        (_, Some(v)) => {
            let mut entry = Entry::new(Kind::Vertex, MODEL);
            entry.inputs = v.inputs.clone();
            entry.outputs = v.outputs.clone();
            entry.output_position = v.position();
            entry.dependencies = v.dependencies();
            entry
        }
        (Some(p), _) => {
            let mut entry = Entry::new(Kind::Pixel, PIXEL_MODEL);
            entry.inputs = p.inputs.clone();
            entry.outputs = p.outputs.clone();
            entry.pixel.depth_output = p.depth_output();
            entry.pixel.sample_frequency = p.sample_frequency();
            entry.dependencies = p.dependencies();
            entry
        }
        (None, None) => {
            let mut entry = Entry::new(Kind::Compute, MODEL);
            let StageIo::Cs(io) = &native.io else { return Err(Refusal::Stage(native.stage).into()) };
            entry.threads = [host_threads(layout, group_threads(io)?), 1, 1];
            entry.wave_size = Some(32);
            entry
        }
    };
    if entry.kind == Kind::Mesh {
        crate::dxil::mesh::limits(&entry, m.group_shared_bytes()).map_err(|why| Refusal::Form(Op::Exp, why))?;
    }
    if user_sgprs > 0 || code_address {
        let mut cb = Resource::new(Class::Cbv, shape::CBUFFER, 0, 0, 1);
        cb.size = user_data_bytes(user_sgprs, code_address);
        entry.resources.push(cb);
    }
    if memory::uses_memory(&program)
        || memory::reads_clock(&program)
        || vertex.is_some()
        || native.layout.iter().any(|p| p.root == RootType::StartInstance)
    {
        let mut cb = Resource::new(Class::Cbv, shape::CBUFFER, crate::binding::SPACE, crate::binding::BINDINGS, 1);
        cb.size = crate::binding::Bindings::DWORDS * 4;
        entry.resources.push(cb);
    }
    if !dump.is_empty() {
        entry.resources.push(Resource::new(Class::Uav, shape::RAW_BUFFER, DUMP_SPACE, 0, 1));
    }
    if m.declares(|name| name == "dx.op.sampleCmpLevel.f32") {
        entry.model = entry.model.max(SAMPLE_CMP_LEVEL_MODEL);
    }
    (entry.flags, entry.features) = flags(&m, &entry.resources);
    if m.loads_multicomponent_write_views() {
        entry.flags |= 1 << 13;
        entry.features |= 0x800;
    }
    if entry.inputs.iter().any(|e| e.semantic == crate::dxil::entry::semantic::BARYCENTRICS)
        || m.declares(|name| name == "dx.op.attributeAtVertex.f32")
    {
        entry.flags |= 1 << 22;
        entry.features |= 0x20000;
    }
    entry.metadata(&mut m, main);
    let container = crate::dxil::container::build(&m, &entry);
    #[cfg(test)]
    tests::LAST.with(|last| *last.borrow_mut() = Some((m, main)));
    Ok(Translated { container, user_sgprs, code_address, heap_slots, constant_tables, uav_loads, samplers, samples })
}

/// How a console wave sits on the host's 32-lane waves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// A 32-lane program: one host wave.
    Wave32,
    /// A 64-lane program as two host waves, one per half.
    Halves,
    /// A 64-lane program as one host wave, each host thread running two console lanes.
    Pairs,
    /// A 64-lane pixel program as one host wave holding its lower half; its upper half has no pixels.
    Lower,
}

/// The layout a program runs in: halves when nothing reaches across its halves (the cheaper one, at one console lane
/// per host thread), else pairs.
pub fn layout(program: &Program) -> Layout {
    if program.wave == Wave::W32 {
        return Layout::Wave32;
    }
    if cross_half(program).is_empty() { Layout::Halves } else { Layout::Pairs }
}

/// The host group for a console group of `threads`: whole host waves of 32, flat. A console wave is always whole too,
/// its threads past the group's end with their EXEC bits clear; a host group that ended in part of a wave would leave
/// that wave's lanes for the host to drop, which not every host does alike.
/// The threads of a compute program's group, refused by name where the host can't run its dispatch settings: a
/// group over the host's 1024 threads, or the thread ids of the reserved TIDIG_COMP_CNT = 3.
fn group_threads(io: &crate::container::native::ComputeIo) -> std::result::Result<u32, Refusal> {
    if io.thread_id_vgprs() > 3 {
        return Err(Refusal::Dispatch("thread ids of the reserved TIDIG_COMP_CNT 3"));
    }
    let threads = io.threads.iter().fold(1u64, |n, &t| n.saturating_mul(u64::from(t)));
    if threads > MAX_GROUP_THREADS {
        return Err(Refusal::Dispatch("a thread group over the host's 1024 threads"));
    }
    Ok(threads as u32)
}

/// The host's largest thread group (D3D12's `D3D12_CS_THREAD_GROUP_MAX_THREADS_PER_GROUP`).
const MAX_GROUP_THREADS: u64 = 1024;

fn host_threads(layout: Layout, threads: u32) -> u32 {
    match layout {
        Layout::Pairs => threads.div_ceil(64) * 32,
        _ => threads.div_ceil(32) * 32,
    }
}

fn user_data_bytes(user_sgprs: u8, code_address: bool) -> u32 {
    let dwords = if code_address { crate::binding::CODE_ADDRESS_DWORD + 2 } else { user_sgprs.into() };
    dwords.div_ceil(4) * 16
}

/// Whether a program reads its own address (`s_getpc_b64`, and the return address of a vertex program's fetch call).
fn reads_code_address(program: &Program) -> bool {
    program.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i.op, Op::SGetpcB64 | Op::SSwappcB64))
}

/// The shader flags and `SFI0` features the module's types, operations and bound resources need, as the validator
/// works them out.
fn flags(m: &Module, resources: &[Resource]) -> (u64, u64) {
    let (mut flags, mut features) = (0u64, 0u64);
    if m.uses_type(&Type::Double) {
        flags |= 1 << 2;
        features |= 0x1;
    }
    if m.declares(|name| name == "dx.op.createHandleFromHeap") {
        flags |= 1 << 30;
        features |= 1 << 25;
    }
    if m.declares(|name| {
        name.starts_with("dx.op.sample") || name.starts_with("dx.op.textureGather") || name.starts_with("dx.op.calculateLOD")
    }) {
        flags |= 1 << 31;
        features |= 1 << 26;
    }
    if resources.iter().any(|r| matches!(r.shape, shape::RAW_BUFFER | shape::STRUCTURED_BUFFER)) {
        flags |= 1 << 4;
    }
    if m.uses_type(&Type::Int(64)) {
        flags |= 1 << 20;
        features |= 0x8000;
    }
    if m.declares(|name| name.starts_with("dx.op.wave") || name.starts_with("dx.op.quad")) {
        flags |= 1 << 19;
        features |= 0x4000;
    }
    if m.uses_double_extensions() {
        flags |= 1 << 6;
        features |= 0x20;
    }
    if m.declares(|name| name == "dx.op.sampleCmpLevel.f32") {
        flags |= 1 << 34;
        features |= 1 << 29;
    }
    if m.clamps_sample_levels() {
        flags |= 1 << 12;
        features |= 0x100;
    }
    (flags, features)
}

/// The SSA slot of a register: the scalar operand codes for SGPRs, VCC, trap temporaries, M0 and EXEC, 256 + n for
/// `v[n]` (512 + n for the second console lane of a thread in pairs), and [`SCC`].
pub(crate) type Slot = u16;
pub(crate) const VCC: Slot = 106;
pub(crate) const EXEC: Slot = 126;
pub(crate) const SCC: Slot = 253;
pub(crate) const VGPR: Slot = 256;
/// How many times the wave has read the clock (`memory::clock`), past the pixel program's export slots.
pub(crate) const CLOCK: Slot = 1100;
/// Where the shadow registers that follow descriptors start ([`descriptors::shadow`]): past every other slot.
pub(crate) const SHADOWS: Slot = 2048;
const _: () = assert!(SHADOWS > CLOCK && SHADOWS > pixel::VALID && SHADOWS > VGPR + 2 * 256);

#[derive(Clone, Copy)]
pub(crate) struct Types {
    pub void: TypeId,
    pub i1: TypeId,
    pub i8: TypeId,
    pub i32: TypeId,
    pub f32: TypeId,
    pub handle: TypeId,
}

impl Types {
    fn new(m: &mut Module) -> Self {
        let i8 = m.int(8);
        let i8p = m.pointer(i8, 0);
        Types {
            void: m.void(),
            i1: m.int(1),
            i8,
            i32: m.int(32),
            f32: m.float(),
            handle: m.ty(Type::Struct(Some("dx.types.Handle".into()), vec![i8p])),
        }
    }
}

const RN: &[Attr] = &[Attr::NoUnwind, Attr::ReadNone];
const RO: &[Attr] = &[Attr::NoUnwind, Attr::ReadOnly];
const NU: &[Attr] = &[Attr::NoUnwind];

/// What one console instruction (block and index) was lowered to, for the compile lever's tallies: the instructions
/// made from it, by id, and where each named part of its lowering starts ([`Ctx::part`]).
pub(crate) struct Lowered {
    pub at: (usize, usize),
    pub op: &'static str,
    pub insts: std::ops::Range<u32>,
    pub parts: Vec<(u32, &'static str)>,
}

pub(crate) struct Ctx<'m, 'p> {
    /// Each console instruction's [`Lowered`], kept only while the compile lever tallies them.
    pub(crate) lowered: Option<Vec<Lowered>>,
    /// The V# word 3 a bind read for each buffer access (block, instruction) whose V# is read from one place.
    known_word3: HashMap<(usize, usize), u32>,
    /// Registers that read as constants while the current instruction lowers: a known V#'s word 3.
    known: Option<(Slot, u32)>,
    /// The `Bindings::known_runs` entry of each buffer access (block, instruction) whose V#'s range is in one run.
    known_runs: HashMap<(usize, usize), u8>,
    /// The buffer accesses (block, instruction) whose known word 3 is checked as the program runs ([`Known::buffer_guarded`]).
    guarded: HashSet<(usize, usize)>,
    /// Whether the current buffer access is one of them.
    guard: bool,
    /// The known run the current buffer access reads instead of the directory.
    pub(super) known_run: Option<u8>,
    pub b: Builder<'m>,
    pub t: Types,
    program: &'p Program,
    sources: &'p crate::ir::sources::Sources<'p>,
    /// The host block each console block starts in, and the one it ends in (a block may be split).
    first: Vec<BlockId>,
    exit: Vec<BlockId>,
    /// The console block being translated; [`Ctx::prologue_index`] is the prologue's.
    cur: usize,
    /// The instruction of it being translated.
    index: usize,
    /// Where each image instruction's T# is, by block and index.
    images: images::Bounds,
    /// The SGPR offset of each scalar load that has one, by block and index, for the images whose T# it read.
    soffsets: crate::hash::FxMap<(usize, usize), Value>,
    /// What each instruction writes to the shadow registers that follow descriptors ([`descriptors::Follow`]).
    follows: descriptors::Follows,
    defs: crate::hash::FxMap<(Slot, usize), Value>,
    preds: Vec<Vec<usize>>,
    filled: Vec<bool>,
    sealed: Vec<bool>,
    incomplete: Vec<Vec<(Slot, Value)>>,
    /// This lane's index and `1 << lane`.
    lane: Value,
    lane_bit: Value,
    user_data: Option<Value>,
    /// Whether the program reads its code's address, and the address (i64) once the prologue has read it.
    reads_code_address: bool,
    /// The driver's own user SGPRs ([`RootType::VertexBuffers`] and the rest): the first SGPR of each and its kind.
    driver_sgprs: Vec<(u8, RootType)>,
    /// The float mode at the current instruction ([`hwreg`]): the block's start, then its writes.
    pub mode: hwreg::Mode,
    /// The float mode each block starts in.
    modes: Vec<hwreg::Mode>,
    code_address: Option<Value>,
    /// The dword offset, in the program's code, of the instruction after the one being translated.
    next: u32,
    /// EXEC's bit for this lane, for the current instruction.
    active: Option<Value>,
    /// The lanes in EXEC the current instruction writes, where it leaves some unwritten (DPP's rules).
    narrowed: Option<Value>,
    /// Where EXEC is whole ([`exec`]), and what is known of it before the current instruction.
    exec_facts: exec::Facts,
    exec_known: Option<exec::State>,
    /// Source 0 of the current instruction as its DPP read it.
    dpp: Option<Value>,
    /// The current instruction's SDWA selections: its sources' parts as it reads them and the part of `vdst` it writes.
    sdwa: Option<crate::isa::Sdwa>,
    layout: Layout,
    /// In [`Layout::Halves`], whether this host wave is the upper half.
    half: Option<Value>,
    /// In [`Layout::Pairs`], which of this thread's two console lanes the vector pass being written is for.
    sub: u8,
    /// In [`Layout::Pairs`], the scalar writes of a vector instruction's first pass, held until its second has read
    /// its sources.
    deferred: Option<Vec<(Slot, Value)>>,
    /// The instructions refused so far; the walk goes on past them.
    refused: Refusals,
    /// The directory's views, in a program that reads title memory.
    memory: Option<memory::Memory>,
    /// The registers the test epilogue writes, and the console threads per group.
    dump: Vec<Operand>,
    /// A pixel program's signatures and exports.
    pixel: Option<pixel::Pixel>,
    /// A vertex program's signatures and exports.
    vertex: Option<vertex::Vertex>,
    /// A mesh program's end block, every console end block's successor, and the group barriers each block meets before
    /// it ([`mesh::Mesh::pads`]); the console thread each host lane is in each pass; and the groupshared dword its counts
    /// are kept in, once declared.
    mesh_exit: Option<usize>,
    mesh_pads: Vec<[usize; 2]>,
    mesh_threads: Vec<Value>,
    mesh_counts: Option<Value>,
    threads: u32,
    /// The instruction being translated, for refusals.
    pub op: Op,
    /// The program's LDS allocation in bytes, and its groupshared array once an instruction uses it.
    lds_bytes: u32,
    lds: Option<Value>,
    /// The program's VGPR allocation: v0 up to this, what a relative move's index is checked against.
    vgprs: u16,
}

impl<'m, 'p> Ctx<'m, 'p> {
    fn new(mut b: Builder<'m>, t: Types, sources: &'p crate::ir::sources::Sources<'p>, layout: Layout) -> Self {
        let program = sources.program;
        let n = program.blocks.len();
        let first: Vec<BlockId> = (0..n).map(|_| b.new_block()).collect();
        let mut preds: Vec<Vec<usize>> = program.blocks.iter().map(|bl| bl.preds.iter().map(|&p| p as usize).collect()).collect();
        preds[0].push(n);
        preds.push(Vec::new());
        let entry = b.current();
        let undef = b.module.undef(t.i32);
        Ctx {
            b,
            t,
            program,
            sources,
            exit: vec![entry; n + 1],
            first,
            cur: n,
            index: 0,
            images: HashMap::new(),
            soffsets: Default::default(),
            follows: Default::default(),
            defs: Default::default(),
            preds,
            filled: vec![false; n + 1],
            sealed: (0..=n).map(|i| i == n).collect(),
            incomplete: vec![Vec::new(); n + 1],
            lane: undef,
            lane_bit: undef,
            user_data: None,
            reads_code_address: false,
            driver_sgprs: Vec::new(),
            mode: hwreg::Mode::default(),
            modes: Vec::new(),
            code_address: None,
            next: 0,
            active: None,
            narrowed: None,
            exec_facts: exec::Facts::default(),
            exec_known: None,
            dpp: None,
            sdwa: None,
            layout,
            half: None,
            sub: 0,
            deferred: None,
            refused: Refusals::default(),
            lowered: None,
            known_word3: HashMap::new(),
            known: None,
            known_runs: HashMap::new(),
            guarded: HashSet::new(),
            guard: false,
            known_run: None,
            memory: None,
            dump: Vec::new(),
            pixel: None,
            vertex: None,
            mesh_exit: None,
            mesh_pads: Vec::new(),
            mesh_threads: Vec::new(),
            mesh_counts: None,
            threads: 0,
            op: Op::SNop,
            lds_bytes: 0,
            lds: None,
            vgprs: 256,
        }
    }

    /// Names the part of the current instruction's lowering that starts here, for the compile lever's tallies.
    pub(super) fn part(&mut self, name: &'static str) {
        let at = self.b.made();
        if let Some(l) = self.lowered.as_mut().and_then(|l| l.last_mut()) {
            l.parts.push((at, name));
        }
    }

    fn prologue_index(&self) -> usize {
        self.program.blocks.len()
    }

    /// A block after the program's end blocks, which they branch to instead of returning: its index.
    fn add_exit(&mut self) -> usize {
        let ends: Vec<usize> = (0..self.program.blocks.len()).filter(|&i| matches!(self.program.blocks[i].term, Term::End)).collect();
        let entry = self.exit[self.prologue_index()];
        self.first.push(entry);
        let block = self.b.new_block();
        self.first.push(block);
        self.preds.push(ends);
        self.exit.push(block);
        self.filled.push(false);
        self.sealed.push(false);
        self.incomplete.push(Vec::new());
        self.first.len() - 1
    }

    /// EXEC for a group of `count` console threads, and the console thread each host lane is in each pass (two in
    /// pairs), with the host's flat thread index.
    fn group(&mut self, count: u32) -> (Value, Vec<Value>) {
        self.lane = self.op_call("dx.op.waveGetLaneIndex", 111, self.t.i32, &[], RO, &[]);
        let one = self.i32(1);
        self.lane_bit = self.b.bin(BinOp::Shl, one, self.lane);
        let zero = self.i32(0);
        self.set(EXEC + 1, zero);
        // The host group is whole host waves (see `host_threads`): host threads past the console group run with their
        // EXEC bit clear. Console thread 64w + 32s + l is host thread 32w + l, pass s, in pairs; else host thread t.
        let flat = self.op_call("dx.op.flattenedThreadIdInGroup.i32", 96, self.t.i32, &[], RN, &[]);
        let count = self.i32(i64::from(count));
        if self.layout == Layout::Halves {
            let k = self.i32(32);
            let bit = self.b.bin(BinOp::And, flat, k);
            self.half = Some(self.b.cmp(Pred::INe, bit, zero));
        }
        let subs: u8 = if self.layout == Layout::Pairs { 2 } else { 1 };
        let mut threads = Vec::new();
        for sub in 0..subs {
            let t = if self.layout == Layout::Pairs {
                let k = self.i32(!31);
                let wave = self.b.bin(BinOp::And, flat, k);
                let wave = self.b.bin(BinOp::Add, wave, wave);
                let off = self.i32(32 * i64::from(sub));
                let t = self.b.bin(BinOp::Add, wave, off);
                self.b.bin(BinOp::Add, t, self.lane)
            } else {
                flat
            };
            let inside = self.b.cmp(Pred::IUlt, t, count);
            let exec = self.ballot(inside);
            match self.layout {
                Layout::Halves => self.set_mask(EXEC, exec),
                _ => self.set(EXEC + Slot::from(sub), exec),
            }
            threads.push(t);
        }
        (flat, threads)
    }

    /// The registers the hardware sets before the first instruction.
    fn prologue(&mut self, io: &crate::container::native::ComputeIo) -> Result<()> {
        let (flat, threads) = self.group(group_threads(io)?);
        let [x, y, z] = io.threads.map(i64::from);
        for (sub, t) in (0u8..).zip(threads) {
            let (kx, kxy) = (self.i32(x), self.i32(x * y));
            let ky = self.i32(y);
            let ids = [
                self.b.bin(BinOp::URem, t, kx),
                {
                    let q = self.b.bin(BinOp::UDiv, t, kx);
                    self.b.bin(BinOp::URem, q, ky)
                },
                self.b.bin(BinOp::UDiv, t, kxy),
            ];
            for axis in 0..io.thread_id_vgprs() {
                self.set(VGPR + 256 * Slot::from(sub) + Slot::from(axis), ids[usize::from(axis)]);
            }
        }
        self.common_prologue(io.user_sgprs());
        let (groups, info) = io.system_sgprs();
        if let Some(s) = info {
            // GFX10.3's TG_SIZE: the group's wave count in bits 0-5, the wave's ordered id (its index, with ordered
            // append off) in bits 6-11 and its index in bits 20-24. Host thread t is in console wave t / 64 in
            // halves, else in console wave t / 32 (in pairs, host wave w holds console wave w).
            let (per_wave, lanes) = match self.layout {
                Layout::Halves => (64, 64),
                Layout::Pairs => (32, 64),
                _ => (32, 32),
            };
            let k = self.i32(per_wave);
            let wave = self.b.bin(BinOp::UDiv, flat, k);
            let (six, twenty) = (self.i32(6), self.i32(20));
            let ordered = self.b.bin(BinOp::Shl, wave, six);
            let index = self.b.bin(BinOp::Shl, wave, twenty);
            let ids = self.b.bin(BinOp::Or, ordered, index);
            let waves = self.i32((x * y * z + lanes - 1) / lanes);
            let value = self.b.bin(BinOp::Or, ids, waves);
            self.set(Slot::from(s), value);
        }
        for (axis, sgpr) in groups.iter().enumerate() {
            if let Some(s) = sgpr {
                let axis = self.i32(axis as i64);
                let id = self.op_call("dx.op.groupId.i32", 94, self.t.i32, &[self.t.i32], RN, &[axis]);
                self.set(Slot::from(*s), id);
            }
        }
        self.end_prologue();
        Ok(())
    }

    /// The user SGPRs and the code's address from `b0`, and the directory's views in a program that reads title memory.
    fn common_prologue(&mut self, users: u8) {
        if users > 0 || self.reads_code_address {
            let handle = self.cbuffer_handle(crate::binding::USER_DATA, user_data_bytes(users, self.reads_code_address));
            self.user_data = Some(handle);
            if self.reads_code_address {
                let dword = crate::binding::CODE_ADDRESS_DWORD;
                let row = self.i32((dword / 4).into());
                let ret = self.b.module.ty(Type::Struct(Some("dx.types.CBufRet.i32".into()), vec![self.t.i32; 4]));
                let row = self.op_call("dx.op.cbufferLoadLegacy.i32", 59, ret, &[self.t.handle, self.t.i32], RO, &[handle, row]);
                let (lo, hi) = (self.b.extract_value(row, dword % 4), self.b.extract_value(row, dword % 4 + 1));
                self.code_address = Some(self.join(lo, hi));
            }
            for i in 0..users {
                let row = self.i32(i64::from(i / 4));
                let ret = self.b.module.ty(Type::Struct(Some("dx.types.CBufRet.i32".into()), vec![self.t.i32; 4]));
                let row = self.op_call("dx.op.cbufferLoadLegacy.i32", 59, ret, &[self.t.handle, self.t.i32], RO, &[handle, row]);
                let v = self.b.extract_value(row, u32::from(i % 4));
                self.set(Slot::from(i), v);
            }
        }
        if memory::uses_memory(self.program) {
            self.memory_prologue();
        }
        if memory::reads_clock(self.program) {
            let zero = self.i32(0);
            self.set(CLOCK, zero);
        }
        for (sgpr, root) in self.driver_sgprs.clone() {
            let zero = self.i32(0);
            match root {
                RootType::VertexBuffers => {
                    self.set(Slot::from(sgpr), zero);
                    self.set(Slot::from(sgpr) + 1, zero);
                }
                RootType::StartInstance => {
                    let v = self.start_instance();
                    self.set(Slot::from(sgpr), v);
                }
                RootType::BaseVertex => {
                    let v = self.first_vertex();
                    self.set(Slot::from(sgpr), v);
                }
                _ => self.set(Slot::from(sgpr), zero),
            }
        }
    }

    /// The draw's first instance, from `b1`.
    fn start_instance(&mut self) -> Value {
        self.bindings_dword(crate::binding::Bindings::START_INSTANCE_DWORD)
    }

    /// The draw's first vertex, from `b1`.
    pub(super) fn first_vertex(&mut self) -> Value {
        self.bindings_dword(crate::binding::Bindings::FIRST_VERTEX_DWORD)
    }

    /// Dword `dword` of `b1`.
    fn bindings_dword(&mut self, dword: u32) -> Value {
        let b1 = self.cbuffer_handle(crate::binding::BINDINGS, crate::binding::Bindings::DWORDS * 4);
        let row = self.i32((dword / 4).into());
        let ret = self.b.module.ty(Type::Struct(Some("dx.types.CBufRet.i32".into()), vec![self.t.i32; 4]));
        let row = self.op_call("dx.op.cbufferLoadLegacy.i32", 59, ret, &[self.t.handle, self.t.i32], RO, &[b1, row]);
        self.b.extract_value(row, dword % 4)
    }

    fn end_prologue(&mut self) {
        let n = self.prologue_index();
        self.exit[n] = self.b.current();
        self.filled[n] = true;
        self.b.br(self.first[0]);
        self.seal_ready();
    }

    /// The test epilogue: each console thread's `dump` registers into `u0, space 100` (see [`translate_dumping`]).
    fn write_dump(&mut self) {
        if self.dump.is_empty() {
            return;
        }
        let m = &mut *self.b.module;
        let bind_ty = m.ty(Type::Struct(Some("dx.types.ResBind".into()), vec![self.t.i32, self.t.i32, self.t.i32, self.t.i8]));
        let props_ty = m.ty(Type::Struct(Some("dx.types.ResourceProperties".into()), vec![self.t.i32, self.t.i32]));
        let int = |m: &mut Module, ty, v| m.constant(Const::Int(ty, v));
        let space = int(m, self.t.i32, DUMP_SPACE.into());
        let bind = vec![int(m, self.t.i32, 0), int(m, self.t.i32, 0), space, int(m, self.t.i8, Class::Uav as i64)];
        let bind = Value::Const(m.constant(Const::Aggregate(bind_ty, bind)));
        let props = vec![int(m, self.t.i32, i64::from(shape::RAW_BUFFER) | 1 << 12), int(m, self.t.i32, 0)];
        let props = Value::Const(m.constant(Const::Aggregate(props_ty, props)));
        let (index, no) = (self.i32(0), self.b.module.i1(false));
        let h =
            self.op_call("dx.op.createHandleFromBinding", 217, self.t.handle, &[bind_ty, self.t.i32, self.t.i1], RN, &[bind, index, no]);
        let uav = self.op_call("dx.op.annotateHandle", 216, self.t.handle, &[self.t.handle, props_ty], RN, &[h, props]);
        if let Some(p) = self.pixel.clone() {
            let (thread, live) = self.dumped_pixel(&p);
            let zero = self.i32(0);
            return self.dump_thread(uav, zero, thread, live, 0);
        }
        if self.vertex.is_some() {
            let thread = self.vertex_input(0);
            let (zero, yes) = (self.i32(0), self.b.module.i1(true));
            return self.dump_thread(uav, zero, thread, yes, 0);
        }
        let axis = self.i32(0);
        let group = self.op_call("dx.op.groupId.i32", 94, self.t.i32, &[self.t.i32], RN, &[axis]);
        let flat = self.op_call("dx.op.flattenedThreadIdInGroup.i32", 96, self.t.i32, &[], RN, &[]);
        let threads = self.i32(self.threads.into());
        let base = self.b.bin(BinOp::Mul, group, threads);
        let subs: &[u8] = if self.layout == Layout::Pairs { &[0, 1] } else { &[0] };
        for &sub in subs {
            let thread = if self.layout == Layout::Pairs {
                let k = self.i32(!31);
                let wave = self.b.bin(BinOp::And, flat, k);
                let wave = self.b.bin(BinOp::Add, wave, wave);
                let off = self.i32(32 * i64::from(sub));
                let t = self.b.bin(BinOp::Add, wave, off);
                self.b.bin(BinOp::Add, t, self.lane)
            } else {
                flat
            };
            let inside = self.b.cmp(Pred::IUlt, thread, threads);
            self.dump_thread(uav, base, thread, inside, sub);
        }
    }

    /// Writes console thread `base + thread`'s dump registers, as pass `sub` holds them, where `inside` holds.
    fn dump_thread(&mut self, uav: Value, base: Value, thread: Value, inside: Value, sub: u8) {
        let (store, next) = (self.b.new_block(), self.b.new_block());
        self.b.cond_br(inside, store, next);
        self.b.at(store);
        let at = self.b.bin(BinOp::Add, base, thread);
        let n = self.i32(self.dump.len() as i64 * 4);
        let at = self.b.bin(BinOp::Mul, at, n);
        for k in 0..self.dump.len() {
            let o = self.dump[k];
            let v = self.with_sub(sub, |cx| cx.slot_of(o).map(|s| cx.get(s))).unwrap_or_else(|| self.i32(0));
            let off = self.i32(4 * k as i64);
            let byte = self.b.bin(BinOp::Add, at, off);
            let (undef, mask) = (self.b.module.undef(self.t.i32), self.b.module.i8(1));
            let params = [&[self.t.handle][..], &[self.t.i32; 6], &[self.t.i8]].concat();
            self.op_call("dx.op.bufferStore.i32", 69, self.t.void, &params, NU, &[uav, byte, undef, v, undef, undef, undef, mask]);
        }
        self.b.br(next);
        self.b.at(next);
    }

    /// The root constant buffer `b<register>, space 0` of `bytes`.
    fn cbuffer_handle(&mut self, register: u32, bytes: u32) -> Value {
        let m = &mut *self.b.module;
        let bind_ty = m.ty(Type::Struct(Some("dx.types.ResBind".into()), vec![self.t.i32, self.t.i32, self.t.i32, self.t.i8]));
        let props_ty = m.ty(Type::Struct(Some("dx.types.ResourceProperties".into()), vec![self.t.i32, self.t.i32]));
        let int = |m: &mut Module, ty, v| m.constant(Const::Int(ty, v));
        let r = i64::from(register);
        let bind = vec![int(m, self.t.i32, r), int(m, self.t.i32, r), int(m, self.t.i32, 0), int(m, self.t.i8, Class::Cbv as i64)];
        let bind = Value::Const(m.constant(Const::Aggregate(bind_ty, bind)));
        let props = vec![int(m, self.t.i32, shape::CBUFFER.into()), int(m, self.t.i32, bytes.into())];
        let props = Value::Const(m.constant(Const::Aggregate(props_ty, props)));
        let index = self.i32(r);
        let no = self.b.module.i1(false);
        let h =
            self.op_call("dx.op.createHandleFromBinding", 217, self.t.handle, &[bind_ty, self.t.i32, self.t.i1], RN, &[bind, index, no]);
        self.op_call("dx.op.annotateHandle", 216, self.t.handle, &[self.t.handle, props_ty], RN, &[h, props])
    }

    fn block(&mut self, i: usize) -> Result<()> {
        self.cur = i;
        self.mode = self.modes.get(i).copied().unwrap_or_default();
        self.b.at(self.first[i]);
        let program = self.program;
        let block = &program.blocks[i];
        self.exec_known = self.exec_facts.entry(i);
        let mut next = block.at;
        for (index, inst) in block.insts.iter().enumerate() {
            self.index = index;
            next += u32::from(inst.words);
            self.next = next;
            let first = self.b.made();
            if let Some(l) = &mut self.lowered {
                l.push(Lowered { at: (i, index), op: inst.op.name(), insts: first..first, parts: Vec::new() });
            }
            let lowered = self.inst(inst);
            let end = self.b.made();
            if let Some(l) = self.lowered.as_mut().and_then(|l| l.last_mut()) {
                l.insts.end = end;
            }
            if let Err(e) = lowered {
                self.refused.add(e);
                self.deferred = None;
                self.sub = 0;
                self.active = None;
                self.narrowed = None;
                self.dpp = None;
                self.sdwa = None;
            }
            self.follow(inst);
            if let Some(known) = &mut self.exec_known {
                known.step(inst, program.wave);
            }
        }
        let pads = self.mesh_pads.get(i).copied().unwrap_or_default();
        match block.term {
            Term::Jump(to) => {
                self.group_barriers(pads[0]);
                self.b.br(self.first[to as usize]);
            }
            Term::Branch { cond, taken, next } => {
                let c = self.cond(cond);
                let both = pads[0].min(pads[1]);
                self.group_barriers(both);
                if pads[0] > both {
                    self.group_barriers_where(c, pads[0] - both);
                } else if pads[1] > both {
                    let yes = self.b.module.i1(true);
                    let not = self.b.bin(BinOp::Xor, c, yes);
                    self.group_barriers_where(not, pads[1] - both);
                }
                let c = self.uniform(c);
                self.b.cond_br(c, self.first[taken as usize], self.first[next as usize]);
            }
            Term::End if let Some(exit) = self.mesh_exit => {
                self.write_dump();
                self.group_barriers(pads[0]);
                self.b.br(self.first[exit]);
            }
            Term::End => {
                self.write_dump();
                if let Some(p) = self.pixel.clone() {
                    self.pixel_epilogue(&p);
                }
                if let Some(v) = self.vertex.clone() {
                    self.vertex_epilogue(&v);
                }
                self.b.ret(None)
            }
        }
        self.exit[i] = self.b.current();
        self.filled[i] = true;
        self.seal_ready();
        Ok(())
    }

    fn cond(&mut self, cond: Cond) -> Value {
        let zero = self.i32(0);
        match cond {
            Cond::Scc1 => self.get(SCC),
            Cond::Scc0 => {
                let scc = self.get(SCC);
                let f = self.b.module.i1(false);
                self.b.cmp(Pred::IEq, scc, f)
            }
            Cond::Vccz | Cond::Vccnz | Cond::Execz | Cond::Execnz => {
                let slot = if matches!(cond, Cond::Vccz | Cond::Vccnz) { VCC } else { EXEC };
                let v = self.tested_mask(slot);
                let pred = if matches!(cond, Cond::Vccz | Cond::Execz) { Pred::IEq } else { Pred::INe };
                self.b.cmp(pred, v, zero)
            }
        }
    }

    fn inst(&mut self, inst: &Inst) -> Result<()> {
        self.active = None;
        self.narrowed = None;
        self.op = inst.op;
        match &inst.fields {
            _ if hwreg::accesses(inst.op) => hwreg::lower(self, inst),
            Fields::Sop2 { .. } | Fields::Sop1 { .. } | Fields::Sopk { .. } | Fields::Sopc { .. } => scalar::lower(self, inst),
            Fields::Sopp { simm16 } if inst.op == Op::SSendmsg && self.mesh_exit.is_some() && *simm16 == mesh::ALLOC_REQ => {
                self.mesh_alloc();
                Ok(())
            }
            Fields::Sopp { .. } => self.sopp(inst.op),
            Fields::Smem(s) => memory::smem(self, inst.op, s),
            Fields::Valu(v) if !vector::once(inst.op) => self.per_lane(|cx| vector::lower(cx, inst.op, v)),
            Fields::Valu(v) => vector::lower(self, inst.op, v),
            Fields::Buf(b) if matches!(inst.op.format(), Format::Mubuf | Format::Mtbuf) => {
                let word3 = self.known_word3.get(&(self.cur, self.index)).copied();
                self.known = word3.map(|w| (Slot::from(b.srsrc) + 3, w));
                self.guard = word3.is_some() && self.guarded.contains(&(self.cur, self.index));
                let bounded = |w: u32| match w >> 28 & 3 {
                    3 => !b.idxen,
                    0 => matches!(b.soffset, Operand::Null | Operand::Int(0)),
                    _ => false,
                };
                self.known_run = self.known_runs.get(&(self.cur, self.index)).copied().filter(|_| word3.is_some_and(bounded));
                let lowered = self.per_lane(|cx| memory::buffer(cx, inst.op, b));
                self.known = None;
                self.known_run = None;
                self.guard = false;
                lowered
            }
            Fields::Flat(f) if inst.op.format() == Format::Global => self.per_lane(|cx| memory::global(cx, inst.op, f)),
            Fields::Mimg(m) => self.per_lane(|cx| images::lower(cx, inst.op, m)),
            Fields::Ds(d) if matches!(inst.op, Op::DsAppend | Op::DsConsume) => lds::counter(self, inst.op, d),
            Fields::Ds(d) => self.per_lane(|cx| lds::lower(cx, inst.op, d)),
            Fields::Exp(e) if self.mesh_exit.is_some() => self.per_lane(|cx| {
                cx.mesh_export(e.target, e.enable, e.src);
                Ok(())
            }),
            Fields::Exp(e) if self.pixel.is_some() || self.vertex.is_some() => self.export(e),
            Fields::Vintrp { vdst, vsrc, attr, chan } if self.pixel.is_some() => self.interp(inst.op, *vsrc, *chan, *attr, *vdst),
            _ => Err(Refusal::Op(inst.op)),
        }
    }

    /// Lowers a per-lane instruction: in pairs once for each of the thread's two console lanes, its writes held until
    /// both have read their sources.
    fn per_lane(&mut self, mut lower: impl FnMut(&mut Self) -> Result<()>) -> Result<()> {
        if self.layout != Layout::Pairs {
            return lower(self);
        }
        self.deferred = Some(Vec::new());
        for sub in 0..2 {
            self.sub = sub;
            self.active = None;
            self.narrowed = None;
            lower(self)?;
        }
        self.sub = 0;
        self.active = None;
        self.narrowed = None;
        for (slot, v) in self.deferred.take().unwrap_or_default() {
            self.set(slot, v);
        }
        Ok(())
    }

    /// A branch condition as the host's compiler can see it is the same in every lane: it is, being scalar state, but
    /// a branch it can't prove uniform it must reconverge, and it gives up on large programs of the console's
    /// multi-exit regions (NVIDIA's with E_OUTOFMEMORY).
    fn uniform(&mut self, c: Value) -> Value {
        let w = self.b.cast(CastOp::ZExt, c, self.t.i32);
        let w = self.op_call("dx.op.waveReadLaneFirst.i32", 118, self.t.i32, &[self.t.i32], NU, &[w]);
        let zero = self.i32(0);
        self.b.cmp(Pred::INe, w, zero)
    }

    /// Program control: branches are the block's terminator, waits and hints have nothing to do on the host.
    fn sopp(&mut self, op: Op) -> Result<()> {
        match op.name() {
            "s_barrier" => {
                let mode = self.i32(1 | 8);
                self.op_call("dx.op.barrier", 80, self.t.void, &[self.t.i32], &[Attr::NoDuplicate, Attr::NoUnwind], &[mode]);
                Ok(())
            }
            "s_branch" | "s_cbranch_scc0" | "s_cbranch_scc1" | "s_cbranch_vccz" | "s_cbranch_vccnz" | "s_cbranch_execz"
            | "s_cbranch_execnz" | "s_endpgm" | "s_nop" | "s_waitcnt" | "s_waitcnt_depctr" | "s_clause" | "s_inst_prefetch"
            | "s_code_end" | "s_sleep" | "s_setprio" | "s_icache_inv" | "s_ttracedata" | "s_ttracedata_imm" | "s_wait_idle"
            | "s_incperflevel" | "s_decperflevel" => Ok(()),
            _ => Err(Refusal::Op(op)),
        }
    }

    // Values.

    pub fn i32(&mut self, v: i64) -> Value {
        self.b.module.i32(v)
    }

    pub fn i64(&mut self, v: i64) -> Value {
        self.b.module.int_const(64, v)
    }

    pub fn f32(&mut self, v: f32) -> Value {
        self.b.module.f32(v)
    }

    pub fn f64(&mut self, v: f64) -> Value {
        let ty = self.f64_ty();
        Value::Const(self.b.module.constant(Const::Float(ty, v.to_bits())))
    }

    pub fn op_call(&mut self, name: &str, opcode: i64, ret: TypeId, params: &[TypeId], attrs: &[Attr], args: &[Value]) -> Value {
        let mut types = vec![self.t.i32];
        types.extend_from_slice(params);
        let f = self.b.module.declare(name, ret, &types, attrs);
        let mut all = vec![self.i32(opcode)];
        all.extend_from_slice(args);
        self.b.call(f, all)
    }

    /// The 32-bit ballot of a per-lane bit.
    pub fn ballot(&mut self, bit: Value) -> Value {
        let four = self.b.module.ty(Type::Struct(Some("dx.types.fouri32".into()), vec![self.t.i32; 4]));
        let r = self.op_call("dx.op.waveActiveBallot", 116, four, &[self.t.i1], NU, &[bit]);
        self.b.extract_value(r, 0)
    }

    /// The 32 bits of the lane mask at `slot` for the lanes this thread runs now: its half's, or in pairs its pass's.
    pub fn own_mask(&mut self, slot: Slot) -> Value {
        match (self.layout, self.half) {
            (Layout::Halves, Some(h)) => {
                let lo = self.get(slot);
                let hi = self.get(slot + 1);
                self.b.select(h, hi, lo)
            }
            (Layout::Pairs, _) => self.get(slot + Slot::from(self.sub)),
            _ => self.get(slot),
        }
    }

    /// The mask a branch or a VCCZ/EXECZ source tests for being empty: the whole console wave's in pairs.
    fn tested_mask(&mut self, slot: Slot) -> Value {
        if !matches!(self.layout, Layout::Pairs | Layout::Lower) {
            return self.own_mask(slot);
        }
        let lo = self.get(slot);
        let hi = self.get(slot + 1);
        self.b.bin(BinOp::Or, lo, hi)
    }

    /// Writes this thread's ballot as its lanes' bits of the lane mask at `slot`: in halves, the other half's bits
    /// zero; in pairs, the pass's slot.
    fn set_mask(&mut self, slot: Slot, ballot: Value) {
        match (self.layout, self.half) {
            (Layout::Halves, Some(h)) => {
                let zero = self.i32(0);
                let lo = self.b.select(h, zero, ballot);
                let hi = self.b.select(h, ballot, zero);
                self.set(slot, lo);
                self.set(slot + 1, hi);
            }
            (Layout::Pairs, _) => self.set(slot + Slot::from(self.sub), ballot),
            (Layout::Lower, _) => {
                let zero = self.i32(0);
                self.set(slot, ballot);
                self.set(slot + 1, zero);
            }
            _ => self.set(slot, ballot),
        }
    }

    /// A lane-mask source: the 32 bits of it for the lanes this thread runs now.
    pub fn mask_src(&mut self, o: Operand) -> Result<Value> {
        if let Some(slot) = self.slot_of(o) {
            return Ok(self.own_mask(slot));
        }
        if self.layout == Layout::Wave32 {
            return self.src(o);
        }
        let v = self.src64(o, true)?;
        let (lo, hi) = self.split(v);
        Ok(match (self.layout, self.half) {
            (Layout::Halves, Some(h)) => self.b.select(h, hi, lo),
            _ if self.sub == 1 => hi,
            _ => lo,
        })
    }

    /// A lane-mask destination: this host wave's ballot.
    pub fn mask_dst(&mut self, o: Operand, ballot: Value) -> Result<()> {
        match o {
            Operand::Null => Ok(()),
            _ => {
                let slot = self.slot_of(o).ok_or(Refusal::Form(self.op, "a special destination"))?;
                self.set_mask(slot, ballot);
                Ok(())
            }
        }
    }

    pub fn lane(&self) -> Value {
        self.lane
    }

    pub fn lane_bit(&self) -> Value {
        self.lane_bit
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// In pairs, which of the thread's two console lanes the vector pass is for (0 the lower half's).
    pub fn sub(&self) -> u8 {
        self.sub
    }

    /// Runs `f` for the vector pass of console lane `l + 32 * sub` (pairs only).
    pub fn with_sub<T>(&mut self, sub: u8, f: impl FnOnce(&mut Self) -> T) -> T {
        let (old, old_active, old_narrowed) = (self.sub, self.active.take(), self.narrowed.take());
        self.sub = sub;
        let r = f(self);
        (self.sub, self.active, self.narrowed) = (old, old_active, old_narrowed);
        r
    }

    /// The slot of `v[n]` for the vector pass being written.
    pub fn vgpr(&self, n: u8) -> Slot {
        VGPR + 256 * Slot::from(self.sub) + Slot::from(n)
    }

    /// Whether this lane is in EXEC, for the current instruction.
    pub fn active(&mut self) -> Value {
        if let Some(a) = self.active {
            return a;
        }
        let exec = self.own_mask(EXEC);
        let bit = self.b.bin(BinOp::And, exec, self.lane_bit);
        let zero = self.i32(0);
        let a = self.b.cmp(Pred::INe, bit, zero);
        self.active = Some(a);
        a
    }

    /// Leaves the lanes where `on` is false unwritten by the current instruction.
    pub fn narrow(&mut self, on: Value) {
        let a = self.active();
        self.active = Some(self.b.bin(BinOp::And, a, on));
        self.narrowed = Some(match self.narrowed {
            Some(n) => self.b.bin(BinOp::And, n, on),
            None => on,
        });
    }

    /// `i64` and `double` are interned when first used: their presence sets shader flags.
    pub fn i64_ty(&mut self) -> TypeId {
        self.b.module.int(64)
    }

    pub fn f64_ty(&mut self) -> TypeId {
        self.b.module.ty(Type::Double)
    }

    pub fn zext(&mut self, v: Value, to: TypeId) -> Value {
        self.b.cast(CastOp::ZExt, v, to)
    }

    pub fn bitcast(&mut self, v: Value, to: TypeId) -> Value {
        self.b.cast(CastOp::BitCast, v, to)
    }

    /// `(hi << 32) | lo`.
    pub fn join(&mut self, lo: Value, hi: Value) -> Value {
        let i64_ty = self.i64_ty();
        let lo = self.zext(lo, i64_ty);
        let hi = self.zext(hi, i64_ty);
        let k = self.i64(32);
        let hi = self.b.bin(BinOp::Shl, hi, k);
        self.b.bin(BinOp::Or, hi, lo)
    }

    pub fn split(&mut self, v: Value) -> (Value, Value) {
        let lo = self.b.cast(CastOp::Trunc, v, self.t.i32);
        let k = self.i64(32);
        let hi = self.b.bin(BinOp::LShr, v, k);
        let hi = self.b.cast(CastOp::Trunc, hi, self.t.i32);
        (lo, hi)
    }

    // Operands.

    fn slot_of(&self, o: Operand) -> Option<Slot> {
        match o {
            Operand::Sgpr(_) | Operand::VccLo | Operand::VccHi | Operand::Ttmp(_) | Operand::M0 | Operand::ExecLo | Operand::ExecHi => {
                Some(o.code())
            }
            Operand::Vgpr(n) => Some(self.vgpr(n)),
            _ => None,
        }
    }

    /// A 32-bit source.
    pub fn src(&mut self, o: Operand) -> Result<Value> {
        if let Some(slot) = self.slot_of(o) {
            return Ok(self.get(slot));
        }
        Ok(match o {
            Operand::Null => self.i32(0),
            Operand::Int(n) => self.i32(n.into()),
            Operand::Float(f) => self.i32(f.value().to_bits().into()),
            Operand::Literal(v) => self.i32(v.into()),
            Operand::Scc => {
                let scc = self.get(SCC);
                self.zext(scc, self.t.i32)
            }
            Operand::Vccz | Operand::Execz => {
                let v = self.tested_mask(if o == Operand::Vccz { VCC } else { EXEC });
                let zero = self.i32(0);
                let z = self.b.cmp(Pred::IEq, v, zero);
                self.zext(z, self.t.i32)
            }
            _ => return Err(Refusal::Form(self.op, "a special source")),
        })
    }

    /// A 64-bit source: a register pair, or a constant. Inline integers sign-extend; a literal sign-extends for signed
    /// operations and zero-extends otherwise; inline floats are doubles.
    pub fn src64(&mut self, o: Operand, signed: bool) -> Result<Value> {
        if let Some(slot) = self.slot_of(o) {
            let lo = self.get(slot);
            let hi = self.get(slot + 1);
            return Ok(self.join(lo, hi));
        }
        Ok(match o {
            Operand::Null => self.i64(0),
            Operand::Int(n) => self.i64(n.into()),
            Operand::Float(f) => self.i64(f64::from(f.value()).to_bits() as i64),
            Operand::Literal(v) if signed => self.i64(i64::from(v as i32)),
            Operand::Literal(v) => self.i64(v.into()),
            _ => {
                let v = self.src(o)?;
                let i64_ty = self.i64_ty();
                self.zext(v, i64_ty)
            }
        })
    }

    /// Writes a scalar destination; the null register drops it.
    pub fn dst(&mut self, o: Operand, v: Value) -> Result<()> {
        match o {
            Operand::Null => Ok(()),
            _ => {
                let slot = self.slot_of(o).ok_or(Refusal::Form(self.op, "a special destination"))?;
                self.set(slot, v);
                Ok(())
            }
        }
    }

    pub fn dst64(&mut self, o: Operand, v: Value) -> Result<()> {
        let (lo, hi) = self.split(v);
        match o {
            Operand::Null => Ok(()),
            _ => {
                let slot = self.slot_of(o).ok_or(Refusal::Form(self.op, "a special destination"))?;
                self.set(slot, lo);
                self.set(slot + 1, hi);
                Ok(())
            }
        }
    }

    /// Writes `v[n]` in the lanes EXEC enables, into the part SDWA selects; where EXEC is whole, in every lane the
    /// instruction writes.
    pub fn vdst(&mut self, n: u8, v: Value) {
        let whole = self.exec_known.as_ref().is_some_and(|k| k.whole(self.exec_facts.quiet));
        let keep = if whole { self.narrowed } else { Some(self.active()) };
        let slot = self.vgpr(n);
        let old = (keep.is_some() || self.sdwa.is_some()).then(|| self.get(slot));
        let v = match (self.sdwa, old) {
            (Some(s), Some(old)) => vector::sdwa_dst(self, s, v, old),
            _ => v,
        };
        let v = match (keep, old) {
            (Some(keep), Some(old)) => self.b.select(keep, v, old),
            _ => v,
        };
        self.set(slot, v);
    }
}
