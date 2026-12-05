//! Images (MIMG), heap-indexed (`crate::binding`): an image's T# is traced to the scalar load that read it from a table
//! or heap root parameter, or to the loads that did on different paths, whose place the translation follows as the
//! program runs ([`super::descriptors`], [`Place`]), and the image is reached as `ResourceDescriptorHeap[r]`, `r` read
//! from the resource remap once per wave (`WaveReadLaneFirst`: its index comes from SGPRs, so it is the same in every
//! lane), and the write view from the same remap entry's second dword. A T# traced anywhere else is refused by name: an image has no
//! memory-addressed form, and one the code builds from constants would need a view the host makes from its words at
//! pipeline creation (a null descriptor, all zeros, one that reads 0 and drops writes).
//!
//! `image_load` and `image_load_mip` read the read view and `image_store` and the 32-bit image atomics write the write
//! view, of 1D, 2D, 3D and 1D and 2D array images; the T#'s DST_SEL is the read view's mapping. A load from an image
//! the program also writes reads the write view instead (a typed UAV load, so the program needs the host's additional
//! typed UAV load formats), its channels picked by DST_SEL in the shader, since a write view has no mapping; where a
//! load's descriptor can't be told apart from a store's as the program is translated, it is as the program runs
//! ([`bind`]). The samples (`image_sample`, `_b`, `_d`, `_l`, `_lz`, and compared, `_c`, from the quad's derivatives,
//! at level 0 or at a level) sample the read view with an S# from a table or sampler heap through the sampler remap, or
//! a static sampler: one the code builds from constants, placed by the caller. Derivatives across the quad are a pixel
//! program's, or a compute program's: its host group is whole waves in a row, so shader model 6.6's quads of four
//! threads in a row are the console's quads of lanes 4k to 4k + 3, in every layout. A compared sample at a level is
//! `SampleCmpLevel`, which takes shader model 6.7 and the host's advanced texture operations. A cube image is sampled
//! through a cube-array view (every cube T# is one on the host) at the direction its face and face coordinates name
//! ([`cube_direction`]). An integer format has no filtering on the host, so a sample of one reads the texel under its
//! coordinates, clamped (`Translated::samples` counts samples), and a compared or cube sample of one reads 0; a write
//! view has no sampling, so a sample through one is filtered in the shader ([`Filter`]), one from the quad's
//! derivatives at the level they pick from the read view, every lane of a quad taking the read view where one does, one
//! from derivatives the program gives at the level they pick by the texture unit's model ([`derived_level`]), and
//! a compared one as D3D's comparison filter does: each texel compared, a UNORM one as its integers ([`Against`]), and
//! then the results filtered, and a cube's, compared or not, through its write view, a 2D array of six faces a cube,
//! across the faces' edges and corners by the D3D11.3 and Vulkan rule the Core follows for the console's cube wrap,
//! unverified against RDNA2 hardware, as is the clamp of face coordinates outside [1, 2] to the face ([`seamless`]), or
//! each face alone where the S# disables the wrap ([`filtered_cube`]). A cube sample that falls back to the read view
//! is always seamless, as D3D12 has no non-seamless cubes, so DISABLE_CUBE_WRAP takes effect on the write view only. A
//! cube's implicit level comes from the host's derivatives of the 3D direction, which at a face's seams differ from the
//! console's of s and t; the WARP case doesn't check the magnifying or minifying filter implicit cube samples pick, its
//! sampler bilinear both ways. The gathers at level 0 or at a level (`image_gather4_lz`, `_l`, compared too, each with
//! texel offsets `_o`) gather one channel of a 2D image's or 2D array's read view (`TextureGather`, `TextureGatherCmp`
//! with the S# itself, the offsets 6-bit signed as D3D's programmable gather offsets are; a compared gather of an
//! integer format gives 0, as the host compares floats only); one told apart from a store's T# as the program runs
//! gathers, at the store's slot, the write view's four texels in the shader as a bilinear sample's at level 0 would
//! read them, with the S#'s addressing, border colour and comparison. The host gathers from the view's first level
//! only, so a gather whose level is the constant 0 ([`level_is_zero`]) is lowered as the host's gather, and one at
//! another level loads the same four texels from the read view's level nearest it ([`gather_mip`]), moved by its texel
//! offsets, with the S#'s addressing, border colour and comparison, as a store's gather does from its write view.
//! `image_get_resinfo` reads no view: it works the size out from the T#'s own fields in SGPRs ([`resinfo`]), and
//! `image_get_lod` reads none either: it works the level out in the shader from the quad's derivatives, the T#'s size
//! and the S#'s and T#'s clamps ([`lod_query`]). A view's
//! component type has to match its format's, which is only known when the shader runs, so each access branches on the
//! T#'s number format (in the SGPRs the load filled, its class looked up in one table, [`number_class`]): UINT and SINT
//! formats go through an integer view, every other format through a float one (a float image's atomics as
//! compare-exchanges), but where the code shows the type the title declared the image with ([`classes`]). A load gives the channels `dmask` picks,
//! in order, to `v[vdata]` on, and a store writes the ones it picks, the rest 0; with D16 16 bits each, two to a VGPR,
//! and with A16 the address likewise, all but its leading VGPRs: texel offsets, a reference and derivatives stay
//! 32-bit (16-bit derivatives are the `_g16` forms, as LLVM lowers them on targets that have those) and a bias is a
//! half in its own VGPR's low half. A compared sample's one result is each channel it picks. Refused by name:
//! `image_load_mip` from an image the program also stores to or may (a write view is one mip), a sample from an image
//! the program also stores to, a compared sample with a bias or derivatives or one with texel offsets from one a store
//! may reach through another descriptor, a gather from one it also stores to, a gather
//! with texel offsets from one a store may reach through another descriptor, a gather of other than one channel, at a
//! level other than the constant 0 of a cube or from an image a store may reach, at a level from
//! derivatives or a bias, a sample with texel offsets, a compared
//! sample with a bias or derivatives (shader model 6.8), a load beside
//! a store through a T# at an SGPR offset, loads and stores of cube images and every access to a multisampled one, TFE
//! and LWE, 64-bit and D16 atomics, and the atomics DXIL has no operation for (`inc`, `dec` and the float ones).

use std::collections::HashMap;

use super::descriptors::{Address, Bank, Follows, Origin, constant, follow, trace};
use super::formats::{LAST, SINT, UINT, UNORM, element, format};
use super::{Ctx, NU, PlaceSampler, RN, RO, Refusal, Result, Slot, Type, Value};
use crate::binding::{CONSTANT_TABLES, ConstantTable, MAX_TABLES, PLAIN_SAMPLERS, RESOURCE_STRIDE, SAMPLER_STRIDE};
use crate::container::HwStage;
use crate::container::NativeProgram;
use crate::container::native::RootType;
use crate::dxil::entry::shape;
use crate::dxil::{BinOp, CastOp, Const, Pred};
use crate::ir::BlockId;
use crate::ir::effects::{Reg, address_count, effects};
use crate::ir::sources::{Source, Sources};
use crate::isa::{Fields, Mimg, Op, Operand};

/// Why a static sampler is refused where the host can't place it, which may change from one creation to the next.
pub(super) const UNPLACED: &str = "a static sampler the host can't make";

/// Where an image instruction's T# is, and which of the image's views it goes through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Bound {
    pub place: Place,
    pub view: View,
    /// A sample's or a gather's S#.
    pub sampler: Option<SamplerAt>,
    /// Whether it is a gather.
    pub gather: bool,
    /// The views by number class it branches to ([`classes`]).
    pub classes: &'static [u32],
}

/// Every image instruction's [`Bound`], by block and index.
pub(super) type Bounds = HashMap<(usize, usize), Bound>;

/// Where a descriptor read from a table or heap is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Place {
    /// Root slot `k`'s table or heap, `offset` bytes in, plus the SGPR offset of the load at `load` (block and index)
    /// when it has one.
    At { k: u32, offset: i64, load: Option<(usize, usize)> },
    /// Whichever load reached it as the program runs ([`Origin::Followed`]): its remap position is in the shadow
    /// register `shadow`, from loads through root slots `ks`, at the root slots and byte offsets `at` where no load
    /// has an SGPR offset.
    Followed { shadow: Slot, ks: Vec<u32>, at: Option<Vec<(u32, i64)>> },
}

impl Place {
    /// The root slots it may be read through.
    pub fn slots(&self) -> Vec<u32> {
        match self {
            Place::At { k, .. } => vec![*k],
            Place::Followed { ks, .. } => ks.clone(),
        }
    }

    /// Every root slot and constant byte offset it may be at, where none is at an SGPR offset.
    fn candidates(&self) -> Option<Vec<(u32, i64)>> {
        match self {
            Place::At { k, offset, load: None } => Some(vec![(*k, *offset)]),
            Place::At { .. } => None,
            Place::Followed { at, .. } => at.clone(),
        }
    }
}

/// Where a sample's S# is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SamplerAt {
    /// Read from a table or sampler heap: `SamplerDescriptorHeap[sampler_remap[tables[k] + slot]]`.
    Heap(Place),
    /// Constant in the code, as a static sampler compiles: the host sampler at this `SamplerDescriptorHeap` index, and
    /// the S#'s words.
    Static(u32, [u32; 4]),
}

/// The view an image instruction goes through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum View {
    Read,
    /// A store, or a load from the same descriptor as a store.
    Write,
    /// The write view when the T#'s console slot is one of these stores' (root slot and byte offset) as the program
    /// runs, else the read view.
    WriteIfStoredAt(Vec<(u32, i64)>),
}

/// DXIL's component types for a view's properties.
const F32: u32 = 9;
const I32: u32 = 4;
const U32: u32 = 5;

/// Every view a T#'s number class may need, in class order (0 float, 1 UINT, 2 SINT, as [`number_class`] reads it).
const CLASSES: [u32; 3] = [F32, U32, I32];

/// The number class (as [`number_class`] reads it) whose view has component type `ty`.
fn class_of(ty: u32) -> i64 {
    CLASSES.iter().position(|&c| c == ty).expect("a class's component type") as i64
}

/// The operations this module takes.
fn taken(op: Op) -> bool {
    matches!(op.name(), "image_load" | "image_load_mip" | "image_store") || sampling(op).is_some() || atomic(op).is_some()
}

/// How a sample or gather picks its level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lod {
    /// From the coordinates' derivatives across the quad (`image_sample`), plus a bias (`_b`).
    Implicit { bias: bool },
    /// From derivatives the program gives (`_d`).
    Gradients,
    /// Level 0 (`_lz`).
    Zero,
    /// A level the program gives after the coordinates (`_l`).
    Level,
}

/// What a sample or gather does, from its name: `image_sample` or `image_gather4`, then `_c` (it compares with a
/// reference), the level (none, `_b`, `_d`, `_l`, `_lz`), `_cl` (a level clamp) and `_o` (texel offsets). The address
/// holds, in order, the offsets, the bias, the reference, the derivatives (x then y, a value per spatial coordinate),
/// the coordinates, and the level or the clamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sampling {
    lod: Lod,
    compare: bool,
    offset: bool,
    /// A gather of one channel's four texels, not a filtered sample.
    gather: bool,
    /// The level is clamped to at least a value the program gives after the coordinates (`_cl`).
    clamp: bool,
}

/// The forms this module recognises; the rest (`_cd`, `_g16`, `gather4h`) are other operations to it.
fn sampling(op: Op) -> Option<Sampling> {
    let name = op.name();
    let (gather, rest) = match name.strip_prefix("image_gather4") {
        Some(rest) => (true, rest),
        None => (false, name.strip_prefix("image_sample")?),
    };
    let mut parts: Vec<&str> = rest.split('_').filter(|p| !p.is_empty()).collect();
    let offset = parts.last() == Some(&"o");
    if offset {
        parts.pop();
    }
    let clamp = parts.last() == Some(&"cl");
    if clamp {
        parts.pop();
    }
    let compare = parts.first() == Some(&"c");
    if compare {
        parts.remove(0);
    }
    let lod = match parts[..] {
        [] => Lod::Implicit { bias: false },
        ["b"] => Lod::Implicit { bias: true },
        ["d"] => Lod::Gradients,
        ["lz"] => Lod::Zero,
        ["l"] => Lod::Level,
        _ => return None,
    };
    Some(Sampling { lod, compare, offset, gather, clamp })
}

/// `image_sample_lz`, `image_sample_l`, `image_sample`, `image_sample_b` and `image_sample_d`, and the compared
/// `image_sample_c_lz`, `image_sample_c_l` and `image_sample_c`: the samples a write view's texels are filtered in the
/// shader for ([`Filter`]), those from the quad's derivatives at the level they pick from the read view and
/// `image_sample_d` at the one [`derived_level`] works out from its own.
const PLAIN_LZ: Sampling = Sampling { lod: Lod::Zero, compare: false, offset: false, gather: false, clamp: false };
const PLAIN_L: Sampling = Sampling { lod: Lod::Level, ..PLAIN_LZ };
const PLAIN: Sampling = Sampling { lod: Lod::Implicit { bias: false }, ..PLAIN_LZ };
const PLAIN_B: Sampling = Sampling { lod: Lod::Implicit { bias: true }, ..PLAIN_LZ };
const PLAIN_D: Sampling = Sampling { lod: Lod::Gradients, ..PLAIN_LZ };
const COMPARED_LZ: Sampling = Sampling { compare: true, ..PLAIN_LZ };
const COMPARED_L: Sampling = Sampling { compare: true, ..PLAIN_L };
const COMPARED: Sampling = Sampling { compare: true, ..PLAIN };

/// What a 32-bit image atomic does: DXIL's `AtomicBinOp` code, and whether its operand is negated first (`sub` as an
/// add), or a compare-swap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Atomic {
    Bin(i64, bool),
    CmpSwap,
}

fn atomic(op: Op) -> Option<Atomic> {
    let bin = |code, negate| Some(Atomic::Bin(code, negate));
    match op.name().strip_prefix("image_atomic_")? {
        "add" => bin(0, false),
        "sub" => bin(0, true),
        "and" => bin(1, false),
        "or" => bin(2, false),
        "xor" => bin(3, false),
        "smin" => bin(4, false),
        "smax" => bin(5, false),
        "umin" => bin(6, false),
        "umax" => bin(7, false),
        "swap" => bin(8, false),
        "cmpswap" => Some(Atomic::CmpSwap),
        _ => None,
    }
}

/// Whether an image instruction writes its image: a store or an atomic.
pub(super) fn writes(op: Op) -> bool {
    op == Op::ImageStore || atomic(op).is_some()
}

fn is_sample(op: Op) -> bool {
    sampling(op).is_some_and(|s| !s.gather)
}

fn is_gather(op: Op) -> bool {
    sampling(op).is_some_and(|s| s.gather)
}

/// Whether an image instruction reads an S#: a sample or a gather.
pub(super) fn reads_sampler(op: Op) -> bool {
    sampling(op).is_some()
}

/// The T# of every image instruction this module takes, by block and index, and what following the descriptors chosen
/// as the program runs takes; refuses one that isn't heap-indexed. A load goes through the write view when every place
/// its T# may be is a constant offset of a root slot one store's may be at, and through the read view when every place the
/// load's may be is a different constant offset of the root slot of every place each store's may be. Otherwise
/// (another root slot, which may reach the same heap, an SGPR offset or a T# followed as the program runs) the two are
/// told apart as the program runs, by console slot: the same slot is the same descriptor, and a store followed from
/// several loads is at any of their places. Two descriptors of one image that a dispatch reads and writes are a hazard
/// D3D12 forbids, so a different slot reads the read view. A store at an SGPR offset can't be compared from a load, so
/// a load beside one is refused by name, as is a mip load that may read the write view (it is one mip). A
/// sample from the same constant descriptor as a store is refused by name. One told apart as the program runs samples
/// the read view, or at the store's slot filters the write view's texels in the shader as its S# says as the program runs
/// ([`Filter`]), so it must be `image_sample_lz`, `image_sample_l`, `image_sample` or `image_sample_b` (whose level is
/// the one its derivatives pick from the read view), `image_sample_d` (at the level [`derived_level`] works out from
/// the derivatives it gives), or `image_sample_c_lz`, `image_sample_c_l` or `image_sample_c`;
/// others are refused by name. Its S# is constant (a static sampler, which `statics` places on the host) or read from a
/// table or a sampler heap, by one load or followed. A T# or S# may be read from a table whose address the program
/// takes from root constants: those are returned too, each once ([`ConstantTable`]).
pub(super) fn bind(
    sources: &Sources,
    native: &NativeProgram,
    statics: &mut PlaceSampler<'_>,
    apart: bool,
) -> Result<(Bounds, Follows, Vec<ConstantTable>)> {
    let mut several = Vec::new();
    loop {
        let mut traced = Traced { several, ..Traced::default() };
        match bind_with(sources, native, statics, apart, &mut traced) {
            Err(Refusal::Form(_, why)) if why == SEVERAL => several = traced.several,
            r => return r.map(|found| (found, traced.follows, traced.tables)),
        }
    }
}

/// The image pairs ([`super::ImagePair`]) a read's [`Bound`] makes: its place with each store's, where the read checks
/// them as it runs and its own place is fixed.
pub(super) fn pairs(b: &Bound) -> Vec<super::ImagePair> {
    let (View::WriteIfStoredAt(stores), Some(mine)) = (&b.view, b.place.candidates()) else { return Vec::new() };
    mine.iter().flat_map(|&read| stores.iter().map(move |&store| super::ImagePair { read, store })).collect()
}

/// [`bind`], with the tables of the parameters `traced.several` names at their constants' entries; with `apart`, a read
/// at fixed places beside stores at fixed places reads its own view.
fn bind_with(
    sources: &Sources,
    native: &NativeProgram,
    statics: &mut PlaceSampler<'_>,
    apart: bool,
    traced: &mut Traced,
) -> Result<Bounds> {
    let mut found = Vec::new();
    let readers = Readers::new(sources);
    for (b, block) in sources.program.blocks.iter().enumerate() {
        for (i, inst) in block.insts.iter().enumerate() {
            let Fields::Mimg(m) = &inst.fields else { continue };
            if !taken(inst.op) {
                continue;
            }
            let dwords = if m.r128 { 4 } else { 8 };
            let origin = trace(sources, native, b as u32, i, m.srsrc, dwords);
            if matches!(origin, Origin::Other(_))
                && let Some(words) = constant(sources, b as u32, i, m.srsrc, dwords)
            {
                let why = if words.iter().all(|&w| w == 0) { NULL_T } else { CONSTANT_T };
                return Err(Refusal::Form(inst.op, why));
            }
            let place = place_of(native, origin, m.srsrc, Bank::Resource, traced).map_err(|why| Refusal::Form(inst.op, why))?;
            let view = if writes(inst.op) { View::Write } else { View::Read };
            let sampler = match reads_sampler(inst.op) {
                true => Some(sampler_of(sources, native, (b, i), inst.op, m.ssamp, statics, traced)?),
                false => None,
            };
            let classes = classes(sources, &readers, (b, i), inst.op, m);
            found.push(((b, i), inst.op, Bound { place, view, sampler, gather: is_gather(inst.op), classes }));
        }
    }
    let stores: Vec<Bound> = found.iter().filter(|(_, op, _)| writes(*op)).map(|(_, _, b)| b.clone()).collect();
    for (_, op, at) in &mut found {
        if writes(*op) {
            continue;
        }
        let mine = at.place.candidates();
        let differ = |s: &Bound| match (&mine, s.place.candidates()) {
            (Some(mine), Some(theirs)) => mine.iter().all(|&(k, o)| theirs.iter().all(|&(tk, to)| tk == k && to != o)),
            _ => false,
        };
        let maybe: Vec<&Bound> = stores.iter().filter(|s| !differ(s)).collect();
        let among = |s: &Bound| match (&mine, s.place.candidates()) {
            (Some(mine), Some(theirs)) => mine.iter().all(|m| theirs.contains(m)),
            _ => false,
        };
        at.view = if maybe.iter().any(|s| among(s)) {
            View::Write
        } else if maybe.is_empty() {
            View::Read
        } else if let Some(stores) = maybe.iter().map(|s| s.place.candidates()).collect::<Option<Vec<_>>>() {
            if apart && mine.is_some() { View::Read } else { View::WriteIfStoredAt(stores.concat()) }
        } else if maybe.iter().any(|s| matches!(s.place, Place::Followed { .. })) {
            return Err(Refusal::Form(*op, "a load beside a store through a T# chosen as the program runs at an SGPR offset"));
        } else {
            return Err(Refusal::Form(*op, "a load beside a store through a T# at an SGPR offset"));
        };
        match at.view {
            View::Write if *op == Op::ImageLoadMip => {
                return Err(Refusal::Form(*op, "a mip load from an image the program also stores to"));
            }
            View::Write if is_gather(*op) => {
                return Err(Refusal::Form(*op, "a gather from an image the program also stores to"));
            }
            View::WriteIfStoredAt(_) if sampling(*op).is_some_and(|s| s.gather && s.offset) => {
                return Err(Refusal::Form(*op, "a gather with texel offsets from an image a store may reach through another descriptor"));
            }
            View::Write if is_sample(*op) => {
                return Err(Refusal::Form(*op, "a sample from an image the program also stores to"));
            }
            View::WriteIfStoredAt(_) if sampling(*op).is_some_and(|s| s.clamp) => {
                return Err(Refusal::Form(*op, CLAMP_BESIDE_REFUSED));
            }
            View::WriteIfStoredAt(_)
                if is_sample(*op)
                    && !matches!(
                        sampling(*op),
                        Some(PLAIN_LZ | PLAIN_L | PLAIN | PLAIN_B | PLAIN_D | COMPARED_LZ | COMPARED_L | COMPARED)
                    ) =>
            {
                return Err(Refusal::Form(*op, BESIDE_REFUSED));
            }
            _ => {}
        }
    }
    Ok(found.into_iter().map(|(at, _, b)| (at, b)).collect())
}

/// The instructions that read each VGPR, by block and index; none where any instruction reads registers by an index,
/// which hides what it reads.
struct Readers(Option<HashMap<u8, Vec<(usize, usize)>>>);

impl Readers {
    fn new(sources: &Sources) -> Readers {
        let mut readers: HashMap<u8, Vec<(usize, usize)>> = HashMap::new();
        for (b, block) in sources.program.blocks.iter().enumerate() {
            for (i, inst) in block.insts.iter().enumerate() {
                let e = effects(inst, sources.program.wave);
                if e.indexed {
                    return Readers(None);
                }
                for r in e.reads {
                    if let Reg::V(v) = r {
                        readers.entry(v).or_default().push((b, i));
                    }
                }
            }
        }
        Readers(Some(readers))
    }
}

/// The views by number class (DXIL component types) the access at `at` branches to: one where the title's declared
/// type shows in the code around it, else all three, picked by the T#'s format as the shader runs. A load whose every
/// result dword is read, and only by integer to float conversions, was declared integer: unsigned where they are all
/// `_u32` or `_u16` ones, signed where they are all `_i32` or `_i16` ones, and either (picked as the shader runs) where
/// they mix or read bytes. A store whose every stored dword is written by a conversion to one type was declared that
/// type. Anything else (moves, arithmetic and bitwise operations, which `asuint` and `asfloat` leave in either type,
/// a result no instruction reads, D16 data) branches on all three; so do samples, gathers and atomics.
fn classes(sources: &Sources, readers: &Readers, at: (usize, usize), op: Op, m: &Mimg) -> &'static [u32] {
    let found = match op {
        Op::ImageLoad | Op::ImageLoadMip if !m.d16 => used_as(sources, readers, at, m),
        Op::ImageStore if !m.d16 => stored_as(sources, at, m),
        _ if std::env::var_os("XSEMU_COMPILE_FLOATS").is_some()
            && (op.name().starts_with("image_sample") || op.name().starts_with("image_gather")) =>
        {
            Some(&CLASSES[..1])
        }
        _ => None,
    };
    found.unwrap_or(&CLASSES)
}

fn used_as(sources: &Sources, readers: &Readers, at: (usize, usize), m: &Mimg) -> Option<&'static [u32]> {
    let readers = readers.0.as_ref()?;
    let load = Source::At(at.0 as BlockId, at.1);
    let (mut unsigned, mut signed) = (true, true);
    for c in 0..m.dmask.count_ones() as u8 {
        let v = m.vdata.checked_add(c)?;
        let mut read = false;
        for &(b, i) in readers.get(&v).into_iter().flatten() {
            if !sources.definitions(b as BlockId, i, Reg::V(v))?.contains(&load) {
                continue;
            }
            let (u, s) = match sources.program.blocks[b].insts[i].op.name() {
                "v_cvt_f32_u32" | "v_cvt_f64_u32" | "v_cvt_f16_u16" => (true, false),
                "v_cvt_f32_i32" | "v_cvt_f64_i32" | "v_cvt_f16_i16" => (false, true),
                "v_cvt_f32_ubyte0" | "v_cvt_f32_ubyte1" | "v_cvt_f32_ubyte2" | "v_cvt_f32_ubyte3" => (false, false),
                _ => return None,
            };
            (unsigned, signed, read) = (unsigned && u, signed && s, true);
        }
        if !read {
            return None;
        }
    }
    Some(match (unsigned, signed) {
        (true, false) => &[U32],
        (false, true) => &[I32],
        _ => &[U32, I32],
    })
}

fn stored_as(sources: &Sources, at: (usize, usize), m: &Mimg) -> Option<&'static [u32]> {
    let mut class: Option<&'static [u32]> = None;
    for c in 0..m.dmask.count_ones() as u8 {
        let v = m.vdata.checked_add(c)?;
        for source in sources.definitions(at.0 as BlockId, at.1, Reg::V(v))? {
            let Source::At(b, i) = source else { return None };
            let inst = &sources.program.blocks[b as usize].insts[i];
            if let Fields::Valu(valu) = &inst.fields
                && valu.sdwa.is_some_and(|s| s.dst_sel != 6)
            {
                return None;
            }
            let this: &'static [u32] = match inst.op.name() {
                "v_cvt_f32_u32" | "v_cvt_f32_i32" | "v_cvt_f32_f16" | "v_cvt_f32_f64" => &[F32],
                "v_cvt_f32_ubyte0" | "v_cvt_f32_ubyte1" | "v_cvt_f32_ubyte2" | "v_cvt_f32_ubyte3" => &[F32],
                "v_cvt_u32_f32" | "v_cvt_u32_f64" => &[U32],
                "v_cvt_i32_f32" | "v_cvt_i32_f64" | "v_cvt_flr_i32_f32" | "v_cvt_rpi_i32_f32" => &[I32],
                _ => return None,
            };
            if class.is_some_and(|c| c != this) {
                return None;
            }
            class = Some(this);
        }
    }
    class
}

/// Why a sample with a level clamp (`_cl`) from an image a store may reach is refused: the shader's own filtering of a
/// write view's one level takes no clamp.
const CLAMP_BESIDE_REFUSED: &str = "a sample with a level clamp from an image a store may reach";

/// Why a sample beside a store that [`Filter`] doesn't filter is refused.
const BESIDE_REFUSED: &str = "a compared sample with a bias or derivatives or a sample with texel offsets from an image a store may reach through another descriptor";

/// Why descriptors read through table addresses at the same constant of two root parameters (or with two high halves)
/// are refused: the binder resolves one table per constant.
const TWO_CONSTANT_TABLES: &str = "descriptors read through table addresses at the same constant of two root constants parameters";

/// Why a T# of constant zeros is refused: a null descriptor, which the hardware reads as 0 and writes nowhere through.
const NULL_T: &str = "a T# of constant zeros (a null descriptor)";
/// Why a T# the code builds from other constants is refused: an image at a fixed address, which would need a view the
/// host makes from the words at pipeline creation, as it does a static sampler.
const CONSTANT_T: &str = "a T# built from constants (an image at a fixed address)";

/// The refusals of a descriptor of each bank that isn't heap-indexed: not from a table or heap (with the shape of what
/// the descriptor came from, as the census counts it, so a title's kept refusals tell the shapes apart), from the other
/// bank's heap, through a root slot past the bindings' tables, and between slots.
fn refusals(bank: Bank) -> [&'static str; 4] {
    match bank {
        Bank::Resource => [
            "a T# not read from a table or a resource heap",
            "a T# read from a sampler heap",
            "a T# from a root slot past the bindings' tables",
            "a T# between heap slots",
        ],
        Bank::Sampler => [
            "an S# neither constant nor read from a table or a sampler heap",
            "an S# read from a resource heap",
            "an S# from a root slot past the bindings' tables",
            "an S# between heap slots",
        ],
    }
}

/// What placing a program's descriptors gathers: what following them takes, and the tables whose address they are read
/// through from root constants, each once.
#[derive(Default)]
struct Traced {
    follows: Follows,
    tables: Vec<ConstantTable>,
    /// The root slots of parameters the program reads tables through at several constants.
    several: Vec<u32>,
}

/// What [`place_of`] returns when it finds a second constant of a parameter whose tables it gave the root slot's own
/// entry: [`bind`] places the program's descriptors again, with that parameter's tables at their constants' entries.
const SEVERAL: &str = "descriptors read through table addresses at several constants of one root constants parameter";

/// The entry in [`crate::binding::Bindings::tables`] of the table whose address is constant `dword` of root slot `slot`:
/// the slot's own, unless the program reads tables through several constants of the parameter.
fn entry_of(several: &[u32], slot: u32, dword: u8) -> u32 {
    match several.contains(&slot) {
        true => (MAX_TABLES + usize::from(dword)) as u32,
        false => slot,
    }
}

/// Where a descriptor of `bank` whose first dword is SGPR `first` is, from its origin, with what it takes added to
/// `traced`. A table whose address is read from root constants is reached through the entry of the constant it's read
/// from ([`ConstantTable::entry`]); two at the same constant of different parameters are refused by name.
fn place_of(
    native: &NativeProgram,
    origin: Origin,
    first: u8,
    bank: Bank,
    traced: &mut Traced,
) -> std::result::Result<Place, &'static str> {
    let Traced { follows, tables, several } = traced;
    let [untraced, other_heap, past, between] = refusals(bank);
    let (heap, stride) = match bank {
        Bank::Resource => (RootType::SamplerHeap, RESOURCE_STRIDE),
        Bank::Sampler => (RootType::ResourceHeap, SAMPLER_STRIDE),
    };
    let mut slot = |param: usize, root: RootType, offset: i64, at_sgpr: bool, address: Option<Address>| {
        if root == heap {
            return Err(other_heap);
        }
        let k = u32::from(native.layout[param].slot);
        if k as usize >= MAX_TABLES {
            return Err(past);
        }
        if !at_sgpr && (offset < 0 || offset % i64::from(stride) != 0) {
            return Err(between);
        }
        let Some(a) = address else { return Ok(k) };
        if usize::from(a.dword) >= CONSTANT_TABLES {
            return Err(past);
        }
        let table = ConstantTable { slot: k, dword: a.dword, high: a.high, entry: entry_of(several, k, a.dword) };
        match tables.iter().find(|t| t.entry == table.entry) {
            Some(t) if *t == table => {}
            Some(t) if t.slot == k && !several.contains(&k) => {
                several.push(k);
                return Err(SEVERAL);
            }
            Some(_) => return Err(TWO_CONSTANT_TABLES),
            None => tables.push(table),
        }
        Ok(table.entry)
    };
    match origin {
        Origin::Indexed { param, root, load, offset, soffset, address, .. } => {
            let k = slot(param, root, offset, soffset.is_some(), address)?;
            Ok(Place::At { k, offset, load: soffset.map(|_| (load.0 as usize, load.1)) })
        }
        Origin::Followed { loads, moves } => {
            let ks = loads
                .iter()
                .map(|l| slot(l.param, l.root, l.offset, l.soffset.is_some(), l.address))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let entry = |l: &super::descriptors::Load| {
                let k = u32::from(native.layout[l.param].slot);
                l.address.map_or(k, |a| entry_of(several, k, a.dword))
            };
            let shadow = follow(follows, &loads, &moves, first, bank, entry);
            let at = ks.iter().zip(&loads).map(|(&k, l)| l.soffset.is_none().then_some((k, l.offset))).collect();
            let mut ks = ks;
            ks.sort_unstable();
            ks.dedup();
            Ok(Place::Followed { shadow, ks, at })
        }
        Origin::Other(shape) => Err(super::interned(&format!("{untraced}: {shape}"))),
    }
}

/// Where the S# in SGPRs from `ssamp` is, as instruction `at` (block and index) reads it.
fn sampler_of(
    sources: &Sources,
    native: &NativeProgram,
    at: (usize, usize),
    op: Op,
    ssamp: u8,
    statics: &mut PlaceSampler<'_>,
    traced: &mut Traced,
) -> Result<SamplerAt> {
    if let Some(words) = constant(sources, at.0 as u32, at.1, ssamp, 4) {
        let words: [u32; 4] = std::array::from_fn(|k| words[k]);
        if words[0] >> 15 & 1 != 0 {
            return Err(Refusal::Form(op, "a static sampler with unnormalized coordinates"));
        }
        return statics(&words).map(|i| SamplerAt::Static(i, words)).ok_or(Refusal::Form(op, UNPLACED));
    }
    let origin = trace(sources, native, at.0 as u32, at.1, ssamp, 4);
    place_of(native, origin, ssamp, Bank::Sampler, traced).map(SamplerAt::Heap).map_err(|why| Refusal::Form(op, why))
}

/// An image instruction, for the console lane being written.
pub(super) fn lower(cx: &mut Ctx<'_, '_>, op: Op, m: &Mimg) -> Result<()> {
    if op == Op::ImageGetResinfo {
        return resinfo(cx, m);
    }
    if op == Op::ImageGetLod {
        return lod_query(cx, m);
    }
    if !taken(op) {
        return Err(Refusal::Op(op));
    }
    if m.tfe || m.lwe {
        return Err(Refusal::Form(op, "TFE or LWE"));
    }
    let sampled = sampling(op);
    let cube = m.dim == 3 && is_sample(op);
    let (kind, coords) = match m.dim {
        0 => (shape::TEXTURE_1D, 1),
        1 => (shape::TEXTURE_2D, 2),
        2 => (shape::TEXTURE_3D, 3),
        3 if cube => (shape::TEXTURE_CUBE_ARRAY, 3),
        4 => (shape::TEXTURE_1D_ARRAY, 2),
        5 => (shape::TEXTURE_2D_ARRAY, 3),
        6 | 7 if sampled.is_some() => return Err(Refusal::Form(op, "a sample or gather of a multisampled image")),
        _ => return Err(Refusal::Form(op, "a cube or multisampled image")),
    };
    let gather = sampled.filter(|s| s.gather);
    let compared = sampled.is_some_and(|s| s.compare);
    if gather.is_some() && !matches!(m.dim, 1 | 5) {
        return Err(Refusal::Form(op, "a gather of other than a 2D image or 2D array"));
    }
    if gather.is_some() && m.dmask.count_ones() != 1 {
        return Err(Refusal::Form(op, "a gather of other than one channel"));
    }
    if let Some(s) = sampled {
        if s.gather && !matches!(s.lod, Lod::Zero | Lod::Level) {
            return Err(Refusal::Form(op, "a gather at a level from derivatives or a bias"));
        }
        if !s.gather && s.offset {
            return Err(Refusal::Form(op, "a sample with texel offsets"));
        }
        if s.compare && matches!(s.lod, Lod::Implicit { bias: true } | Lod::Gradients) {
            return Err(Refusal::Form(op, "a compared sample with a bias or derivatives"));
        }
        if s.compare && !s.gather && m.dim == 2 {
            return Err(Refusal::Form(op, "a compared sample of a 3D image"));
        }
    }
    let lod = sampled.map(|s| s.lod);
    if matches!(lod, Some(Lod::Implicit { .. })) && !matches!(cx.program.stage, HwStage::Ps | HwStage::Cs) {
        return Err(Refusal::Form(op, "a sample with implicit derivatives outside a pixel or compute program"));
    }
    let sampling = sampled.is_some();
    if sampling && m.unorm {
        return Err(Refusal::Form(op, "unnormalized coordinates"));
    }
    if m.dmask == 0 {
        return Err(Refusal::Form(op, "no channels"));
    }
    let store = op == Op::ImageStore;
    let n = usize::from(address_count(op, m.dim, m.a16));
    let regs: Vec<u32> = match m.nsa {
        true => m.vaddr.iter().take(n).map(|&r| r.into()).collect(),
        false => (0..n as u32).map(|i| u32::from(m.vaddr[0]) + i).collect(),
    };
    let channels = if gather.is_some() { 4 } else { m.dmask.count_ones() };
    let data_regs = if m.d16 { channels.div_ceil(2) } else { channels };
    if let Some(a) = atomic(op) {
        let dmask = if a == Atomic::CmpSwap { 0x3 } else { 0x1 };
        if m.dmask != dmask || m.d16 {
            return Err(Refusal::Form(op, "a 64-bit or D16 atomic"));
        }
    }
    if regs.len() < n || regs.iter().any(|&r| r > 255) || u32::from(m.vdata) + data_regs > 256 {
        return Err(Refusal::Form(op, "VGPRs past v255"));
    }
    let mut at_level = false;
    if let Some(s) = gather.filter(|s| s.lod == Lod::Level) {
        let lead = usize::from(s.offset) + usize::from(s.compare);
        let at = if m.a16 { (regs[lead + coords / 2], Some(coords as u32 % 2)) } else { (regs[lead + coords], None) };
        at_level = !level_is_zero(cx, at.0, at.1);
    }
    let bound = cx.images.get(&(cx.cur, cx.index)).cloned().ok_or(Refusal::Form(op, "a T# the binding pass didn't place"))?;
    if at_level && (cube || bound.view != View::Read) {
        return Err(Refusal::Form(op, GATHER_LEVEL_REFUSED));
    }
    let clamped = sampled.is_some_and(|s| s.clamp);
    if clamped && bound.view != View::Read {
        return Err(Refusal::Form(op, CLAMP_BESIDE_REFUSED));
    }
    cx.part("view index");
    let position = position(cx, &bound.place, RESOURCE_STRIDE);
    let read = cx.resource_index(position);
    cx.part("coordinates");
    let leveled = coords + usize::from(op.name() == "image_load_mip" || lod == Some(Lod::Level));
    let comps = leveled + usize::from(clamped);
    let offset = sampled.is_some_and(|s| s.offset);
    let bias = lod == Some(Lod::Implicit { bias: true });
    let spatial = if cube { 2 } else { coords - usize::from(matches!(m.dim, 4 | 5)) };
    let gradients = if lod == Some(Lod::Gradients) { 2 * spatial } else { 0 };
    let lead = usize::from(offset) + usize::from(bias) + usize::from(compared);
    let float_at = |cx: &mut Ctx<'_, '_>, r: u32| {
        let v = cx.get(cx.vgpr(r as u8));
        cx.bitcast(v, cx.t.f32)
    };
    let offsets = offset.then(|| texel_offsets(cx, regs[0]));
    let bias = bias.then(|| match m.a16 {
        true => components(cx, &regs[usize::from(offset)..], 1, true, true)[0],
        false => float_at(cx, regs[usize::from(offset)]),
    });
    let reference = compared.then(|| float_at(cx, regs[lead - 1]));
    let gradients: Vec<Value> = regs[lead..lead + gradients].iter().map(|&r| float_at(cx, r)).collect();
    let given = (lod == Some(Lod::Gradients) && matches!(bound.view, View::WriteIfStoredAt(_))).then(|| {
        let (dx, dy) = gradients.split_at(spatial);
        derived_level(cx, m, dx, dy).1
    });
    let address = components(cx, &regs[lead + gradients.len()..], comps, m.a16, sampling);
    let clamp = clamped.then(|| address[leveled]);
    let on_face = cube.then(|| {
        let word4 = cx.get(Slot::from(m.srsrc) + 4);
        let (face, cube) = cube_face(cx, address[2], word4);
        OnFace { s: address[0], t: address[1], face, cube }
    });
    let (address, gradients) = match on_face {
        Some(at) => cube_direction(cx, &address, &gradients, at),
        None => (address, gradients),
    };
    let sample_coords = if cube { 4 } else { coords };
    let undef = cx.b.module.undef(cx.t.i32);
    cx.part("number format");
    let class = match bound.classes {
        &[one] => cx.i32(class_of(one)),
        _ => number_class(cx, m.srsrc),
    };
    if let Some(a) = atomic(op) {
        let write = cx.write_view(position);
        let at: Vec<Value> = (0..3).map(|c| if c < coords { address[c] } else { undef }).collect();
        return image_atomic(cx, m, a, kind, write, class, &at);
    }
    cx.part("level");
    let quad = matches!(sampled, Some(PLAIN | PLAIN_B | COMPARED)) && matches!(bound.view, View::WriteIfStoredAt(_));
    let level = match sampled {
        _ if sampled.is_some_and(|s| !s.gather && s.lod == Lod::Level) => Some(address[sample_coords]),
        _ if op == Op::ImageLoadMip => Some(address[coords]),
        _ if given.is_some() => given,
        _ if quad => {
            let view = cx.heap_view(read, kind, false, F32 | 4 << 8, false);
            let sampler = bound.sampler.as_ref().map(|at| sampler_of_bound(cx, at, false)).expect("a sample's sampler");
            let mut lod = implicit_lod(cx, view, sampler, &address[..if cube { 3 } else { spatial }]);
            if let Some(bias) = bias {
                let (low, high) = (cx.f32(-16.0), cx.f32(15.99));
                let bias = cx.op_call("dx.op.binary.f32", 35, cx.t.f32, &[cx.t.f32, cx.t.f32], RN, &[bias, low]);
                let bias = cx.op_call("dx.op.binary.f32", 36, cx.t.f32, &[cx.t.f32, cx.t.f32], RN, &[bias, high]);
                lod = cx.b.bin(BinOp::Add, lod, bias);
            }
            let (zero, float) = (cx.i32(0), cx.f32(0.0));
            let integer = cx.b.cmp(Pred::INe, class, zero);
            Some(cx.b.select(integer, float, lod))
        }
        _ => None,
    };
    cx.part("views");
    let (class, views, write) = views(cx, &bound, position, class, m, level, quad);
    let word3 = (!store && views.contains(&true)).then(|| cx.get(Slot::from(m.srsrc) + 3));
    let sampler = bound.sampler.as_ref().map(|at| sampler_of_bound(cx, at, compared));
    let lod = match lod {
        Some(Lod::Level) => address[sample_coords],
        _ if sampling => cx.f32(0.0),
        _ if op == Op::ImageLoadMip => address[coords],
        _ => cx.i32(0),
    };
    let data = if store { stored(cx, m) } else { Vec::new() };
    let active = cx.active();

    let join = cx.b.new_block();
    if store {
        let body = cx.b.new_block();
        cx.b.cond_br(active, body, join);
        cx.b.at(body);
    }
    let kinds: Vec<(bool, u32)> = views.iter().flat_map(|&w| bound.classes.iter().map(move |&ty| (w, ty))).collect();
    let blocks: Vec<_> = kinds.iter().map(|_| cx.b.new_block()).collect();
    if blocks.len() == 1 {
        cx.b.br(blocks[0]);
    } else {
        let cases = (1..blocks.len())
            .map(|c| {
                let (written, ty) = kinds[c];
                let view = views.iter().position(|&w| w == written).expect("a kind's view") as i64;
                (cx.b.module.constant(Const::Int(cx.t.i32, class_of(ty) + 3 * view)), blocks[c])
            })
            .collect();
        cx.b.switch(class, blocks[0], cases);
    }
    let mut results = Vec::new();
    for (&block, &(written, ty)) in blocks.iter().zip(&kinds) {
        cx.b.at(block);
        cx.part(match (written, ty) {
            (false, F32) => "float view",
            (false, _) => "integer views",
            (true, _) => "write view",
        });
        let float = ty == F32;
        let index = if written { write.expect("a write view's index") } else { read };
        let view_kind = if written && cube { shape::TEXTURE_2D_ARRAY } else { kind };
        let view = cx.heap_view(index, view_kind, written, ty | 4 << 8, false);
        if store {
            let (value_ty, suffix) = if float { (cx.t.f32, "f32") } else { (cx.t.i32, "i32") };
            let values: Vec<Value> = data.iter().map(|&d| store_value(cx, d, ty, m.d16)).collect();
            let mask = cx.b.module.i8(0xF);
            let params = [&[cx.t.handle][..], &[cx.t.i32; 3], &[value_ty; 4], &[cx.t.i8]].concat();
            let at: Vec<Value> = (0..3).map(|c| if c < coords { address[c] } else { undef }).collect();
            let args = [&[view][..], &at, &values, &[mask]].concat();
            cx.op_call(&format!("dx.op.textureStore.{suffix}"), 67, cx.t.void, &params, NU, &args);
        } else {
            let channels = if gather.is_some() {
                let sampler = sampler.expect("a gather's sampler");
                let channel = m.dmask.trailing_zeros();
                let at = &address[..coords];
                match (compared, float) {
                    (true, false) => vec![cx.i32(0); 4],
                    _ if written => {
                        let word3 = word3.expect("a write view's T# word 3");
                        let filter = Filter::read(cx, m.ssamp);
                        let against = reference.filter(|_| compared).map(|r| Against::read(cx, m, r));
                        let texels = Texels::Written(word3);
                        gathered_loaded(cx, view, &filter, at, m.dim, channel, texels, None, against.as_ref(), float)
                    }
                    _ if at_level => {
                        let filter = Filter::read(cx, m.ssamp);
                        let against = reference.filter(|_| compared).map(|r| Against::read(cx, m, r));
                        let mip = gather_mip(cx, view, address[coords]);
                        let word3 = cx.get(Slot::from(m.srsrc) + 3);
                        let texels = Texels::Level(mip, word3);
                        gathered_loaded(cx, view, &filter, at, m.dim, channel, texels, offsets, against.as_ref(), float)
                    }
                    (true, true) => never_or_compared(cx, m.ssamp, |cx| gathered(cx, view, sampler, at, offsets, channel, reference, true)),
                    (false, _) => gathered(cx, view, sampler, at, offsets, channel, None, float),
                }
            } else if sampling && (compared || cube) && !float {
                vec![cx.i32(0); 4]
            } else if let Some(s) = sampled.filter(|_| float && !written) {
                let level = match s.lod {
                    Lod::Implicit { .. } => Level::Implicit(bias),
                    Lod::Gradients => Level::Gradients(&gradients),
                    Lod::Zero => Level::Zero,
                    Lod::Level => Level::At(lod),
                };
                let sampler = sampler.expect("a sample's sampler");
                let (at, offsets) = (&address[..sample_coords], if cube { 0 } else { spatial });
                match reference {
                    Some(r) => never_or_compared(cx, m.ssamp, |cx| sampled_at(cx, view, sampler, at, offsets, level, clamp, Some(r))),
                    None => sampled_at(cx, view, sampler, at, offsets, level, clamp, None),
                }
            } else if sampling && float {
                let filter = Filter::read(cx, m.ssamp);
                let mut minified = t_min_lod(cx, m.srsrc);
                if let Some(level) = level {
                    let above = level_above_0(cx, m.ssamp, level);
                    minified = cx.b.bin(BinOp::Or, minified, above);
                }
                let against = reference.map(|r| (Against::read(cx, m, r), word3.expect("a write view's T# word 3")));
                let against = against.as_ref().map(|(a, w)| (a, *w));
                match on_face {
                    Some(at) => filtered_cube(cx, view, &filter, at, minified, against),
                    None => filtered(cx, view, &filter, &address[..coords], m.dim, minified, against),
                }
            } else if sampling {
                nearest(cx, view, written, &address[..coords], m.dim, float)
            } else {
                let mip = if written { undef } else { lod };
                let at: Vec<Value> = (0..3).map(|c| if c < coords { address[c] } else { undef }).collect();
                texture_load(cx, view, mip, &at, float)
            };
            let channels = match word3.filter(|_| written && gather.is_none() && !compared) {
                Some(word3) => (0..4).map(|c| select(cx, word3, c, &channels, float)).collect(),
                None => channels,
            };
            let channels = if m.d16 { channels.into_iter().map(|c| to16(cx, c, float)).collect() } else { channels };
            results.push((channels, cx.b.current()));
        }
        cx.b.br(join);
    }
    cx.b.at(join);
    cx.part("result");
    let picked: Vec<Value> = (0..4)
        .filter(|c| !store && (gather.is_some() || m.dmask & (1 << c) != 0))
        .map(|c| cx.b.phi(cx.t.i32, results.iter().map(|(r, b)| (r[c], *b)).collect()))
        .collect();
    if m.d16 {
        for (n, pair) in picked.chunks(2).enumerate() {
            let hi = match pair.get(1) {
                Some(&hi) => {
                    let k = cx.i32(16);
                    cx.b.bin(BinOp::Shl, hi, k)
                }
                None => cx.i32(0),
            };
            let v = cx.b.bin(BinOp::Or, pair[0], hi);
            cx.vdst(m.vdata + n as u8, v);
        }
    } else {
        for (n, v) in picked.into_iter().enumerate() {
            cx.vdst(m.vdata + n as u8, v);
        }
    }
    Ok(())
}

/// `image_get_lod`: the level a sample from the quad's derivatives would take, [`derived_level`], worked out as the
/// hardware's texture unit does rather than by `CalculateLevelOfDetail` (which D3D leaves undefined for the point mip
/// filters, integer formats and a view of another shape than the instruction's dim names), so it reads no view, only
/// the T# and S# in SGPRs. Each spatial coordinate (a cube's face coordinates s and t; an array's layer is none) is
/// differenced across the quad from its top-left lane (coarse: lanes 1 and 2 less lane 0, the console's quads lanes 4k
/// to 4k + 3 in a compute program as in [`super`]'s layout): x is the level clamped, y the level; z and w are 0. The
/// channels `dmask` picks go to `v[vdata]` on.
fn lod_query(cx: &mut Ctx<'_, '_>, m: &Mimg) -> Result<()> {
    let op = Op::ImageGetLod;
    if m.tfe || m.lwe || m.d16 {
        return Err(Refusal::Form(op, "TFE, LWE or D16"));
    }
    if !matches!(cx.program.stage, HwStage::Ps | HwStage::Cs) {
        return Err(Refusal::Form(op, "a level-of-detail query outside a pixel or compute program"));
    }
    if m.dmask == 0 {
        return Err(Refusal::Form(op, "no channels"));
    }
    let spatial: usize = match m.dim {
        0 | 4 => 1,
        1 | 3 | 5 => 2,
        2 => 3,
        _ => return Err(Refusal::Form(op, "a level-of-detail query of a multisampled image")),
    };
    let n = if m.a16 { spatial.div_ceil(2) } else { spatial };
    let regs: Vec<u32> = match m.nsa {
        true => m.vaddr.iter().take(n).map(|&r| r.into()).collect(),
        false => (0..n as u32).map(|i| u32::from(m.vaddr[0]) + i).collect(),
    };
    if regs.len() < n || regs.iter().any(|&r| r > 255) || u32::from(m.vdata) + m.dmask.count_ones() > 256 {
        return Err(Refusal::Form(op, "VGPRs past v255"));
    }
    let coords = components(cx, &regs, spatial, m.a16, true);
    let mut d = [Vec::new(), Vec::new()];
    for &v in &coords {
        let lanes: Vec<Value> = (0..3)
            .map(|lane| {
                let lane = cx.i32(lane);
                cx.op_call("dx.op.quadReadLaneAt.f32", 122, cx.t.f32, &[cx.t.f32, cx.t.i32], NU, &[v, lane])
            })
            .collect();
        for (k, d) in d.iter_mut().enumerate() {
            d.push(cx.b.bin(BinOp::Sub, lanes[k + 1], lanes[0]));
        }
    }
    let (clamped, unclamped) = derived_level(cx, m, &d[0], &d[1]);
    let zero = cx.i32(0);
    let all = [cx.bitcast(clamped, cx.t.i32), cx.bitcast(unclamped, cx.t.i32), zero, zero];
    let picked: Vec<Value> = (0..4).filter(|c| m.dmask >> c & 1 != 0).map(|c| all[c]).collect();
    for (n, v) in picked.into_iter().enumerate() {
        cx.vdst(m.vdata + n as u8, v);
    }
    Ok(())
}

/// The level a sample takes from the derivatives `dx` and `dy` (a value per spatial coordinate each) under the T# in
/// SGPRs from `m.srsrc` and the S# from `m.ssamp`, clamped and not. Each derivative is scaled by the T#'s level-0 size,
/// or not with unnormalized coordinates (the instruction's or the S#'s FORCE_UNNORMALIZED). The level is half the log2
/// of the larger squared length, less the log2 of the anisotropic ratio where the S# filters anisotropically (the major
/// length over the minor rounded up, at most MAX_ANISO_RATIO's), less BASE_LEVEL; clamped, it is clamped to the S#'s
/// MIN_LOD and MAX_LOD, the T#'s MIN_LOD less BASE_LEVEL, and the levels from BASE_LEVEL to LAST_LEVEL. The S#'s
/// LOD_BIAS (signed 5.8) is added to both, as the sample would add it; ANISO_OVERRIDE with one level turns the
/// anisotropy off; with MIP_FILTER none the clamped level is 0, the level a lookup reads (GL's definition, as radeonsi
/// leaves it to the hardware); zero derivatives give -FLT_MAX unclamped, as RADV's fix-up for the hardware's value
/// does. The ratio is rounded up from just below, so an exact ratio stays itself through the host's division and
/// square root. How the hardware rounds the ratio, what it gives at zero derivatives and with no mip filter, and
/// whether its levels are relative to BASE_LEVEL are unverified against RDNA2. A 128-bit T# has a depth of 1.
fn derived_level(cx: &mut Ctx<'_, '_>, m: &Mimg, dx: &[Value], dy: &[Value]) -> (Value, Value) {
    let t: Vec<Value> = (0..5).map(|k| cx.get(Slot::from(m.srsrc) + k)).collect();
    let s: Vec<Value> = (0..3).map(|k| cx.get(Slot::from(m.ssamp) + k)).collect();
    let field = |cx: &mut Ctx<'_, '_>, w: Value, at: i64, bits: i64| {
        let k = cx.i32(at);
        let x = cx.b.bin(BinOp::LShr, w, k);
        let mask = cx.i32((1 << bits) - 1);
        cx.b.bin(BinOp::And, x, mask)
    };
    let float = |cx: &mut Ctx<'_, '_>, x: Value| cx.b.cast(CastOp::UIToFP, x, cx.t.f32);
    let fixed = |cx: &mut Ctx<'_, '_>, w: Value, at: i64| {
        let x = field(cx, w, at, 12);
        let x = float(cx, x);
        let step = cx.f32(1.0 / 256.0);
        cx.b.bin(BinOp::Mul, x, step)
    };
    let binary = |cx: &mut Ctx<'_, '_>, code: i64, a: Value, b: Value| {
        cx.op_call("dx.op.binary.f32", code, cx.t.f32, &[cx.t.f32, cx.t.f32], RN, &[a, b])
    };
    let unary = |cx: &mut Ctx<'_, '_>, code: i64, a: Value| cx.op_call("dx.op.unary.f32", code, cx.t.f32, &[cx.t.f32], RN, &[a]);
    let one = cx.i32(1);
    let width_lo = field(cx, t[1], 30, 2);
    let width_hi = field(cx, t[2], 0, 12);
    let two = cx.i32(2);
    let width_hi = cx.b.bin(BinOp::Shl, width_hi, two);
    let width = cx.b.bin(BinOp::Or, width_lo, width_hi);
    let height = field(cx, t[2], 14, 14);
    let depth = if m.r128 { cx.i32(0) } else { field(cx, t[4], 0, 13) };
    let unnormalized = field(cx, s[0], 15, 1);
    let none = cx.i32(0);
    let unnormalized = cx.b.cmp(Pred::INe, unnormalized, none);
    let unnormalized = if m.unorm { cx.b.module.i1(true) } else { unnormalized };
    let (mut major, mut minor) = (cx.f32(0.0), cx.f32(0.0));
    for (c, (&x, &y)) in dx.iter().zip(dy).enumerate() {
        let size = [width, height, depth][c];
        let size = cx.b.bin(BinOp::Add, size, one);
        let size = float(cx, size);
        let unit = cx.f32(1.0);
        let scale = cx.b.select(unnormalized, unit, size);
        for (d, length) in [(x, &mut major), (y, &mut minor)] {
            let d = cx.b.bin(BinOp::Mul, d, scale);
            let d = cx.b.bin(BinOp::Mul, d, d);
            *length = cx.b.bin(BinOp::Add, *length, d);
        }
    }
    let (x, y) = (major, minor);
    let major = binary(cx, 35, x, y);
    let minor = binary(cx, 36, x, y);
    let [mag, min] = [20, 22].map(|at| field(cx, s[2], at, 2));
    let aniso_mag = cx.b.cmp(Pred::IUge, mag, two);
    let aniso_min = cx.b.cmp(Pred::IUge, min, two);
    let aniso = cx.b.bin(BinOp::Or, aniso_mag, aniso_min);
    let ratio = field(cx, s[0], 9, 3);
    let four = cx.i32(4);
    let past = cx.b.cmp(Pred::IUgt, ratio, four);
    let ratio = cx.b.select(past, four, ratio);
    let ratio = cx.b.bin(BinOp::Shl, one, ratio);
    let base = field(cx, t[3], 12, 4);
    let last = field(cx, t[3], 16, 4);
    let override_bit = field(cx, s[2], 29, 1);
    let overridden = cx.b.cmp(Pred::INe, override_bit, none);
    let single = cx.b.cmp(Pred::IEq, base, last);
    let single = cx.b.bin(BinOp::And, overridden, single);
    let no = cx.b.module.i1(false);
    let aniso = cx.b.select(single, no, aniso);
    let ratio = cx.b.select(aniso, ratio, one);
    let ratio = float(cx, ratio);
    let over = cx.b.bin(BinOp::SDiv, major, minor);
    let over = unary(cx, 24, over);
    let below = cx.f32(1.0 / 65536.0);
    let over = cx.b.bin(BinOp::Sub, over, below);
    let over = unary(cx, 28, over);
    let n = binary(cx, 36, over, ratio);
    let half = cx.f32(0.5);
    let level = unary(cx, 23, major);
    let level = cx.b.bin(BinOp::Mul, level, half);
    let n = unary(cx, 23, n);
    let level = cx.b.bin(BinOp::Sub, level, n);
    let shift = cx.i32(18);
    let bias = cx.b.bin(BinOp::Shl, s[2], shift);
    let bias = cx.b.bin(BinOp::AShr, bias, shift);
    let bias = cx.b.cast(CastOp::SIToFP, bias, cx.t.f32);
    let step = cx.f32(1.0 / 256.0);
    let bias = cx.b.bin(BinOp::Mul, bias, step);
    let level = cx.b.bin(BinOp::Add, level, bias);
    let base = float(cx, base);
    let last = float(cx, last);
    let unclamped = cx.b.bin(BinOp::Sub, level, base);
    let nothing = cx.f32(0.0);
    let still = cx.b.cmp(Pred::FOeq, major, nothing);
    let lowest = cx.f32(-f32::MAX);
    let unclamped = cx.b.select(still, lowest, unclamped);
    let s_min = fixed(cx, s[1], 0);
    let s_max = fixed(cx, s[1], 12);
    let t_min = fixed(cx, t[1], 8);
    let t_min = cx.b.bin(BinOp::Sub, t_min, base);
    let levels = cx.b.bin(BinOp::Sub, last, base);
    let zero = cx.f32(0.0);
    let low = binary(cx, 35, s_min, t_min);
    let low = binary(cx, 35, low, zero);
    let high = binary(cx, 36, s_max, levels);
    let clamped = binary(cx, 35, unclamped, low);
    let clamped = binary(cx, 36, clamped, high);
    let mip = field(cx, s[2], 26, 2);
    let unmipped = cx.b.cmp(Pred::IEq, mip, none);
    let clamped = cx.b.select(unmipped, zero, clamped);
    (clamped, unclamped)
}

/// `image_get_resinfo`: the size of the T# in SGPRs from `srsrc` at the level its first address VGPR (16 bits with
/// A16) names past its BASE_LEVEL, worked out from the T#'s fields as the hardware does (Mesa's `ac_nir_lower_resinfo`
/// has the same model): x the width and y the height, each halved per level down to 1 (not for a multisampled image),
/// y the layers of a 1D array; z the depth of a 3D image halved likewise, the layers (LAST_ARRAY - BASE_ARRAY + 1) of an
/// array or cube image (a cube's faces, six a cube), else 1; w the levels (LAST_LEVEL - BASE_LEVEL + 1). A null T#
/// (word 1 zero) gives 0 in each. The channels `dmask` picks go to `v[vdata]` on.
fn resinfo(cx: &mut Ctx<'_, '_>, m: &Mimg) -> Result<()> {
    let op = Op::ImageGetResinfo;
    if m.tfe || m.lwe || m.d16 {
        return Err(Refusal::Form(op, "TFE, LWE or D16"));
    }
    if m.dmask == 0 {
        return Err(Refusal::Form(op, "no channels"));
    }
    if u32::from(m.vdata) + m.dmask.count_ones() > 256 {
        return Err(Refusal::Form(op, "VGPRs past v255"));
    }
    let words: Vec<Value> = (0..5).map(|k| cx.get(Slot::from(m.srsrc) + k)).collect();
    let field = |cx: &mut Ctx<'_, '_>, w: usize, at: i64, bits: i64| {
        let k = cx.i32(at);
        let x = cx.b.bin(BinOp::LShr, words[w], k);
        let mask = cx.i32((1 << bits) - 1);
        cx.b.bin(BinOp::And, x, mask)
    };
    let one = cx.i32(1);
    let width_lo = field(cx, 1, 30, 2);
    let width_hi = field(cx, 2, 0, 12);
    let two = cx.i32(2);
    let width_hi = cx.b.bin(BinOp::Shl, width_hi, two);
    let width = cx.b.bin(BinOp::Or, width_lo, width_hi);
    let width = cx.b.bin(BinOp::Add, width, one);
    let height = field(cx, 2, 14, 14);
    let height = cx.b.bin(BinOp::Add, height, one);
    let depth = field(cx, 4, 0, 13);
    let last_array = cx.b.bin(BinOp::Add, depth, one);
    let base_array = field(cx, 4, 16, 13);
    let layers = cx.b.bin(BinOp::Sub, last_array, base_array);
    let base_level = field(cx, 3, 12, 4);
    let last_level = field(cx, 3, 16, 4);
    let levels = cx.b.bin(BinOp::Sub, last_level, base_level);
    let levels = cx.b.bin(BinOp::Add, levels, one);
    let Some(&at) = m.vaddr.first() else { return Err(Refusal::Form(op, "no address VGPR")) };
    let lod = cx.get(cx.vgpr(at));
    let lod = if m.a16 {
        let k = cx.i32(0xFFFF);
        cx.b.bin(BinOp::And, lod, k)
    } else {
        lod
    };
    let k31 = cx.i32(31);
    let lod = cx.op_call("dx.op.binary.i32", 40, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[lod, k31]);
    let level = cx.b.bin(BinOp::Add, base_level, lod);
    let level = cx.op_call("dx.op.binary.i32", 40, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[level, k31]);
    let minified = |cx: &mut Ctx<'_, '_>, x: Value| {
        if matches!(m.dim, 6 | 7) {
            return x;
        }
        let x = cx.b.bin(BinOp::LShr, x, level);
        cx.op_call("dx.op.binary.i32", 39, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[x, one])
    };
    let width = minified(cx, width);
    let height = minified(cx, height);
    let y = if m.dim == 4 { layers } else { height };
    let z = match m.dim {
        2 => minified(cx, last_array),
        3 | 4 | 5 | 7 => layers,
        _ => one,
    };
    let zero = cx.i32(0);
    let null = cx.b.cmp(Pred::IEq, words[1], zero);
    let mut n = 0;
    for (c, v) in [width, y, z, levels].into_iter().enumerate() {
        if m.dmask >> c & 1 == 0 {
            continue;
        }
        let v = cx.b.select(null, zero, v);
        cx.vdst(m.vdata + n, v);
        n += 1;
    }
    Ok(())
}

/// A 32-bit image atomic through the write view at `write`, at `at`, in a lane EXEC enables: `v[vdata]` its operand
/// (a compare-swap's new value, `v[vdata + 1]` the value it compares with), and with GLC the value before it back to
/// `v[vdata]`. A SINT format goes through an i32 view and a UINT one through a u32 view. A float format's UAV takes no
/// integer atomics, so it goes through an f32 view with bitwise compare-exchanges (shader model 6.6): a compare-swap is
/// one, and every other operation runs one in a loop, from the texel it loads, until one finds the dword it last saw.
#[allow(clippy::too_many_arguments)]
fn image_atomic(cx: &mut Ctx<'_, '_>, m: &Mimg, a: Atomic, kind: u8, write: Value, class: Value, at: &[Value]) -> Result<()> {
    let src = cx.get(cx.vgpr(m.vdata));
    let cmp = (a == Atomic::CmpSwap).then(|| cx.get(cx.vgpr(m.vdata + 1)));
    let active = cx.active();
    let entry = cx.b.current();
    let body = cx.b.new_block();
    let join = cx.b.new_block();
    cx.b.cond_br(active, body, join);
    cx.b.at(body);
    let value = match a {
        Atomic::Bin(_, true) => {
            let zero = cx.i32(0);
            cx.b.bin(BinOp::Sub, zero, src)
        }
        _ => src,
    };
    let blocks = [cx.b.new_block(), cx.b.new_block(), cx.b.new_block()];
    let done = cx.b.new_block();
    let cases = (1..3).map(|c| (cx.b.module.constant(Const::Int(cx.t.i32, c)), blocks[c as usize])).collect();
    cx.b.switch(class, blocks[0], cases);
    let mut olds = Vec::new();
    for (block, ty) in blocks.into_iter().zip([F32, U32, I32]) {
        cx.b.at(block);
        let view = cx.heap_view(write, kind, true, ty | 1 << 8, false);
        let params = [&[cx.t.handle][..], &[cx.t.i32; 5]].concat();
        let exchange = |cx: &mut Ctx<'_, '_>, expected: Value, new: Value| {
            let args = [&[view][..], at, &[expected, new]].concat();
            cx.op_call("dx.op.atomicCompareExchange.i32", 79, cx.t.i32, &params, NU, &args)
        };
        let old = match (a, cmp) {
            (Atomic::CmpSwap, cmp) => exchange(cx, cmp.expect("a compare-swap reads its compare value"), src),
            (Atomic::Bin(code, _), _) if ty != F32 => {
                let code = cx.i32(code);
                let args = [&[view, code][..], at, &[value]].concat();
                cx.op_call("dx.op.atomicBinOp.i32", 78, cx.t.i32, &params, NU, &args)
            }
            (Atomic::Bin(code, _), _) => {
                let undef = cx.b.module.undef(cx.t.i32);
                let first = texture_load(cx, view, undef, at, true)[0];
                let start = cx.b.current();
                let (again, took) = (cx.b.new_block(), cx.b.new_block());
                cx.b.br(again);
                cx.b.at(again);
                let guess = cx.b.phi(cx.t.i32, vec![(first, start)]);
                let new = updated(cx, code, guess, value);
                let seen = exchange(cx, guess, new);
                let end = cx.b.current();
                cx.b.add_incoming(guess, seen, end);
                let same = cx.b.cmp(Pred::IEq, seen, guess);
                cx.b.cond_br(same, took, again);
                cx.b.at(took);
                guess
            }
        };
        olds.push((old, cx.b.current()));
        cx.b.br(done);
    }
    cx.b.at(done);
    let old = cx.b.phi(cx.t.i32, olds);
    let done = cx.b.current();
    cx.b.br(join);
    cx.b.at(join);
    if m.glc {
        let before = cx.get(cx.vgpr(m.vdata));
        let v = cx.b.phi(cx.t.i32, vec![(before, entry), (old, done)]);
        cx.vdst(m.vdata, v);
    }
    Ok(())
}

/// What `AtomicBinOp` `code` stores over the dword's `old` value and the operand `value`, as 32-bit integers.
fn updated(cx: &mut Ctx<'_, '_>, code: i64, old: Value, value: Value) -> Value {
    let pick = |cx: &mut Ctx<'_, '_>, pred| {
        let keep = cx.b.cmp(pred, old, value);
        cx.b.select(keep, old, value)
    };
    match code {
        0 => cx.b.bin(BinOp::Add, old, value),
        1 => cx.b.bin(BinOp::And, old, value),
        2 => cx.b.bin(BinOp::Or, old, value),
        3 => cx.b.bin(BinOp::Xor, old, value),
        4 => pick(cx, Pred::ISlt),
        5 => pick(cx, Pred::ISgt),
        6 => pick(cx, Pred::IUlt),
        7 => pick(cx, Pred::IUgt),
        _ => value,
    }
}

/// Whether `v[reg]` (its half `half` with A16) holds the constant 0 (or -0) in every lane the instruction being
/// translated runs in: the one write reaching it is a plain `v_mov_b32` of a constant (inline, literal or an SGPR the
/// program makes from constants) that is 0 there, under the same EXEC as the instruction.
fn level_is_zero(cx: &Ctx<'_, '_>, reg: u32, half: Option<u32>) -> bool {
    use crate::ir::effects::Reg;
    use crate::ir::sources::Source;
    let (block, index) = (cx.cur as u32, cx.index);
    let Source::At(b, i) = cx.sources.source(block, index, Reg::V(reg as u8)) else { return false };
    let same_exec = [126, 127].iter().all(|&e| cx.sources.source(block, index, Reg::S(e)) == cx.sources.source(b, i, Reg::S(e)));
    let inst = &cx.sources.program.blocks[b as usize].insts[i];
    let Fields::Valu(v) = &inst.fields else { return false };
    let plain = v.dpp.is_none() && v.sdwa.is_none() && v.abs | v.neg == 0 && !v.clamp && v.omod == 0;
    let bits = match v.src[0] {
        Some(Operand::Int(n)) => Some(n as u32),
        Some(Operand::Literal(x)) => Some(x),
        Some(Operand::Float(f)) => Some(f.value().to_bits()),
        Some(Operand::Sgpr(r)) => constant(cx.sources, b, i, r, 1).map(|w| w[0]),
        _ => None,
    };
    let zero = |x: u32| match half {
        Some(h) => x >> (16 * h) & 0x7FFF == 0,
        None => x & 0x7FFF_FFFF == 0,
    };
    inst.op == Op::VMovB32 && plain && same_exec && bits.is_some_and(zero)
}

/// The texel offsets in `v[reg]`: x in bits 0-5 and y in bits 8-13, each 6-bit signed, as D3D's programmable gather
/// offsets take them.
fn texel_offsets(cx: &mut Ctx<'_, '_>, reg: u32) -> (Value, Value) {
    let v = cx.get(cx.vgpr(reg as u8));
    let field = |cx: &mut Ctx<'_, '_>, up: i64| {
        let k = cx.i32(up);
        let x = cx.b.bin(BinOp::Shl, v, k);
        let k = cx.i32(26);
        cx.b.bin(BinOp::AShr, x, k)
    };
    (field(cx, 26), field(cx, 18))
}

/// The first `comps` address components in `regs`: 32-bit each, or with A16 16-bit, two to a VGPR, the first in the
/// low half. A sample's are floats (f32), a load's or store's integers (i32).
fn components(cx: &mut Ctx<'_, '_>, regs: &[u32], comps: usize, a16: bool, float: bool) -> Vec<Value> {
    (0..comps)
        .map(|i| {
            if !a16 {
                let v = cx.get(cx.vgpr(regs[i] as u8));
                return if float { cx.bitcast(v, cx.t.f32) } else { v };
            }
            let v = cx.get(cx.vgpr(regs[i / 2] as u8));
            let k = cx.i32(16 * (i % 2) as i64);
            let v = cx.b.bin(BinOp::LShr, v, k);
            let k = cx.i32(0xFFFF);
            let h = cx.b.bin(BinOp::And, v, k);
            if float { super::f16::widen(cx, h) } else { h }
        })
        .collect()
}

/// Which views an access may take (the read view, the write view or either, as [`View`] says) and the switch value
/// that picks a block for each: the T#'s number class, plus 3 where the write view is the one; and the write view's
/// index where it may take it. A sample that reads past its first level ([`past_level_0`], or at `level`, its explicit
/// one or the one its derivatives pick, [`reads_past_level_0`]), or whose S# asks for what [`filtered`] doesn't do
/// ([`Filter::unfiltered`]), or a mip load at a `level` past 0, takes the read view, as the write view holds the first
/// level only. With `quad` (a sample
/// with implicit derivatives) every lane of a quad takes the read view where one does, so the read view's sample has
/// the whole quad for its derivatives.
#[allow(clippy::too_many_arguments)]
fn views(
    cx: &mut Ctx<'_, '_>,
    bound: &Bound,
    position: Value,
    class: Value,
    m: &Mimg,
    level: Option<Value>,
    quad: bool,
) -> (Value, &'static [bool], Option<Value>) {
    let (srsrc, ssamp) = (m.srsrc, m.ssamp);
    let write = (bound.view != View::Read).then(|| cx.write_view(position));
    match &bound.view {
        View::Read => (class, &[false], write),
        View::Write => (class, &[true], write),
        View::WriteIfStoredAt(stores) => {
            let mine = position;
            let mut hit = None;
            for &(k, offset) in stores {
                let theirs = cx.i32(offset >> RESOURCE_STRIDE.trailing_zeros());
                let theirs = cx.console_slot(k, theirs);
                let same = cx.b.cmp(Pred::IEq, mine, theirs);
                hit = Some(hit.map_or(same, |h| cx.b.bin(BinOp::Or, h, same)));
            }
            let mut hit = hit.expect("a store to compare with");
            if bound.sampler.is_some() {
                let mut past_level_0 = match level {
                    Some(level) => reads_past_level_0(cx, srsrc, ssamp, level),
                    None => past_level_0(cx, srsrc),
                };
                if quad {
                    past_level_0 = quad_any(cx, past_level_0);
                }
                let unfiltered = Filter::unfiltered(cx, ssamp, bound.gather);
                past_level_0 = cx.b.bin(BinOp::Or, past_level_0, unfiltered);
                let yes = cx.b.module.i1(true);
                let within = cx.b.bin(BinOp::Xor, past_level_0, yes);
                hit = cx.b.bin(BinOp::And, hit, within);
            } else if let Some(mip) = level {
                let zero = cx.i32(0);
                let first = cx.b.cmp(Pred::IEq, mip, zero);
                hit = cx.b.bin(BinOp::And, hit, first);
            }
            let (three, zero) = (cx.i32(3), cx.i32(0));
            let add = cx.b.select(hit, three, zero);
            (cx.b.bin(BinOp::Add, class, add), &[false, true], write)
        }
    }
}

/// A store's four channels as raw bits: the ones `dmask` enables from `v[vdata]` on (with D16 16-bit, two to a VGPR,
/// the first in the low half), and `None` for the rest, which the store writes as 0.
fn stored(cx: &mut Ctx<'_, '_>, m: &Mimg) -> Vec<Option<Value>> {
    let mut next = 0u8;
    (0..4)
        .map(|c| {
            if m.dmask & (1 << c) == 0 {
                return None;
            }
            let k = next;
            next += 1;
            if !m.d16 {
                return Some(cx.get(cx.vgpr(m.vdata + k)));
            }
            let v = cx.get(cx.vgpr(m.vdata + k / 2));
            let s = cx.i32(16 * i64::from(k % 2));
            Some(cx.b.bin(BinOp::LShr, v, s))
        })
        .collect()
}

/// A stored channel as a view of component type `ty` takes it: 0 where the store has none; with D16, a half widened
/// for a float view and the low 16 bits extended for an integer one.
fn store_value(cx: &mut Ctx<'_, '_>, d: Option<Value>, ty: u32, d16: bool) -> Value {
    let float = ty == F32;
    let Some(d) = d else { return if float { cx.f32(0.0) } else { cx.i32(0) } };
    if !d16 {
        return if float { cx.bitcast(d, cx.t.f32) } else { d };
    }
    let k = cx.i32(0xFFFF);
    let h = cx.b.bin(BinOp::And, d, k);
    match ty {
        F32 => super::f16::widen(cx, h),
        I32 => {
            let k = cx.i32(16);
            let t = cx.b.bin(BinOp::Shl, h, k);
            cx.b.bin(BinOp::AShr, t, k)
        }
        _ => h,
    }
}

/// A loaded channel (i32 bits) as D16 returns it in the low 16 bits: a float view's as the nearest half, an integer
/// view's low 16 bits.
fn to16(cx: &mut Ctx<'_, '_>, c: Value, float: bool) -> Value {
    if float {
        let f = cx.bitcast(c, cx.t.f32);
        return super::f16::narrow(cx, f, super::hwreg::Round::NearestEven);
    }
    let k = cx.i32(0xFFFF);
    cx.b.bin(BinOp::And, c, k)
}

/// `textureLoad` at `at` (and `mip` on a read view), as four i32 channels.
fn texture_load(cx: &mut Ctx<'_, '_>, view: Value, mip: Value, at: &[Value], float: bool) -> Vec<Value> {
    let (value_ty, suffix) = if float { (cx.t.f32, "f32") } else { (cx.t.i32, "i32") };
    let undef = cx.b.module.undef(cx.t.i32);
    let ret = res_ret(cx, value_ty, suffix);
    let params = [&[cx.t.handle][..], &[cx.t.i32; 7]].concat();
    let args = [&[view, mip][..], at, &[undef; 3]].concat();
    let r = cx.op_call(&format!("dx.op.textureLoad.{suffix}"), 66, ret, &params, RO, &args);
    (0..4)
        .map(|c| {
            let v = cx.b.extract_value(r, c);
            if float { cx.bitcast(v, cx.t.i32) } else { v }
        })
        .collect()
}

/// Where [`gathered_loaded`] loads its texels from: a write view, whose one level holds the channels in the console's
/// order (DST_SEL in T# word 3 picks them, of a texel or the border colour), or level `mip` of a read view, whose
/// channels the view already orders, so DST_SEL (in the T# word 3 given) picks the border colour's alone.
#[derive(Clone, Copy)]
enum Texels {
    Written(Value),
    Level(Value, Value),
}

/// Why a gather at a level other than 0 is refused: a cube's, or one from an image a store may reach (a write view is
/// one level).
const GATHER_LEVEL_REFUSED: &str = "a gather at a level other than 0 of a cube or from an image a store may reach";

/// The level of `view` a gather at level `lod` (f32) reads: `lod` rounded to the nearest level, clamped to the view's
/// levels (a NaN to level 0).
fn gather_mip(cx: &mut Ctx<'_, '_>, view: Value, lod: Value) -> Value {
    let dims_ty = cx.b.module.ty(Type::Struct(Some("dx.types.Dimensions".into()), vec![cx.t.i32; 4]));
    let zero = cx.i32(0);
    let dims = cx.op_call("dx.op.getDimensions", 72, dims_ty, &[cx.t.handle, cx.t.i32], RO, &[view, zero]);
    let levels = cx.b.extract_value(dims, 3);
    let one = cx.i32(1);
    let last = cx.b.bin(BinOp::Sub, levels, one);
    let last = cx.b.cast(CastOp::SIToFP, last, cx.t.f32);
    let lod = cx.op_call("dx.op.unary.f32", 26, cx.t.f32, &[cx.t.f32], RN, &[lod]);
    let floor = cx.f32(0.0);
    let lod = cx.op_call("dx.op.binary.f32", 35, cx.t.f32, &[cx.t.f32, cx.t.f32], RN, &[lod, floor]);
    let lod = cx.op_call("dx.op.binary.f32", 36, cx.t.f32, &[cx.t.f32, cx.t.f32], RN, &[lod, last]);
    cx.b.cast(CastOp::FPToSI, lod, cx.t.i32)
}

/// The `SamplerDescriptorHeap` handle of a sample's sampler's twin without a depth comparison ([`PLAIN_SAMPLERS`]).
fn sampler_of_bound(cx: &mut Ctx<'_, '_>, at: &SamplerAt, compared: bool) -> Value {
    let index = match at {
        SamplerAt::Static(i, _) => cx.i32((*i).into()),
        SamplerAt::Heap(place) => {
            let position = position(cx, place, SAMPLER_STRIDE);
            cx.sampler_index(position)
        }
    };
    if compared {
        return cx.sampler_view(index, true);
    }
    let plain = cx.i32(PLAIN_SAMPLERS.into());
    let index = cx.b.bin(BinOp::Add, index, plain);
    cx.sampler_view(index, false)
}

/// A compared gather's four results: 0 where the S# in SGPRs from `ssamp` compares with NEVER, which the host makes as
/// a sampler without a comparison that `TextureGatherCmp` can't take, else `compared`'s.
fn never_or_compared(cx: &mut Ctx<'_, '_>, ssamp: u8, compared: impl FnOnce(&mut Ctx<'_, '_>) -> Vec<Value>) -> Vec<Value> {
    let word0 = cx.get(Slot::from(ssamp));
    let k = cx.i32(7 << 12);
    let func = cx.b.bin(BinOp::And, word0, k);
    let zero = cx.i32(0);
    let never = cx.b.cmp(Pred::IEq, func, zero);
    let (gather, skip, join) = (cx.b.new_block(), cx.b.current(), cx.b.new_block());
    cx.b.cond_br(never, join, gather);
    cx.b.at(gather);
    let results = compared(cx);
    let from = cx.b.current();
    cx.b.br(join);
    cx.b.at(join);
    results.into_iter().map(|r| cx.b.phi(cx.t.i32, vec![(r, from), (zero, skip)])).collect()
}

/// A gather of channel `channel` (before the T#'s DST_SEL in `word3` picks it) through the write view `view`, gathered
/// here as [`taps`] reads a bilinear sample at level 0 with `f`'s addressing and border colour: the four texels in
/// D3D's order (the console's), as four i32 values. Compared, each is 1.0 where `compared` passes the texel, else 0.
#[allow(clippy::too_many_arguments)]
fn gathered_loaded(
    cx: &mut Ctx<'_, '_>,
    view: Value,
    f: &Filter,
    c: &[Value],
    dim: u8,
    channel: u32,
    texels: Texels,
    offsets: Option<(Value, Value)>,
    compared: Option<&Against>,
    float: bool,
) -> Vec<Value> {
    let undef = cx.b.module.undef(cx.t.i32);
    let mip = match texels {
        Texels::Written(_) => undef,
        Texels::Level(mip, _) => mip,
    };
    let taps = taps(cx, view, f, true, c, dim, mip, offsets);
    let border: Vec<Value> = border_colour(cx, f)
        .into_iter()
        .map(|b| if float { cx.bitcast(b, cx.t.i32) } else { cx.b.cast(CastOp::FPToSI, b, cx.t.i32) })
        .collect();
    let texels: Vec<Value> = taps
        .iter()
        .map(|(at, inside, _)| {
            let at: Vec<Value> = (0..3).map(|i| at.get(i).copied().unwrap_or(undef)).collect();
            let texel = texture_load(cx, view, mip, &at, float);
            match texels {
                Texels::Written(word3) => {
                    let texel: Vec<Value> = match inside {
                        Some(inside) => texel.iter().zip(&border).map(|(&t, &b)| cx.b.select(*inside, t, b)).collect(),
                        None => texel,
                    };
                    select(cx, word3, channel, &texel, float)
                }
                Texels::Level(_, word3) => match inside {
                    Some(inside) => {
                        let border = select(cx, word3, channel, &border, float);
                        cx.b.select(*inside, texel[channel as usize], border)
                    }
                    None => texel[channel as usize],
                },
            }
        })
        .collect();
    [1, 3, 2, 0]
        .into_iter()
        .map(|k| {
            let Some(against) = compared else { return texels[k] };
            let t = cx.bitcast(texels[k], cx.t.f32);
            let pass = against.passes(cx, t);
            let (one, zero) = (cx.i32(0x3F80_0000), cx.i32(0));
            cx.b.select(pass, one, zero)
        })
        .collect()
}

/// What a compared sample or gather through a write view compares each texel with, as D3D's comparison filter does: the
/// reference, under the S#'s DEPTH_COMPARE_FUNC. D3D quantizes the reference to the format first, clamped to its range;
/// for a UNORM format (`scale` 2^n - 1 for the n bits of the channel DST_SEL's x picks) the reference is clamped to
/// [0, 1] (a NaN to 0) and both it and the texel are scaled to the format's integers and rounded, which gives the same
/// integers as D3D's FLOAT->UNORM conversion within its tolerance. Only the formats of the buffer table (1-77) have a
/// width to quantize to: the image-only depth formats (8_24, 24_8) aren't quantized, as the gpu crate makes no views of
/// them. SNORM and the small floats aren't modelled either; any format but UNORM, and a DST_SEL x of 0 or 1, compares
/// the floats as they are.
struct Against {
    /// The reference, quantized for a UNORM format (f32).
    reference: Value,
    func: Value,
    /// 2^n - 1 for a UNORM channel of n bits, else 0 (f32).
    scale: Value,
    /// Whether it compares as a UNORM channel's integers (i1).
    unorm: Value,
}

impl Against {
    /// The comparison of `reference` (f32) of the access `m`, with its T# and S# in SGPRs.
    fn read(cx: &mut Ctx<'_, '_>, m: &Mimg, reference: Value) -> Against {
        let word1 = cx.get(Slot::from(m.srsrc) + 1);
        let k = cx.i32(20);
        let format = cx.b.bin(BinOp::LShr, word1, k);
        let k = cx.i32(0x1FF);
        let format = cx.b.bin(BinOp::And, format, k);
        let element = element(cx, format);
        let word3 = cx.get(Slot::from(m.srsrc) + 3);
        let k = cx.i32(7);
        let sel = cx.b.bin(BinOp::And, word3, k);
        let k = cx.i32(4);
        let channel = cx.b.bin(BinOp::Sub, sel, k);
        let k = cx.i32(3);
        let channel = cx.b.bin(BinOp::And, channel, k);
        let width = element.width(cx, channel);
        let k = cx.i32(4);
        let picks = cx.b.cmp(Pred::IUge, sel, k);
        let k = cx.i32(UNORM.into());
        let is_unorm = cx.b.cmp(Pred::IEq, element.nf, k);
        let zero = cx.i32(0);
        let has = cx.b.cmp(Pred::INe, width, zero);
        let unorm = cx.b.bin(BinOp::And, is_unorm, has);
        let unorm = cx.b.bin(BinOp::And, unorm, picks);
        let k = cx.i32(31);
        let width = cx.b.bin(BinOp::And, width, k);
        let one = cx.i32(1);
        let top = cx.b.bin(BinOp::Shl, one, width);
        let max = cx.b.bin(BinOp::Sub, top, one);
        let max = cx.b.cast(CastOp::UIToFP, max, cx.t.f32);
        let none = cx.f32(0.0);
        let scale = cx.b.select(unorm, max, none);
        let (low, high) = (cx.f32(0.0), cx.f32(1.0));
        let clamped = cx.op_call("dx.op.binary.f32", 35, cx.t.f32, &[cx.t.f32, cx.t.f32], RN, &[reference, low]);
        let clamped = cx.op_call("dx.op.binary.f32", 36, cx.t.f32, &[cx.t.f32, cx.t.f32], RN, &[clamped, high]);
        let quantized = quantized(cx, clamped, scale);
        let reference = cx.b.select(unorm, quantized, reference);
        let func = compare_func(cx, m.ssamp);
        Against { reference, func, scale, unorm }
    }

    /// Whether `texel` (f32) passes.
    fn passes(&self, cx: &mut Ctx<'_, '_>, texel: Value) -> Value {
        let quantized = quantized(cx, texel, self.scale);
        let texel = cx.b.select(self.unorm, quantized, texel);
        compares(cx, self.func, self.reference, texel)
    }
}

/// `x` times `scale` rounded to nearest even (f32s).
fn quantized(cx: &mut Ctx<'_, '_>, x: Value, scale: Value) -> Value {
    let x = cx.b.bin(BinOp::Mul, x, scale);
    cx.op_call("dx.op.unary.f32", 26, cx.t.f32, &[cx.t.f32], RN, &[x])
}

/// The S# in SGPRs from `ssamp`'s DEPTH_COMPARE_FUNC (i32).
fn compare_func(cx: &mut Ctx<'_, '_>, ssamp: u8) -> Value {
    let word0 = cx.get(Slot::from(ssamp));
    let k = cx.i32(12);
    let f = cx.b.bin(BinOp::LShr, word0, k);
    let mask = cx.i32(7);
    cx.b.bin(BinOp::And, f, mask)
}

/// Whether `reference` compared with `texel` under DEPTH_COMPARE_FUNC `func` passes: never, less, equal, less or
/// equal, greater, not equal, greater or equal, always (`reference < texel` for less; not equal holds for a NaN).
fn compares(cx: &mut Ctx<'_, '_>, func: Value, reference: Value, texel: Value) -> Value {
    let preds = [Pred::FOlt, Pred::FOeq, Pred::FOle, Pred::FOgt, Pred::FUne, Pred::FOge];
    let mut pass = cx.b.module.i1(false);
    for (k, pred) in preds.into_iter().enumerate() {
        let is = cx.i32(k as i64 + 1);
        let is = cx.b.cmp(Pred::IEq, func, is);
        let p = cx.b.cmp(pred, reference, texel);
        pass = cx.b.select(is, p, pass);
    }
    let seven = cx.i32(7);
    let always = cx.b.cmp(Pred::IEq, func, seven);
    let yes = cx.b.module.i1(true);
    cx.b.select(always, yes, pass)
}

/// `TextureGather` (`TextureGatherCmp` with `reference`) of a read view at the float coordinates `c` of a 2D image or
/// 2D array, moved by whole texels by `offsets` (x, y): one channel of the four texels a bilinear sample at level 0 would
/// read, in D3D's order (the console's), as four i32 values. A compared gather gives 1.0 where the S#'s comparison of
/// `reference` with the texel passes.
#[allow(clippy::too_many_arguments)]
fn gathered(
    cx: &mut Ctx<'_, '_>,
    view: Value,
    sampler: Value,
    c: &[Value],
    offsets: Option<(Value, Value)>,
    channel: u32,
    reference: Option<Value>,
    float: bool,
) -> Vec<Value> {
    let undef_f = cx.b.module.undef(cx.t.f32);
    let (value_ty, suffix) = if float { (cx.t.f32, "f32") } else { (cx.t.i32, "i32") };
    let ret = res_ret(cx, value_ty, suffix);
    let coords: Vec<Value> = (0..4).map(|i| c.get(i).copied().unwrap_or(undef_f)).collect();
    let zero = cx.i32(0);
    let (x, y) = offsets.unwrap_or((zero, zero));
    let channel = cx.i32(channel.into());
    let base = [&[cx.t.handle, cx.t.handle][..], &[cx.t.f32; 4], &[cx.t.i32; 3]].concat();
    let args = [&[view, sampler][..], &coords, &[x, y, channel]].concat();
    let r = match reference {
        Some(reference) => {
            let params = [&base[..], &[cx.t.f32]].concat();
            let args = [&args[..], &[reference]].concat();
            cx.op_call(&format!("dx.op.textureGatherCmp.{suffix}"), 74, ret, &params, RO, &args)
        }
        None => cx.op_call(&format!("dx.op.textureGather.{suffix}"), 73, ret, &base, RO, &args),
    };
    (0..4)
        .map(|i| {
            let v = cx.b.extract_value(r, i);
            if float { cx.bitcast(v, cx.t.i32) } else { v }
        })
        .collect()
}

/// How [`sampled_at`] picks the level: from the quad's derivatives plus an optional bias, from given derivatives (x
/// then y, as many of each as the view has coordinates to differentiate), at level 0, or at a level.
#[derive(Clone, Copy)]
enum Level<'a> {
    Implicit(Option<Value>),
    Gradients(&'a [Value]),
    Zero,
    At(Value),
}

/// A sample of a float read view at the float coordinates `c` (a cube view's direction and cube) as four i32
/// channels, with zero texel offsets for the first `offsets` of them: `Sample`, `SampleBias`, `SampleGrad` or
/// `SampleLevel` by `level`, or with a `reference` `SampleCmp`, `SampleCmpLevelZero` or `SampleCmpLevel` (shader model
/// 6.7), whose one result is each channel; a level from derivatives clamped to at least `clamp` where given (`_cl`).
#[allow(clippy::too_many_arguments)]
fn sampled_at(
    cx: &mut Ctx<'_, '_>,
    view: Value,
    sampler: Value,
    c: &[Value],
    offsets: usize,
    level: Level<'_>,
    clamp: Option<Value>,
    reference: Option<Value>,
) -> Vec<Value> {
    let undef_f = cx.b.module.undef(cx.t.f32);
    let clamp = clamp.unwrap_or(undef_f);
    let undef = cx.b.module.undef(cx.t.i32);
    let ret = res_ret(cx, cx.t.f32, "f32");
    let coords: Vec<Value> = (0..4).map(|i| c.get(i).copied().unwrap_or(undef_f)).collect();
    let offsets: Vec<Value> = (0..3).map(|i| if i < offsets { cx.i32(0) } else { undef }).collect();
    let base = [&[cx.t.handle, cx.t.handle][..], &[cx.t.f32; 4], &[cx.t.i32; 3]].concat();
    let args = [&[view, sampler][..], &coords, &offsets].concat();
    let f = |n: usize| vec![cx.t.f32; n];
    let (name, opcode, extra_ty, extra): (&str, i64, Vec<_>, Vec<Value>) = match (level, reference) {
        (Level::Gradients(g), _) => {
            let n = g.len() / 2;
            let axis = |d: usize| (0..3).map(|i| if i < n { g[d * n + i] } else { undef_f }).collect::<Vec<_>>();
            ("dx.op.sampleGrad.f32", 63, f(7), [axis(0), axis(1), vec![clamp]].concat())
        }
        (Level::Implicit(None), None) => ("dx.op.sample.f32", 60, f(1), vec![clamp]),
        (Level::Implicit(Some(bias)), None) => ("dx.op.sampleBias.f32", 61, f(2), vec![bias, clamp]),
        (Level::Zero, None) => ("dx.op.sampleLevel.f32", 62, f(1), vec![cx.f32(0.0)]),
        (Level::At(lod), None) => ("dx.op.sampleLevel.f32", 62, f(1), vec![lod]),
        (Level::Implicit(_), Some(r)) => ("dx.op.sampleCmp.f32", 64, f(2), vec![r, clamp]),
        (Level::Zero, Some(r)) => ("dx.op.sampleCmpLevelZero.f32", 65, f(1), vec![r]),
        (Level::At(lod), Some(r)) => ("dx.op.sampleCmpLevel.f32", 224, f(2), vec![r, lod]),
    };
    let params = [&base[..], &extra_ty].concat();
    let args = [&args[..], &extra].concat();
    let r = cx.op_call(name, opcode, ret, &params, RO, &args);
    (0..4)
        .map(|i| {
            let v = cx.b.extract_value(r, if reference.is_some() { 0 } else { i });
            cx.bitcast(v, cx.t.i32)
        })
        .collect()
}

/// A cube sample's face and cube (i32s) from the face the console gives, eight to a layer of a cube array (`v_cubeid`
/// plus 8 times the layer), its nearest integer read; a face past 5 reads as 5. The face's slice, six to a layer from
/// the T#'s first one, is clamped to its last whole cube's last slice (`word4`, the T#'s fourth word, holds its first
/// and last slices), so a layer past the last cube reads that cube's face 5 as the console clamps the slice, where the
/// host would clamp the cube and keep the face.
fn cube_face(cx: &mut Ctx<'_, '_>, id: Value, word4: Value) -> (Value, Value) {
    let id = cx.op_call("dx.op.unary.f32", 26, cx.t.f32, &[cx.t.f32], RN, &[id]);
    let id = cx.b.cast(CastOp::FPToSI, id, cx.t.i32);
    let zero_i = cx.i32(0);
    let id = cx.op_call("dx.op.binary.i32", 37, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[id, zero_i]);
    let (seven, five, three) = (cx.i32(7), cx.i32(5), cx.i32(3));
    let face = cx.b.bin(BinOp::And, id, seven);
    let face = cx.op_call("dx.op.binary.i32", 40, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[face, five]);
    let layer = cx.b.bin(BinOp::LShr, id, three);
    let (six, mask, sixteen, one_i) = (cx.i32(6), cx.i32(0x1FFF), cx.i32(16), cx.i32(1));
    let slice = cx.b.bin(BinOp::Mul, layer, six);
    let slice = cx.b.bin(BinOp::Add, slice, face);
    let last = cx.b.bin(BinOp::And, word4, mask);
    let first = cx.b.bin(BinOp::LShr, word4, sixteen);
    let first = cx.b.bin(BinOp::And, first, mask);
    let slices = cx.b.bin(BinOp::Sub, last, first);
    let slices = cx.b.bin(BinOp::Add, slices, one_i);
    let cubes = cx.b.bin(BinOp::SDiv, slices, six);
    let end = cx.b.bin(BinOp::Mul, cubes, six);
    let end = cx.b.bin(BinOp::Sub, end, one_i);
    let slice = cx.op_call("dx.op.binary.i32", 38, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[slice, end]);
    let slice = cx.op_call("dx.op.binary.i32", 37, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[slice, zero_i]);
    (cx.b.bin(BinOp::URem, slice, six), cx.b.bin(BinOp::UDiv, slice, six))
}

/// Where a cube sample is on the console: the face's coordinates `s` and `t` (f32s), each in [1, 2] across the face
/// (`v_cubesc`/`v_cubetc` over twice the major axis, plus 1.5), and the face and cube [`cube_face`] reads (i32s).
#[derive(Clone, Copy)]
struct OnFace {
    s: Value,
    t: Value,
    face: Value,
    cube: Value,
}

/// A cube sample's address as the host's cube-array views take it, from where it is on the console (`at`; `a` the
/// address, the level after its first three). The host takes a direction and the cube: the major axis ±1 and the other
/// two 2(s - 1.5) and 2(t - 1.5), signed as `v_cubesc` and `v_cubetc` sign them, exact for s and t in [1, 2], so the
/// host's projection gives the face and coordinates back. Derivatives of s and t become the direction's, twice them
/// along the face's axes and 0 along the major one, which the same projection turns back into them. Returns x, y, z and
/// the cube, then the address's level if it has one; and the direction's derivatives, three along x then three along y.
fn cube_direction(cx: &mut Ctx<'_, '_>, a: &[Value], g: &[Value], at: OnFace) -> (Vec<Value>, Vec<Value>) {
    let (half, two, one, minus_one, zero) = (cx.f32(1.5), cx.f32(2.0), cx.f32(1.0), cx.f32(-1.0), cx.f32(0.0));
    let along = |cx: &mut Ctx<'_, '_>, x: Value| {
        let x = cx.b.bin(BinOp::Sub, x, half);
        cx.b.bin(BinOp::Mul, x, two)
    };
    let (sc, tc) = (along(cx, at.s), along(cx, at.t));
    let face = at.face;
    let layer = cx.b.cast(CastOp::UIToFP, at.cube, cx.t.f32);
    let is: Vec<Value> = (0..5)
        .map(|f| {
            let k = cx.i32(f);
            cx.b.cmp(Pred::IEq, face, k)
        })
        .collect();
    let pick = |cx: &mut Ctx<'_, '_>, by_face: [Value; 6]| (0..5).rev().fold(by_face[5], |r, f| cx.b.select(is[f], by_face[f], r));
    let neg = |cx: &mut Ctx<'_, '_>, x: Value| cx.b.bin(BinOp::Mul, x, minus_one);
    let (nsc, ntc) = (neg(cx, sc), neg(cx, tc));
    let x = pick(cx, [one, minus_one, sc, sc, sc, nsc]);
    let y = pick(cx, [ntc, ntc, one, minus_one, ntc, ntc]);
    let z = pick(cx, [nsc, sc, tc, ntc, one, minus_one]);
    let mut gradients = Vec::new();
    for d in g.chunks(2).filter(|d| d.len() == 2) {
        let (ds, dt) = (cx.b.bin(BinOp::Mul, d[0], two), cx.b.bin(BinOp::Mul, d[1], two));
        let (nds, ndt) = (neg(cx, ds), neg(cx, dt));
        gradients.push(pick(cx, [zero, zero, ds, ds, ds, nds]));
        gradients.push(pick(cx, [ndt, ndt, zero, zero, ndt, ndt]));
        gradients.push(pick(cx, [nds, ds, dt, ndt, zero, zero]));
    }
    ([&[x, y, z, layer][..], &a[3..]].concat(), gradients)
}

/// The texel under the float coordinates `c`, clamped to the image, at its first level: what a sample reads of an
/// integer format, which the host doesn't filter, through the read view or a write view. A layer is the nearest one.
fn nearest(cx: &mut Ctx<'_, '_>, view: Value, written: bool, c: &[Value], dim: u8, float: bool) -> Vec<Value> {
    let undef = cx.b.module.undef(cx.t.i32);
    let layer = match dim {
        4 => Some(1),
        5 => Some(2),
        _ => None,
    };
    let dims_ty = cx.b.module.ty(Type::Struct(Some("dx.types.Dimensions".into()), vec![cx.t.i32; 4]));
    let level = if written { undef } else { cx.i32(0) };
    let dims = cx.op_call("dx.op.getDimensions", 72, dims_ty, &[cx.t.handle, cx.t.i32], RO, &[view, level]);
    let texel: Vec<Value> = (0..3)
        .map(|i| {
            if i >= c.len() {
                return undef;
            }
            let size = cx.b.extract_value(dims, i as u32);
            let at = if Some(i) == layer {
                cx.op_call("dx.op.unary.f32", 26, cx.t.f32, &[cx.t.f32], RN, &[c[i]])
            } else {
                let n = cx.b.cast(CastOp::UIToFP, size, cx.t.f32);
                let x = cx.b.bin(BinOp::Mul, c[i], n);
                cx.op_call("dx.op.unary.f32", 27, cx.t.f32, &[cx.t.f32], RN, &[x])
            };
            let at = cx.b.cast(CastOp::FPToSI, at, cx.t.i32);
            let one = cx.i32(1);
            let last = cx.b.bin(BinOp::Sub, size, one);
            let zero = cx.i32(0);
            let at = cx.op_call("dx.op.binary.i32", 37, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[at, zero]);
            cx.op_call("dx.op.binary.i32", 38, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[at, last])
        })
        .collect();
    texture_load(cx, view, level, &texel, float)
}

/// What a sample at level 0 does as the S# in SGPRs says when the program runs, as the host's sampler made from it
/// does: point or bilinear by the magnifying filter, or the minifying one where the T#'s MIN_LOD or the sample's level
/// is above 0 (an anisotropic filter as bilinear), each axis's addressing as the host's (the half-border modes as the
/// border, the mirror-once modes as mirror once and clamp) and the border colour its BORDER_COLOR_TYPE names. A write
/// view can't be sampled, so a sample through one filters its texels in the shader; one whose S# asks for what this
/// doesn't do ([`Filter::unfiltered`]) takes the read view, which may read the level as it was before this dispatch's
/// stores (D3D12 leaves that read undefined; the console's texture cache isn't coherent with them either). An
/// anisotropic filter on either axis makes both bilinear, as the host's sampler does; FORCE_UNNORMALIZED isn't read.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Filter {
    /// Bilinear when magnifying and when minifying (i1s).
    linear: [Value; 2],
    /// Each axis's SQ_TEX_CLAMP mode (i32s).
    clamp: [Value; 3],
    /// BORDER_COLOR_TYPE: an index into [`BORDERS`] (i32).
    border: Value,
    /// Whether a cube's footprint wraps onto the faces beside it: DISABLE_CUBE_WRAP (word 0, bit 28) clear (i1).
    wrap: Value,
}

/// The border colours BORDER_COLOR_TYPE names but the table's.
const BORDERS: [[f32; 4]; 3] = [[0.0; 4], [0.0, 0.0, 0.0, 1.0], [1.0; 4]];

impl Filter {
    /// The filter of the S# in SGPRs from `ssamp`.
    fn read(cx: &mut Ctx<'_, '_>, ssamp: u8) -> Filter {
        let word = |cx: &mut Ctx<'_, '_>, k: u16| cx.get(Slot::from(ssamp) + k);
        let field = |cx: &mut Ctx<'_, '_>, w: Value, shift: u32, mask: u32| {
            let s = cx.i32(shift.into());
            let v = cx.b.bin(BinOp::LShr, w, s);
            let m = cx.i32(mask.into());
            cx.b.bin(BinOp::And, v, m)
        };
        let (w0, w2, w3) = (word(cx, 0), word(cx, 2), word(cx, 3));
        let [mag, min] = [20, 22].map(|shift| field(cx, w2, shift, 3));
        let (one, two) = (cx.i32(1), cx.i32(2));
        let aniso_mag = cx.b.cmp(Pred::IUge, mag, two);
        let aniso_min = cx.b.cmp(Pred::IUge, min, two);
        let aniso = cx.b.bin(BinOp::Or, aniso_mag, aniso_min);
        let linear = [mag, min].map(|f| {
            let f = cx.b.cmp(Pred::IUge, f, one);
            cx.b.bin(BinOp::Or, f, aniso)
        });
        let clamp = [0, 3, 6].map(|shift| field(cx, w0, shift, 7));
        let border = field(cx, w3, 30, 3);
        let disabled = field(cx, w0, 28, 1);
        let zero = cx.i32(0);
        let wrap = cx.b.cmp(Pred::IEq, disabled, zero);
        Filter { linear, clamp, border, wrap }
    }

    /// Whether the S# in SGPRs from `ssamp` asks for what [`filtered`] or [`gathered_written`] doesn't do: unnormalized
    /// coordinates, a MIN_LOD above 0 or the border colour table, and for a sample (not a gather, which neither biases
    /// nor reduces) a LOD bias or a min or max reduction.
    fn unfiltered(cx: &mut Ctx<'_, '_>, ssamp: u8, gather: bool) -> Value {
        let word = |cx: &mut Ctx<'_, '_>, k: u16| cx.get(Slot::from(ssamp) + k);
        let (w0, w1, w2, w3) = (word(cx, 0), word(cx, 1), word(cx, 2), word(cx, 3));
        let any = |cx: &mut Ctx<'_, '_>, w: Value, mask: u32| {
            let m = cx.i32(i64::from(mask));
            let v = cx.b.bin(BinOp::And, w, m);
            let zero = cx.i32(0);
            cx.b.cmp(Pred::INe, v, zero)
        };
        let unnormalized = any(cx, w0, 1 << 15);
        let min_lod = any(cx, w1, 0xFFF);
        let mask = cx.i32(3 << 30);
        let table = cx.b.bin(BinOp::And, w3, mask);
        let table = cx.b.cmp(Pred::IEq, table, mask);
        let a = cx.b.bin(BinOp::Or, unnormalized, min_lod);
        let mut unfiltered = cx.b.bin(BinOp::Or, a, table);
        if !gather {
            let reduction = any(cx, w0, 3 << 29);
            let bias = any(cx, w2, 0x3FFF);
            let b = cx.b.bin(BinOp::Or, reduction, bias);
            unfiltered = cx.b.bin(BinOp::Or, unfiltered, b);
        }
        unfiltered
    }
}

/// The level a sample with implicit derivatives through `view` and `sampler` picks at the float coordinates `c` (its
/// spatial ones), before any clamp: `CalculateLevelOfDetailUnclamped`, which reads the view's size only.
/// Whether the i1 `x` holds in any lane of the quad: it or its `QuadReadAcrossX`, `Y` or `Diagonal`.
fn quad_any(cx: &mut Ctx<'_, '_>, x: Value) -> Value {
    let (one, zero) = (cx.i32(1), cx.i32(0));
    let v = cx.b.select(x, one, zero);
    let mut any = v;
    for kind in 0..3 {
        let kind = cx.b.module.i8(kind);
        let other = cx.op_call("dx.op.quadOp.i32", 123, cx.t.i32, &[cx.t.i32, cx.t.i8], NU, &[v, kind]);
        any = cx.b.bin(BinOp::Or, any, other);
    }
    cx.b.cmp(Pred::INe, any, zero)
}

fn implicit_lod(cx: &mut Ctx<'_, '_>, view: Value, sampler: Value, c: &[Value]) -> Value {
    let undef = cx.b.module.undef(cx.t.f32);
    let coords: Vec<Value> = (0..3).map(|i| c.get(i).copied().unwrap_or(undef)).collect();
    let clamped = cx.b.module.i1(false);
    let params = [&[cx.t.handle, cx.t.handle][..], &[cx.t.f32; 3], &[cx.t.i1]].concat();
    let args = [&[view, sampler][..], &coords, &[clamped]].concat();
    cx.op_call("dx.op.calculateLOD.f32", 81, cx.t.f32, &params, RO, &args)
}

/// A float image's sample at level 0 through the write view `view`, filtered here as `f` says, at the float coordinates
/// `c`: each axis's one or two texels addressed by its mode, outside the image the border colour, weighted and summed
/// in the order the reference interpreter sums them, both ways and the one the filter picks kept. A layer is the
/// nearest one. Its four channels as raw bits. Compared (`compared`, with the T#'s word 3), each texel (the border colour
/// outside the image) is the channel DST_SEL's x picks, as [`gathered_written`] picks it, and is 1.0 where the
/// comparison passes it, else 0, before it is weighted: percentage-closer filtering, as D3D's comparison filter
/// compares each texel and then filters, its one result in each channel.
fn filtered(
    cx: &mut Ctx<'_, '_>,
    view: Value,
    f: &Filter,
    c: &[Value],
    dim: u8,
    minified: Value,
    compared: Option<(&Against, Value)>,
) -> Vec<Value> {
    let [mag, min] = f.linear;
    let linear = cx.b.select(minified, min, mag);
    let bilinear = filtered_as(cx, view, f, true, c, dim, compared);
    let point = filtered_as(cx, view, f, false, c, dim, compared);
    bilinear.into_iter().zip(point).map(|(a, b)| cx.b.select(linear, a, b)).collect()
}

/// The texels a sample through `view` reads at the float coordinates `c` as `f` addresses them, point or bilinear, at
/// level `mip` (undefined for level 0 of a write view), moved by the texel offsets `offsets` where given: each one's
/// coordinates (the layer last), whether it is inside the image where its mode has a border, and its weight where
/// bilinear. In the order the reference interpreter sums them: the first axis outermost.
#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn taps(
    cx: &mut Ctx<'_, '_>,
    view: Value,
    f: &Filter,
    linear: bool,
    c: &[Value],
    dim: u8,
    mip: Value,
    offsets: Option<(Value, Value)>,
) -> Vec<(Vec<Value>, Option<Value>, Option<Value>)> {
    let (spatial, layer) = match dim {
        0 => (1, None),
        1 => (2, None),
        2 => (3, None),
        4 => (1, Some(1)),
        _ => (2, Some(2)),
    };
    let dims_ty = cx.b.module.ty(Type::Struct(Some("dx.types.Dimensions".into()), vec![cx.t.i32; 4]));
    let dims = cx.op_call("dx.op.getDimensions", 72, dims_ty, &[cx.t.handle, cx.t.i32], RO, &[view, mip]);
    let mut taps: Vec<(Vec<Value>, Option<Value>, Option<Value>)> = vec![(Vec::new(), None, None)];
    for (d, &mode) in f.clamp.iter().enumerate().take(spatial) {
        let n = cx.b.extract_value(dims, d as u32);
        let nf = cx.b.cast(CastOp::UIToFP, n, cx.t.f32);
        let x = cx.b.bin(BinOp::Mul, c[d], nf);
        let floor = |cx: &mut Ctx<'_, '_>, x: Value| cx.op_call("dx.op.unary.f32", 27, cx.t.f32, &[cx.t.f32], RN, &[x]);
        let along: Vec<(Value, Option<Value>)> = if linear {
            let half = cx.f32(0.5);
            let x = cx.b.bin(BinOp::Sub, x, half);
            let below = floor(cx, x);
            let fraction = cx.b.bin(BinOp::Sub, x, below);
            let one = cx.f32(1.0);
            let rest = cx.b.bin(BinOp::Sub, one, fraction);
            let i = cx.b.cast(CastOp::FPToSI, below, cx.t.i32);
            let i = match offsets {
                Some((x, y)) if d < 2 => cx.b.bin(BinOp::Add, i, if d == 0 { x } else { y }),
                _ => i,
            };
            let k = cx.i32(1);
            let next = cx.b.bin(BinOp::Add, i, k);
            vec![(i, Some(rest)), (next, Some(fraction))]
        } else {
            let below = floor(cx, x);
            vec![(cx.b.cast(CastOp::FPToSI, below, cx.t.i32), None)]
        };
        let along: Vec<(Value, Option<Value>, Option<Value>)> = along
            .into_iter()
            .map(|(i, w)| {
                let (at, inside) = place_read(cx, mode, i, n);
                (at, inside, w)
            })
            .collect();
        let mut next = Vec::new();
        for (at, inside, w) in &taps {
            for &(i, ins, v) in &along {
                let inside = match (*inside, ins) {
                    (Some(a), Some(b)) => Some(cx.b.bin(BinOp::And, a, b)),
                    (a, b) => a.or(b),
                };
                let w = match (*w, v) {
                    (Some(a), Some(b)) => Some(cx.b.bin(BinOp::Mul, a, b)),
                    (a, b) => a.or(b),
                };
                next.push(([&at[..], &[i]].concat(), inside, w));
            }
        }
        taps = next;
    }
    if let Some(k) = layer {
        let size = cx.b.extract_value(dims, k as u32);
        let at = cx.op_call("dx.op.unary.f32", 26, cx.t.f32, &[cx.t.f32], RN, &[c[k]]);
        let at = cx.b.cast(CastOp::FPToSI, at, cx.t.i32);
        let one = cx.i32(1);
        let last = cx.b.bin(BinOp::Sub, size, one);
        let at = clamped(cx, at, last);
        for tap in &mut taps {
            tap.0.push(at);
        }
    }
    taps
}

/// The border colour `f`'s BORDER_COLOR_TYPE names, as four f32s.
fn border_colour(cx: &mut Ctx<'_, '_>, f: &Filter) -> Vec<Value> {
    (0..4)
        .map(|ch| {
            let mut v = cx.f32(BORDERS[0][ch]);
            for (k, b) in BORDERS.iter().enumerate().skip(1) {
                let is = cx.i32(k as i64);
                let is = cx.b.cmp(Pred::IEq, f.border, is);
                let b = cx.f32(b[ch]);
                v = cx.b.select(is, b, v);
            }
            v
        })
        .collect()
}

/// [`filtered`] with bilinear filtering or point sampling.
#[allow(clippy::too_many_arguments)]
fn filtered_as(
    cx: &mut Ctx<'_, '_>,
    view: Value,
    f: &Filter,
    linear: bool,
    c: &[Value],
    dim: u8,
    compared: Option<(&Against, Value)>,
) -> Vec<Value> {
    let undef = cx.b.module.undef(cx.t.i32);
    let taps = taps(cx, view, f, linear, c, dim, undef, None);
    let border = border_colour(cx, f);
    let mut sum: Vec<Value> = Vec::new();
    for (at, inside, w) in taps {
        let at: Vec<Value> = (0..3).map(|i| at.get(i).copied().unwrap_or(undef)).collect();
        let texel = texture_load(cx, view, undef, &at, true);
        let texel: Vec<Value> = texel
            .iter()
            .zip(&border)
            .map(|(&t, &b)| {
                let v = cx.bitcast(t, cx.t.f32);
                let v = match inside {
                    Some(inside) => cx.b.select(inside, v, b),
                    None => v,
                };
                cx.bitcast(v, cx.t.i32)
            })
            .collect();
        let texel: Vec<Value> = match compared {
            Some((_, word3)) => vec![select(cx, word3, 0, &texel, true)],
            None => texel,
        };
        let values: Vec<Value> = texel
            .iter()
            .map(|&t| {
                let v = cx.bitcast(t, cx.t.f32);
                let v = match compared {
                    Some((against, _)) => {
                        let pass = against.passes(cx, v);
                        let (one, zero) = (cx.f32(1.0), cx.f32(0.0));
                        cx.b.select(pass, one, zero)
                    }
                    None => v,
                };
                match w {
                    Some(w) => cx.b.bin(BinOp::Mul, w, v),
                    None => v,
                }
            })
            .collect();
        sum = if sum.is_empty() { values } else { sum.iter().zip(values).map(|(&s, v)| cx.b.bin(BinOp::Add, s, v)).collect() };
    }
    (0..4).map(|ch| cx.bitcast(sum[ch % sum.len()], cx.t.i32)).collect()
}

/// A float cube's sample at level 0 through the write view `view`, a 2D array of six faces a cube, filtered here as
/// `f` says at `at`. With the S#'s cube wrap, as the console's cube addressing does ([`seamless`]); without it
/// (DISABLE_CUBE_WRAP, which RADV sets for Vulkan's non-seamless cube maps), each face alone as a 2D array's slice with
/// the S#'s addressing and border colour ([`filtered`]). Its four channels as raw bits. Compared (`compared`, with the
/// T#'s word 3), percentage-closer as [`filtered`] is, its one result in each channel.
fn filtered_cube(
    cx: &mut Ctx<'_, '_>,
    view: Value,
    f: &Filter,
    at: OnFace,
    minified: Value,
    compared: Option<(&Against, Value)>,
) -> Vec<Value> {
    let [mag, min] = f.linear;
    let linear = cx.b.select(minified, min, mag);
    let wrapped = seamless(cx, view, linear, at, compared);
    let one = cx.f32(1.0);
    let (u, v) = (cx.b.bin(BinOp::Sub, at.s, one), cx.b.bin(BinOp::Sub, at.t, one));
    let six = cx.i32(6);
    let slice = cx.b.bin(BinOp::Mul, at.cube, six);
    let slice = cx.b.bin(BinOp::Add, slice, at.face);
    let slice = cx.b.cast(CastOp::UIToFP, slice, cx.t.f32);
    let alone = filtered(cx, view, f, &[u, v, slice], 5, minified, compared);
    wrapped.into_iter().zip(alone).map(|(a, b)| cx.b.select(f.wrap, a, b)).collect()
}

/// One third, which a cube corner's missing texel's weight is multiplied by.
const THIRD: f32 = 1.0 / 3.0;

/// A float cube's sample at level 0 through the write view `view` at `at`, filtered here across the faces by the rule
/// the Core follows for the console's cube wrap, D3D11.3's TextureCube edge and corner handling and Vulkan's cube map
/// edge handling, unverified against RDNA2 hardware: the S#'s address modes ignored, the face coordinates clamped to
/// the face (an assumption too), point the texel under them, and of a bilinear footprint, a tap off the face in one
/// axis the texel beside the edge on the face there ([`beside`]) and one off it in both, a corner the faces don't have,
/// dropped and its weight shared evenly among the other three, the sum taken in the order the reference interpreter
/// takes it. Point when `linear` is false. Its four channels as raw bits. Compared, each texel is the channel DST_SEL's x
/// picks and 1.0 where `compared` passes it, else 0, before it is weighted, its one result in each channel.
fn seamless(cx: &mut Ctx<'_, '_>, view: Value, linear: Value, at: OnFace, compared: Option<(&Against, Value)>) -> Vec<Value> {
    let undef = cx.b.module.undef(cx.t.i32);
    let dims_ty = cx.b.module.ty(Type::Struct(Some("dx.types.Dimensions".into()), vec![cx.t.i32; 4]));
    let dims = cx.op_call("dx.op.getDimensions", 72, dims_ty, &[cx.t.handle, cx.t.i32], RO, &[view, undef]);
    let n = cx.b.extract_value(dims, 0);
    let nf = cx.b.cast(CastOp::UIToFP, n, cx.t.f32);
    let (zero, one, half) = (cx.f32(0.0), cx.f32(1.0), cx.f32(0.5));
    let six = cx.i32(6);
    let base = cx.b.bin(BinOp::Mul, at.cube, six);
    let floor = |cx: &mut Ctx<'_, '_>, x: Value| cx.op_call("dx.op.unary.f32", 27, cx.t.f32, &[cx.t.f32], RN, &[x]);
    let across = |cx: &mut Ctx<'_, '_>, c: Value| {
        let x = cx.b.bin(BinOp::Sub, c, one);
        let x = cx.op_call("dx.op.binary.f32", 35, cx.t.f32, &[cx.t.f32, cx.t.f32], RN, &[x, zero]);
        let x = cx.op_call("dx.op.binary.f32", 36, cx.t.f32, &[cx.t.f32, cx.t.f32], RN, &[x, one]);
        cx.b.bin(BinOp::Mul, x, nf)
    };
    let (x, y) = (across(cx, at.s), across(cx, at.t));
    let load = |cx: &mut Ctx<'_, '_>, face: Value, i: Value, j: Value| {
        let slice = cx.b.bin(BinOp::Add, base, face);
        let texel = texture_load(cx, view, undef, &[i, j, slice], true);
        let texel = match compared {
            Some((_, word3)) => vec![select(cx, word3, 0, &texel, true)],
            None => texel,
        };
        texel
            .into_iter()
            .map(|t| {
                let v = cx.bitcast(t, cx.t.f32);
                let Some((against, _)) = compared else { return v };
                let pass = against.passes(cx, v);
                let (one, zero) = (cx.f32(1.0), cx.f32(0.0));
                cx.b.select(pass, one, zero)
            })
            .collect::<Vec<_>>()
    };
    let one_i = cx.i32(1);
    let last = cx.b.bin(BinOp::Sub, n, one_i);
    let near = |cx: &mut Ctx<'_, '_>, x: Value| {
        let i = floor(cx, x);
        let i = cx.b.cast(CastOp::FPToSI, i, cx.t.i32);
        clamped(cx, i, last)
    };
    let (i, j) = (near(cx, x), near(cx, y));
    let point = load(cx, at.face, i, j);
    let corner = |cx: &mut Ctx<'_, '_>, x: Value| {
        let x = cx.b.bin(BinOp::Sub, x, half);
        let below = floor(cx, x);
        let fraction = cx.b.bin(BinOp::Sub, x, below);
        let rest = cx.b.bin(BinOp::Sub, one, fraction);
        let i = cx.b.cast(CastOp::FPToSI, below, cx.t.i32);
        let next = cx.b.bin(BinOp::Add, i, one_i);
        [(i, rest), (next, fraction)]
    };
    let (xs, ys) = (corner(cx, x), corner(cx, y));
    let mut taps = Vec::new();
    for &(i, wx) in &xs {
        for &(j, wy) in &ys {
            let w = cx.b.bin(BinOp::Mul, wx, wy);
            let off_i = cx.b.cmp(Pred::IUge, i, n);
            let off_j = cx.b.cmp(Pred::IUge, j, n);
            let missing = cx.b.bin(BinOp::And, off_i, off_j);
            let (face, i, j) = beside(cx, n, at.face, i, j);
            let texel = load(cx, face, i, j);
            taps.push((w, missing, texel));
        }
    }
    let mut missing_weight = zero;
    for &(w, missing, _) in &taps {
        let w = cx.b.select(missing, w, zero);
        missing_weight = cx.b.bin(BinOp::Add, missing_weight, w);
    }
    let third = cx.f32(THIRD);
    let share = cx.b.bin(BinOp::Mul, missing_weight, third);
    let mut sum: Vec<Value> = Vec::new();
    for (w, missing, texel) in taps {
        let w = cx.b.bin(BinOp::Add, w, share);
        let values: Vec<Value> = texel
            .into_iter()
            .map(|t| {
                let v = cx.b.bin(BinOp::Mul, w, t);
                cx.b.select(missing, zero, v)
            })
            .collect();
        sum = if sum.is_empty() { values } else { sum.iter().zip(values).map(|(&s, v)| cx.b.bin(BinOp::Add, s, v)).collect() };
    }
    let picked: Vec<Value> = sum.into_iter().zip(point).map(|(b, p)| cx.b.select(linear, b, p)).collect();
    (0..4).map(|ch| cx.bitcast(picked[ch % picked.len()], cx.t.i32)).collect()
}

/// The face and texel (i32s) a cube's texel `i`, `j` of face `face`, `n` texels square, is: itself on the face, and off
/// it in one axis the texel beside the edge on the face there. The texel's centre, in units of half a texel from the
/// face's centre, is the direction (2i + 1 - n, 2j + 1 - n) along the face's axes and n along its major one, as
/// `v_cubesc` and `v_cubetc` sign them; its major axis, which `v_cubeid` picks, is the face it is on, and its
/// coordinates there turn back into a texel, the old major axis's ±n the edge's row or column.
fn beside(cx: &mut Ctx<'_, '_>, n: Value, face: Value, i: Value, j: Value) -> (Value, Value, Value) {
    let (one, two, zero) = (cx.i32(1), cx.i32(2), cx.i32(0));
    let centre = |cx: &mut Ctx<'_, '_>, i: Value| {
        let x = cx.b.bin(BinOp::Mul, i, two);
        let x = cx.b.bin(BinOp::Add, x, one);
        cx.b.bin(BinOp::Sub, x, n)
    };
    let (sc, tc) = (centre(cx, i), centre(cx, j));
    let neg = |cx: &mut Ctx<'_, '_>, x: Value| cx.b.bin(BinOp::Sub, zero, x);
    let (nsc, ntc, nn) = (neg(cx, sc), neg(cx, tc), neg(cx, n));
    let pick = |cx: &mut Ctx<'_, '_>, face: Value, by_face: [Value; 6]| {
        (0..5).rev().fold(by_face[5], |r, f| {
            let k = cx.i32(f as i64);
            let is = cx.b.cmp(Pred::IEq, face, k);
            cx.b.select(is, by_face[f], r)
        })
    };
    let x = pick(cx, face, [n, nn, sc, sc, sc, nsc]);
    let y = pick(cx, face, [ntc, ntc, n, nn, ntc, ntc]);
    let z = pick(cx, face, [nsc, sc, tc, ntc, n, nn]);
    let (nx, ny, nz) = (neg(cx, x), neg(cx, y), neg(cx, z));
    let abs = |cx: &mut Ctx<'_, '_>, v: Value, nv: Value| cx.op_call("dx.op.binary.i32", 37, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[v, nv]);
    let (ax, ay, az) = (abs(cx, x, nx), abs(cx, y, ny), abs(cx, z, nz));
    let sign = |cx: &mut Ctx<'_, '_>, v: Value, positive: i64| {
        let is = cx.b.cmp(Pred::ISlt, v, zero);
        let (p, m) = (cx.i32(positive), cx.i32(positive + 1));
        cx.b.select(is, m, p)
    };
    let z_over_x = cx.b.cmp(Pred::ISge, az, ax);
    let z_over_y = cx.b.cmp(Pred::ISge, az, ay);
    let z_major = cx.b.bin(BinOp::And, z_over_x, z_over_y);
    let y_major = cx.b.cmp(Pred::ISge, ay, ax);
    let (fz, fy, fx) = (sign(cx, z, 4), sign(cx, y, 2), sign(cx, x, 0));
    let to = cx.b.select(y_major, fy, fx);
    let to = cx.b.select(z_major, fz, to);
    let s = pick(cx, to, [nz, z, x, x, x, nx]);
    let t = pick(cx, to, [ny, ny, z, nz, ny, ny]);
    let last = cx.b.bin(BinOp::Sub, n, one);
    let texel = |cx: &mut Ctx<'_, '_>, c: Value| {
        let x = cx.b.bin(BinOp::Add, c, last);
        let x = cx.b.bin(BinOp::AShr, x, one);
        clamped(cx, x, last)
    };
    (to, texel(cx, s), texel(cx, t))
}

/// Texel `i` of an axis `n` texels long under SQ_TEX_CLAMP `mode`, as the host addresses it, and for a border mode
/// whether it is inside the image.
fn place(cx: &mut Ctx<'_, '_>, mode: u32, i: Value, n: Value) -> (Value, Option<Value>) {
    let (zero, one) = (cx.i32(0), cx.i32(1));
    let at_least_one = cx.op_call("dx.op.binary.i32", 39, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[n, one]);
    let last = cx.b.bin(BinOp::Sub, n, one);
    let modulo = |cx: &mut Ctx<'_, '_>, x: Value, m: Value| {
        let r = cx.b.bin(BinOp::SRem, x, m);
        let negative = cx.b.cmp(Pred::ISlt, r, zero);
        let up = cx.b.bin(BinOp::Add, r, m);
        cx.b.select(negative, up, r)
    };
    match mode {
        0 => (modulo(cx, i, at_least_one), None),
        1 => {
            let period = cx.b.bin(BinOp::Shl, at_least_one, one);
            let m = modulo(cx, i, period);
            let back = cx.b.bin(BinOp::Sub, period, one);
            let back = cx.b.bin(BinOp::Sub, back, m);
            let high = cx.b.cmp(Pred::ISge, m, at_least_one);
            (cx.b.select(high, back, m), None)
        }
        2 => (clamped(cx, i, last), None),
        3 | 5 | 7 => {
            let negative = cx.b.cmp(Pred::ISlt, i, zero);
            let minus_one = cx.i32(-1);
            let flipped = cx.b.bin(BinOp::Sub, minus_one, i);
            let j = cx.b.select(negative, flipped, i);
            (clamped(cx, j, last), None)
        }
        _ => {
            let inside = cx.b.cmp(Pred::IUlt, i, n);
            (cx.b.select(inside, i, zero), Some(inside))
        }
    }
}

/// [`place`] under the mode `mode` (i32) holds as the program runs.
fn place_read(cx: &mut Ctx<'_, '_>, mode: Value, i: Value, n: Value) -> (Value, Option<Value>) {
    let (wrap, _) = place(cx, 0, i, n);
    let (mirror, _) = place(cx, 1, i, n);
    let (clamp, _) = place(cx, 2, i, n);
    let (once, _) = place(cx, 3, i, n);
    let (border, inside) = place(cx, 4, i, n);
    let inside = inside.expect("a border mode's inside");
    let is = |cx: &mut Ctx<'_, '_>, k: i64| {
        let k = cx.i32(k);
        cx.b.cmp(Pred::IEq, mode, k)
    };
    let (one, low) = (cx.i32(1), cx.i32(3));
    let odd = cx.b.bin(BinOp::And, mode, one);
    let odd = cx.b.cmp(Pred::IEq, odd, one);
    let high = cx.b.cmp(Pred::IUgt, mode, low);
    let yes = cx.b.module.i1(true);
    let bordered = cx.b.bin(BinOp::Xor, odd, yes);
    let bordered = cx.b.bin(BinOp::And, high, bordered);
    let mut at = cx.b.select(bordered, border, once);
    let picks = [(2, clamp), (1, mirror), (0, wrap)];
    for (k, v) in picks {
        let c = is(cx, k);
        at = cx.b.select(c, v, at);
    }
    (at, Some(cx.b.select(bordered, inside, yes)))
}

/// Whether the T# in SGPRs from `srsrc` clamps a sample's LOD above 0 (its MIN_LOD).
fn t_min_lod(cx: &mut Ctx<'_, '_>, srsrc: u8) -> Value {
    let word1 = cx.get(Slot::from(srsrc) + 1);
    let k = cx.i32(0xFFF << 8);
    let min_lod = cx.b.bin(BinOp::And, word1, k);
    let zero = cx.i32(0);
    cx.b.cmp(Pred::INe, min_lod, zero)
}

/// Whether a sample at level 0 through the T# in SGPRs from `srsrc` reads past its first level: its MIN_LOD clamps the
/// LOD above 0 and it has more than one level. The write view holds the first level only.
fn past_level_0(cx: &mut Ctx<'_, '_>, srsrc: u8) -> Value {
    let clamped = t_min_lod(cx, srsrc);
    let levels = more_than_one_level(cx, srsrc);
    cx.b.bin(BinOp::And, clamped, levels)
}

/// Whether a sample at `level` (f32) through the T# in SGPRs from `srsrc` reads past its first level: the T# has more
/// than one level, and the level or its MIN_LOD is above 0.
fn reads_past_level_0(cx: &mut Ctx<'_, '_>, srsrc: u8, ssamp: u8, level: Value) -> Value {
    let clamped = t_min_lod(cx, srsrc);
    let above = level_above_0(cx, ssamp, level);
    let above = cx.b.bin(BinOp::Or, clamped, above);
    let levels = more_than_one_level(cx, srsrc);
    cx.b.bin(BinOp::And, above, levels)
}

/// Whether a sample at `level` (f32) minifies under the S# in SGPRs from `ssamp`, as D3D clamps the level to the
/// S#'s MAX_LOD first: the level is above 0 or NaN (which the clamp makes MAX_LOD), and MAX_LOD is above 0.
fn level_above_0(cx: &mut Ctx<'_, '_>, ssamp: u8, level: Value) -> Value {
    let zero = cx.f32(0.0);
    let above = cx.b.cmp(Pred::FUgt, level, zero);
    let word1 = cx.get(Slot::from(ssamp) + 1);
    let mask = cx.i32(0xFFF << 12);
    let max_lod = cx.b.bin(BinOp::And, word1, mask);
    let none = cx.i32(0);
    let max_lod = cx.b.cmp(Pred::INe, max_lod, none);
    cx.b.bin(BinOp::And, above, max_lod)
}

/// Whether the T# in SGPRs from `srsrc` has more than one level: its BASE_LEVEL and LAST_LEVEL differ.
fn more_than_one_level(cx: &mut Ctx<'_, '_>, srsrc: u8) -> Value {
    let word3 = cx.get(Slot::from(srsrc) + 3);
    let (k, mask) = (cx.i32(12), cx.i32(0xF));
    let base = cx.b.bin(BinOp::LShr, word3, k);
    let base = cx.b.bin(BinOp::And, base, mask);
    let k = cx.i32(16);
    let last = cx.b.bin(BinOp::LShr, word3, k);
    let last = cx.b.bin(BinOp::And, last, mask);
    cx.b.cmp(Pred::INe, base, last)
}

/// `x` clamped to [0, last].
fn clamped(cx: &mut Ctx<'_, '_>, x: Value, last: Value) -> Value {
    let zero = cx.i32(0);
    let x = cx.op_call("dx.op.binary.i32", 37, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[x, zero]);
    cx.op_call("dx.op.binary.i32", 38, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[x, last])
}

/// The remap position (`Ctx::console_slot`) of the descriptor at `place`, in a table or heap of `stride`-byte
/// descriptors: of the console slot its offset plus the SGPR offset of its load (when it has one) name, or the one the
/// shadow register holds.
fn position(cx: &mut Ctx<'_, '_>, place: &Place, stride: u32) -> Value {
    let (k, offset, load) = match *place {
        Place::At { k, offset, load } => (k, offset, load),
        Place::Followed { shadow, .. } => return cx.get(shadow),
    };
    let mut offset = cx.i32(offset);
    if let Some(load) = load {
        let s = cx.soffsets[&load];
        offset = cx.b.bin(BinOp::Add, offset, s);
    }
    let shift = cx.i32(stride.trailing_zeros().into());
    let slot = cx.b.bin(BinOp::LShr, offset, shift);
    cx.console_slot(k, slot)
}

fn res_ret(cx: &mut Ctx<'_, '_>, value: crate::dxil::TypeId, suffix: &str) -> crate::dxil::TypeId {
    cx.b.module.ty(Type::Struct(Some(format!("dx.types.ResRet.{suffix}")), vec![value, value, value, value, cx.t.i32]))
}

/// Channel `c` of a write view's load as the T#'s DST_SEL (in `word3`) picks it from the view's `channels`: 0, 1 (1.0
/// for a float view), or one of them. A read view's mapping does this for the other loads.
fn select(cx: &mut Ctx<'_, '_>, word3: Value, c: u32, channels: &[Value], float: bool) -> Value {
    let k = cx.i32((3 * c).into());
    let sel = cx.b.bin(BinOp::LShr, word3, k);
    let k = cx.i32(7);
    let sel = cx.b.bin(BinOp::And, sel, k);
    let one = cx.i32(if float { 0x3F80_0000 } else { 1 });
    let zero = cx.i32(0);
    let k = cx.i32(1);
    let is_one = cx.b.cmp(Pred::IEq, sel, k);
    let mut out = cx.b.select(is_one, one, zero);
    for (n, &v) in channels.iter().enumerate() {
        let k = cx.i32(4 + n as i64);
        let is = cx.b.cmp(Pred::IEq, sel, k);
        out = cx.b.select(is, v, out);
    }
    out
}

/// The image-only formats (past the buffer formats) that read as integers: 142, `X24_G8_UINT`, a depth-stencil
/// format's stencil plane, the only one the gpu crate makes views of.
const IMAGE_UINT: [u32; 1] = [142];

/// Each format's number class, two bits a format and 32 formats a word: 0 float, 1 UINT, 2 SINT. The buffer formats
/// (1-77) have theirs; an image-only one is UINT if it's in [`IMAGE_UINT`] and float otherwise.
fn class_words() -> [i64; 16] {
    let mut words = [0u64; 16];
    let formats = (1..=LAST).filter_map(|f| format(f).map(|(_, nf)| (f, nf)));
    for (f, nf) in formats.chain(IMAGE_UINT.map(|f| (f, UINT))) {
        let class = match nf {
            UINT => 1u64,
            SINT => 2,
            _ => 0,
        };
        words[f as usize / 32] |= class << (2 * (f % 32));
    }
    words.map(|w| w as i64)
}

/// The view a T# in SGPRs from `srsrc` is read through, by its format's number class ([`class_words`]): 0 float, 1
/// UINT, 2 SINT.
fn number_class(cx: &mut Ctx<'_, '_>, srsrc: u8) -> Value {
    let word1 = cx.get(Slot::from(srsrc) + 1);
    let k = cx.i32(20);
    let format = cx.b.bin(BinOp::LShr, word1, k);
    let k = cx.i32(0x1FF);
    let format = cx.b.bin(BinOp::And, format, k);
    let k = cx.i32(5);
    let index = cx.b.bin(BinOp::LShr, format, k);
    let mut word = cx.i64(0);
    for (i, w) in class_words().into_iter().enumerate().filter(|&(_, w)| w != 0) {
        let k = cx.i32(i as i64);
        let is = cx.b.cmp(Pred::IEq, index, k);
        let w = cx.i64(w);
        word = cx.b.select(is, w, word);
    }
    let k = cx.i32(31);
    let shift = cx.b.bin(BinOp::And, format, k);
    let k = cx.i32(1);
    let shift = cx.b.bin(BinOp::Shl, shift, k);
    let i64_ty = cx.i64_ty();
    let shift = cx.zext(shift, i64_ty);
    let class = cx.b.bin(BinOp::LShr, word, shift);
    let class = cx.b.cast(CastOp::Trunc, class, cx.t.i32);
    let k = cx.i32(3);
    cx.b.bin(BinOp::And, class, k)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_class_table_holds_each_formats_number_class() {
        let words = class_words();
        let class = |f: u32| words[f as usize / 32] >> (2 * (f % 32)) & 3;
        for f in 0..512 {
            let want = match format(f).map(|(_, nf)| nf) {
                Some(UINT) => 1,
                Some(SINT) => 2,
                _ if IMAGE_UINT.contains(&f) => 1,
                _ => 0,
            };
            assert_eq!(class(f), want, "format {f}");
        }
        assert_eq!([5, 6, 13, 60, 61, 77, 142].map(class), [1, 2, 0, 1, 2, 0, 1]);
    }
}
