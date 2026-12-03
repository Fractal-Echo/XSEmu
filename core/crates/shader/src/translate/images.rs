//! Images (MIMG), heap-indexed (`crate::binding`): an image's T# is traced to the scalar load that read it from a table
//! or heap root parameter, or to the loads that did on different paths, whose place the translation follows as the
//! program runs ([`super::descriptors`], [`Place`]), and the image is reached as `ResourceDescriptorHeap[r]`, `r` read
//! from the resource remap once per wave (`WaveReadLaneFirst`: its index comes from SGPRs, so it is the same in every
//! lane), plus `uav_offset` for the write view. A T# traced anywhere else is refused by name: an image has no
//! memory-addressed form, and one the code builds from constants would need a view the host makes from its words at
//! pipeline creation (a null descriptor, all zeros, one that reads 0 and drops writes).
//!
//! `image_load` and `image_load_mip` read the read view and `image_store` and the 32-bit image atomics write the write
//! view, of 1D, 2D, 3D and 1D and 2D array images; the T#'s DST_SEL is the read view's mapping. A load from an image
//! the program also writes reads the write view instead (a typed UAV load, so the program needs the host's additional
//! typed UAV load formats), its channels picked by DST_SEL in the shader, since a write view has no mapping; where a
//! load's descriptor can't be told apart from a store's as the program is translated, it is as the program runs
//! ([`bind`]). `image_sample_lz` and `image_sample_l` sample the read view with an S# from a table or sampler heap
//! through the sampler remap, or a static sampler: one the code builds from constants, placed by the caller. An
//! integer format has no filtering on the host, so a sample of one reads the texel under its coordinates, clamped
//! (`Translated::samples` counts samples); a write view has no sampling, so a sample through one is filtered in the
//! shader ([`Filter`]); a sample with implicit derivatives through one takes the level they pick from the read view.
//! `image_gather4_lz` and `image_gather4_c_lz` gather one channel of a 2D image's or 2D array's
//! read view (`TextureGather`, `TextureGatherCmp` with the S# itself; a compared gather of an integer format gives 0,
//! as the host compares floats only); one told apart from a store's T# as the program runs gathers, at the store's
//! slot, the write view's four texels in the shader as a bilinear sample's at level 0 would read them, with the S#'s
//! addressing, border colour and comparison. A view's component type has to match its
//! format's, which is only known when the shader runs, so each access branches on the T#'s number format (in the SGPRs
//! the load filled): UINT and SINT formats go through an integer view, every other format through a float one (a
//! float image's atomics as compare-exchanges). A load gives the channels `dmask` picks, in order, to `v[vdata]` on, and a store writes
//! the ones it picks, the rest 0; with D16 16 bits each, two to a VGPR, and with A16 the address likewise. Refused by
//! name: `image_load_mip` from an image the program also stores to or may (a write view is one mip), a sample from an
//! image the program also stores to, a gather from one it also stores to, a gather of other than one channel, a load beside a store through a T# at an SGPR offset, cube and multisampled
//! images, TFE and LWE, 64-bit and D16 atomics, and the atomics DXIL has no operation for (`inc`, `dec` and the float
//! ones).

use std::collections::HashMap;

use super::descriptors::{Bank, Follows, Origin, constant, follow, trace};
use super::formats::{SINT, UINT, element};
use super::{Ctx, NU, PlaceSampler, RN, RO, Refusal, Result, Slot, Type, Value};
use crate::binding::{MAX_TABLES, PLAIN_SAMPLERS, RESOURCE_STRIDE, SAMPLER_STRIDE};
use crate::container::NativeProgram;
use crate::container::native::RootType;
use crate::dxil::entry::shape;
use crate::dxil::{BinOp, CastOp, Const, Pred};
use crate::ir::effects::address_count;
use crate::ir::sources::Sources;
use crate::isa::{Fields, Mimg, Op};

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

/// The operations this module takes.
fn taken(op: Op) -> bool {
    matches!(op.name(), "image_load" | "image_load_mip" | "image_store")
        || sample(op).is_some()
        || gathers(op).is_some()
        || atomic(op).is_some()
}

/// How a sample picks its level.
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

/// How a sample this module takes picks its level. The address holds, in order, the bias, the derivatives (x then y,
/// a value per spatial coordinate), the coordinates and the level.
fn sample(op: Op) -> Option<Lod> {
    Some(match op.name() {
        "image_sample" => Lod::Implicit { bias: false },
        "image_sample_b" => Lod::Implicit { bias: true },
        "image_sample_d" => Lod::Gradients,
        "image_sample_lz" => Lod::Zero,
        "image_sample_l" => Lod::Level,
        _ => return None,
    })
}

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
    op.name().starts_with("image_sample")
}

/// For a gather this module takes (at level 0, of one channel's four texels), whether it compares them.
fn gathers(op: Op) -> Option<bool> {
    match op.name() {
        "image_gather4_lz" => Some(false),
        "image_gather4_c_lz" => Some(true),
        _ => None,
    }
}

/// Whether an image instruction reads an S#: a sample or a gather.
pub(super) fn reads_sampler(op: Op) -> bool {
    is_sample(op) || gathers(op).is_some()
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
/// the one its derivatives pick from the read view); others are refused by name. Its S# is constant (a
/// static sampler, which `statics` places on the host) or read from a table or a sampler heap, by one load or followed.
pub(super) fn bind(sources: &Sources, native: &NativeProgram, statics: &mut PlaceSampler<'_>) -> Result<(Bounds, Follows)> {
    let mut found = Vec::new();
    let mut follows = Follows::default();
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
            let place = place_of(native, origin, m.srsrc, Bank::Resource, &mut follows).map_err(|why| Refusal::Form(inst.op, why))?;
            let view = if writes(inst.op) { View::Write } else { View::Read };
            let sampler = match reads_sampler(inst.op) {
                true => Some(sampler_of(sources, native, (b, i), inst.op, m.ssamp, statics, &mut follows)?),
                false => None,
            };
            found.push(((b, i), inst.op, Bound { place, view, sampler, gather: gathers(inst.op).is_some() }));
        }
    }
    let stores: Vec<Bound> = found.iter().filter(|(_, op, _)| writes(*op)).map(|(_, _, b)| b.clone()).collect();
    for (_, op, at) in &mut found {
        if writes(*op) {
            continue;
        }
        let mine = at.place.candidates();
        let apart = |s: &Bound| match (&mine, s.place.candidates()) {
            (Some(mine), Some(theirs)) => mine.iter().all(|&(k, o)| theirs.iter().all(|&(tk, to)| tk == k && to != o)),
            _ => false,
        };
        let maybe: Vec<&Bound> = stores.iter().filter(|s| !apart(s)).collect();
        let among = |s: &Bound| match (&mine, s.place.candidates()) {
            (Some(mine), Some(theirs)) => mine.iter().all(|m| theirs.contains(m)),
            _ => false,
        };
        at.view = if maybe.iter().any(|s| among(s)) {
            View::Write
        } else if maybe.is_empty() {
            View::Read
        } else if let Some(stores) = maybe.iter().map(|s| s.place.candidates()).collect::<Option<Vec<_>>>() {
            View::WriteIfStoredAt(stores.concat())
        } else if maybe.iter().any(|s| matches!(s.place, Place::Followed { .. })) {
            return Err(Refusal::Form(*op, "a load beside a store through a T# chosen as the program runs at an SGPR offset"));
        } else {
            return Err(Refusal::Form(*op, "a load beside a store through a T# at an SGPR offset"));
        };
        match at.view {
            View::Write if *op == Op::ImageLoadMip => {
                return Err(Refusal::Form(*op, "a mip load from an image the program also stores to"));
            }
            View::WriteIfStoredAt(_) if *op == Op::ImageLoadMip => {
                return Err(Refusal::Form(*op, "a mip load from an image a store may reach through another descriptor"));
            }
            View::Write if gathers(*op).is_some() => {
                return Err(Refusal::Form(*op, "a gather from an image the program also stores to"));
            }
            View::Write if is_sample(*op) => {
                return Err(Refusal::Form(*op, "a sample from an image the program also stores to"));
            }
            View::WriteIfStoredAt(_)
                if !matches!(*op, Op::ImageSampleLz | Op::ImageSampleL | Op::ImageSample | Op::ImageSampleB) && is_sample(*op) =>
            {
                return Err(Refusal::Form(
                    *op,
                    "a sample with explicit derivatives from an image a store may reach through another descriptor",
                ));
            }
            _ => {}
        }
    }
    Ok((found.into_iter().map(|(at, _, b)| (at, b)).collect(), follows))
}

/// Why a T# of constant zeros is refused: a null descriptor, which the hardware reads as 0 and writes nowhere through.
const NULL_T: &str = "a T# of constant zeros (a null descriptor)";
/// Why a T# the code builds from other constants is refused: an image at a fixed address, which would need a view the
/// host makes from the words at pipeline creation, as it does a static sampler.
const CONSTANT_T: &str = "a T# built from constants (an image at a fixed address)";

/// The refusals of a descriptor of each bank that isn't heap-indexed: not from a table or heap, from the other bank's
/// heap, through a root slot past the bindings' tables, and between slots.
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

/// Where a descriptor of `bank` whose first dword is SGPR `first` is, from its origin; what following it takes added to
/// `follows`.
fn place_of(
    native: &NativeProgram,
    origin: Origin,
    first: u8,
    bank: Bank,
    follows: &mut Follows,
) -> std::result::Result<Place, &'static str> {
    let [untraced, other_heap, past, between] = refusals(bank);
    let (heap, stride) = match bank {
        Bank::Resource => (RootType::SamplerHeap, RESOURCE_STRIDE),
        Bank::Sampler => (RootType::ResourceHeap, SAMPLER_STRIDE),
    };
    let slot = |param: usize, root: RootType, offset: i64, at_sgpr: bool| {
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
        Ok(k)
    };
    match origin {
        Origin::Indexed { param, root, load, offset, soffset, .. } => {
            let k = slot(param, root, offset, soffset.is_some())?;
            Ok(Place::At { k, offset, load: soffset.map(|_| (load.0 as usize, load.1)) })
        }
        Origin::Followed { loads, moves } => {
            let ks =
                loads.iter().map(|l| slot(l.param, l.root, l.offset, l.soffset.is_some())).collect::<std::result::Result<Vec<_>, _>>()?;
            let shadow = follow(follows, &loads, &moves, first, bank, |l| u32::from(native.layout[l.param].slot));
            let at = ks.iter().zip(&loads).map(|(&k, l)| l.soffset.is_none().then_some((k, l.offset))).collect();
            let mut ks = ks;
            ks.sort_unstable();
            ks.dedup();
            Ok(Place::Followed { shadow, ks, at })
        }
        Origin::Other(_) => Err(untraced),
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
    follows: &mut Follows,
) -> Result<SamplerAt> {
    if let Some(words) = constant(sources, at.0 as u32, at.1, ssamp, 4) {
        let words: [u32; 4] = std::array::from_fn(|k| words[k]);
        if words[0] >> 15 & 1 != 0 {
            return Err(Refusal::Form(op, "a static sampler with unnormalized coordinates"));
        }
        return statics(&words).map(|i| SamplerAt::Static(i, words)).ok_or(Refusal::Form(op, UNPLACED));
    }
    let origin = trace(sources, native, at.0 as u32, at.1, ssamp, 4);
    place_of(native, origin, ssamp, Bank::Sampler, follows).map(SamplerAt::Heap).map_err(|why| Refusal::Form(op, why))
}

/// An image instruction, for the console lane being written.
pub(super) fn lower(cx: &mut Ctx<'_, '_>, op: Op, m: &Mimg) -> Result<()> {
    if !taken(op) {
        return Err(Refusal::Op(op));
    }
    if m.tfe || m.lwe {
        return Err(Refusal::Form(op, "TFE or LWE"));
    }
    let (kind, coords) = match m.dim {
        0 => (shape::TEXTURE_1D, 1),
        1 => (shape::TEXTURE_2D, 2),
        2 => (shape::TEXTURE_3D, 3),
        4 => (shape::TEXTURE_1D_ARRAY, 2),
        5 => (shape::TEXTURE_2D_ARRAY, 3),
        _ => return Err(Refusal::Form(op, "a cube or multisampled image")),
    };
    let gather = gathers(op);
    let sampling = is_sample(op) || gather.is_some();
    if gather.is_some() && !matches!(m.dim, 1 | 5) {
        return Err(Refusal::Form(op, "a gather of other than a 2D image or 2D array"));
    }
    if gather.is_some() && m.dmask.count_ones() != 1 {
        return Err(Refusal::Form(op, "a gather of other than one channel"));
    }
    if gather == Some(true) && m.a16 {
        return Err(Refusal::Form(op, "a compared gather with A16 addresses"));
    }
    let sampled = sample(op);
    let derived = matches!(sampled, Some(Lod::Implicit { .. } | Lod::Gradients));
    if derived && m.a16 {
        return Err(Refusal::Form(op, "a sample with a bias or derivatives in A16 addresses"));
    }
    if matches!(sampled, Some(Lod::Implicit { .. })) && cx.program.stage != crate::container::HwStage::Ps {
        return Err(Refusal::Form(op, "a sample with implicit derivatives outside a pixel program"));
    }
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
    let bound = cx.images.get(&(cx.cur, cx.index)).cloned().ok_or(Refusal::Form(op, "a T# not read from a table or a resource heap"))?;
    let position = position(cx, &bound.place, RESOURCE_STRIDE);
    let read = cx.resource_index(position);
    let comps = coords + usize::from(matches!(op.name(), "image_load_mip" | "image_sample_l"));
    let compared = gather == Some(true);
    let bias = sampled == Some(Lod::Implicit { bias: true });
    let spatial = coords - usize::from(matches!(m.dim, 4 | 5));
    let gradients = if sampled == Some(Lod::Gradients) { 2 * spatial } else { 0 };
    let lead = usize::from(bias) + usize::from(compared);
    let float_at = |cx: &mut Ctx<'_, '_>, r: u32| {
        let v = cx.get(cx.vgpr(r as u8));
        cx.bitcast(v, cx.t.f32)
    };
    let bias = bias.then(|| float_at(cx, regs[0]));
    let reference = compared.then(|| float_at(cx, regs[lead - 1]));
    let gradients: Vec<Value> = regs[lead..lead + gradients].iter().map(|&r| float_at(cx, r)).collect();
    let address = components(cx, &regs[lead + gradients.len()..], comps, m.a16, sampling);
    let undef = cx.b.module.undef(cx.t.i32);
    let class = number_class(cx, m.srsrc);
    if let Some(a) = atomic(op) {
        let write = cx.write_view(read);
        let at: Vec<Value> = (0..3).map(|c| if c < coords { address[c] } else { undef }).collect();
        return image_atomic(cx, m, a, kind, write, class, &at);
    }
    let level = match sampled {
        Some(Lod::Level) => Some(address[coords]),
        Some(Lod::Implicit { .. }) if matches!(bound.view, View::WriteIfStoredAt(_)) => {
            let view = cx.heap_view(read, kind, false, F32 | 4 << 8, false);
            let sampler = bound.sampler.as_ref().map(|at| sampler_of_bound(cx, at, false)).expect("a sample's sampler");
            let mut lod = implicit_lod(cx, view, sampler, &address[..spatial]);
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
    let quad = matches!(sampled, Some(Lod::Implicit { .. }));
    let (class, views, write) = views(cx, &bound, position, read, class, m, level, quad);
    let word3 = (!store && views.contains(&true)).then(|| cx.get(Slot::from(m.srsrc) + 3));
    let sampler = bound.sampler.as_ref().map(|at| sampler_of_bound(cx, at, compared));
    let lod = match op.name() {
        "image_sample_l" => address[coords],
        _ if sampling => cx.f32(0.0),
        "image_load_mip" => address[coords],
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
    let kinds: Vec<(bool, u32)> = views.iter().flat_map(|&w| [F32, U32, I32].map(|ty| (w, ty))).collect();
    let blocks: Vec<_> = kinds.iter().map(|_| cx.b.new_block()).collect();
    let cases = (1..blocks.len()).map(|c| (cx.b.module.constant(Const::Int(cx.t.i32, c as i64)), blocks[c])).collect();
    cx.b.switch(class, blocks[0], cases);
    let mut results = Vec::new();
    for (&block, &(written, ty)) in blocks.iter().zip(&kinds) {
        cx.b.at(block);
        let float = ty == F32;
        let index = if written { write.expect("a write view's index") } else { read };
        let view = cx.heap_view(index, kind, written, ty | 4 << 8, false);
        if store {
            let (value_ty, suffix) = if float { (cx.t.f32, "f32") } else { (cx.t.i32, "i32") };
            let values: Vec<Value> = data.iter().map(|&d| store_value(cx, d, ty, m.d16)).collect();
            let mask = cx.b.module.i8(0xF);
            let params = [&[cx.t.handle][..], &[cx.t.i32; 3], &[value_ty; 4], &[cx.t.i8]].concat();
            let at: Vec<Value> = (0..3).map(|c| if c < coords { address[c] } else { undef }).collect();
            let args = [&[view][..], &at, &values, &[mask]].concat();
            cx.op_call(&format!("dx.op.textureStore.{suffix}"), 67, cx.t.void, &params, NU, &args);
        } else {
            let channels = if let Some(compare) = gather {
                let sampler = sampler.expect("a gather's sampler");
                let channel = m.dmask.trailing_zeros();
                match (compare, float) {
                    (true, false) => vec![cx.i32(0); 4],
                    _ if written => {
                        let word3 = word3.expect("a write view's T# word 3");
                        let filter = Filter::read(cx, m.ssamp);
                        let compared = reference.filter(|_| compare).map(|r| (r, compare_func(cx, m.ssamp)));
                        gathered_written(cx, view, &filter, &address[..coords], m.dim, channel, word3, compared, float)
                    }
                    (true, true) => {
                        never_or_compared(cx, m.ssamp, |cx| gathered(cx, view, sampler, &address[..coords], channel, reference, true))
                    }
                    (false, _) => gathered(cx, view, sampler, &address[..coords], channel, None, float),
                }
            } else if let Some(s) = sampled.filter(|_| float && !written) {
                let level = match s {
                    Lod::Implicit { .. } => Level::Implicit(bias),
                    Lod::Gradients => Level::Gradients(&gradients),
                    Lod::Zero | Lod::Level => Level::At(lod),
                };
                sampled_at(cx, view, sampler.expect("a sample's sampler"), &address[..coords], m.dim, level)
            } else if sampling && float {
                let filter = Filter::read(cx, m.ssamp);
                let mut minified = t_min_lod(cx, m.srsrc);
                if let Some(level) = level {
                    let above = level_above_0(cx, m.ssamp, level);
                    minified = cx.b.bin(BinOp::Or, minified, above);
                }
                filtered(cx, view, &filter, &address[..coords], m.dim, minified)
            } else if sampling {
                nearest(cx, view, written, &address[..coords], m.dim, float)
            } else {
                let mip = if written { undef } else { lod };
                let at: Vec<Value> = (0..3).map(|c| if c < coords { address[c] } else { undef }).collect();
                texture_load(cx, view, mip, &at, float)
            };
            let channels = match word3.filter(|_| written && gather.is_none()) {
                Some(word3) => (0..4).map(|c| select(cx, word3, c, &channels, float)).collect(),
                None => channels,
            };
            let channels = if m.d16 { channels.into_iter().map(|c| to16(cx, c, float)).collect() } else { channels };
            results.push((channels, cx.b.current()));
        }
        cx.b.br(join);
    }
    cx.b.at(join);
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
/// ([`Filter::unfiltered`]), takes the read view, as the write view holds the first level only. With `quad` (a sample
/// with implicit derivatives) every lane of a quad takes the read view where one does, so the read view's sample has
/// the whole quad for its derivatives.
#[allow(clippy::too_many_arguments)]
fn views(
    cx: &mut Ctx<'_, '_>,
    bound: &Bound,
    position: Value,
    read: Value,
    class: Value,
    m: &Mimg,
    level: Option<Value>,
    quad: bool,
) -> (Value, &'static [bool], Option<Value>) {
    let (srsrc, ssamp) = (m.srsrc, m.ssamp);
    let write = (bound.view != View::Read).then(|| cx.write_view(read));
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
        return super::f16::narrow(cx, f);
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
/// D3D's order (the console's), as four i32 values. Compared (`compared`: the reference and the S#'s comparison), each
/// is 1.0 where the comparison of the reference with the texel passes, else 0.
#[allow(clippy::too_many_arguments)]
fn gathered_written(
    cx: &mut Ctx<'_, '_>,
    view: Value,
    f: &Filter,
    c: &[Value],
    dim: u8,
    channel: u32,
    word3: Value,
    compared: Option<(Value, Value)>,
    float: bool,
) -> Vec<Value> {
    let undef = cx.b.module.undef(cx.t.i32);
    let taps = taps(cx, view, f, true, c, dim);
    let border: Vec<Value> = border_colour(cx, f)
        .into_iter()
        .map(|b| if float { cx.bitcast(b, cx.t.i32) } else { cx.b.cast(CastOp::FPToSI, b, cx.t.i32) })
        .collect();
    let texels: Vec<Value> = taps
        .iter()
        .map(|(at, inside, _)| {
            let at: Vec<Value> = (0..3).map(|i| at.get(i).copied().unwrap_or(undef)).collect();
            let texel = texture_load(cx, view, undef, &at, float);
            let texel: Vec<Value> = match inside {
                Some(inside) => texel.iter().zip(&border).map(|(&t, &b)| cx.b.select(*inside, t, b)).collect(),
                None => texel,
            };
            select(cx, word3, channel, &texel, float)
        })
        .collect();
    [1, 3, 2, 0]
        .into_iter()
        .map(|k| {
            let Some((reference, func)) = compared else { return texels[k] };
            let t = cx.bitcast(texels[k], cx.t.f32);
            let pass = compares(cx, func, reference, t);
            let (one, zero) = (cx.i32(0x3F80_0000), cx.i32(0));
            cx.b.select(pass, one, zero)
        })
        .collect()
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
/// 2D array: one channel of the four texels a bilinear sample at level 0 would read, in D3D's order (the console's), as
/// four i32 values. A compared gather gives 1.0 where the S#'s comparison of `reference` with the texel passes.
fn gathered(
    cx: &mut Ctx<'_, '_>,
    view: Value,
    sampler: Value,
    c: &[Value],
    channel: u32,
    reference: Option<Value>,
    float: bool,
) -> Vec<Value> {
    let undef_f = cx.b.module.undef(cx.t.f32);
    let (value_ty, suffix) = if float { (cx.t.f32, "f32") } else { (cx.t.i32, "i32") };
    let ret = res_ret(cx, value_ty, suffix);
    let coords: Vec<Value> = (0..4).map(|i| c.get(i).copied().unwrap_or(undef_f)).collect();
    let zero = cx.i32(0);
    let channel = cx.i32(channel.into());
    let base = [&[cx.t.handle, cx.t.handle][..], &[cx.t.f32; 4], &[cx.t.i32; 3]].concat();
    let args = [&[view, sampler][..], &coords, &[zero, zero, channel]].concat();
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
/// then y, one per spatial coordinate), or at a level.
#[derive(Clone, Copy)]
enum Level<'a> {
    Implicit(Option<Value>),
    Gradients(&'a [Value]),
    At(Value),
}

/// A sample of a float read view at the float coordinates `c` as four i32 channels: `Sample`, `SampleBias`,
/// `SampleGrad` or `SampleLevel` by `level`.
fn sampled_at(cx: &mut Ctx<'_, '_>, view: Value, sampler: Value, c: &[Value], dim: u8, level: Level<'_>) -> Vec<Value> {
    let undef_f = cx.b.module.undef(cx.t.f32);
    let undef = cx.b.module.undef(cx.t.i32);
    let spatial = c.len() - usize::from(matches!(dim, 4 | 5));
    let ret = res_ret(cx, cx.t.f32, "f32");
    let coords: Vec<Value> = (0..4).map(|i| c.get(i).copied().unwrap_or(undef_f)).collect();
    let offsets: Vec<Value> = (0..3).map(|i| if i < spatial { cx.i32(0) } else { undef }).collect();
    let base = [&[cx.t.handle, cx.t.handle][..], &[cx.t.f32; 4], &[cx.t.i32; 3]].concat();
    let args = [&[view, sampler][..], &coords, &offsets].concat();
    let f = |n: usize| vec![cx.t.f32; n];
    let (name, opcode, extra_ty, extra): (&str, i64, Vec<_>, Vec<Value>) = match level {
        Level::Implicit(None) => ("dx.op.sample.f32", 60, f(1), vec![undef_f]),
        Level::Implicit(Some(bias)) => ("dx.op.sampleBias.f32", 61, f(2), vec![bias, undef_f]),
        Level::Gradients(g) => {
            let axis = |d: usize| (0..3).map(|i| if i < spatial { g[d * spatial + i] } else { undef_f }).collect::<Vec<_>>();
            ("dx.op.sampleGrad.f32", 63, f(7), [axis(0), axis(1), vec![undef_f]].concat())
        }
        Level::At(lod) => ("dx.op.sampleLevel.f32", 62, f(1), vec![lod]),
    };
    let params = [&base[..], &extra_ty].concat();
    let args = [&args[..], &extra].concat();
    let r = cx.op_call(name, opcode, ret, &params, RO, &args);
    (0..4)
        .map(|i| {
            let v = cx.b.extract_value(r, i);
            cx.bitcast(v, cx.t.i32)
        })
        .collect()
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
        Filter { linear, clamp, border }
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
/// nearest one. Its four channels as raw bits.
fn filtered(cx: &mut Ctx<'_, '_>, view: Value, f: &Filter, c: &[Value], dim: u8, minified: Value) -> Vec<Value> {
    let [mag, min] = f.linear;
    let linear = cx.b.select(minified, min, mag);
    let (bilinear, point) = (filtered_as(cx, view, f, true, c, dim), filtered_as(cx, view, f, false, c, dim));
    bilinear.into_iter().zip(point).map(|(a, b)| cx.b.select(linear, a, b)).collect()
}

/// The texels a sample at level 0 through `view` reads at the float coordinates `c` as `f` addresses them, point or
/// bilinear: each one's coordinates (the layer last), whether it is inside the image where its mode has a border,
/// and its weight where bilinear. In the order the reference interpreter sums them: the first axis outermost.
#[allow(clippy::type_complexity)]
fn taps(
    cx: &mut Ctx<'_, '_>,
    view: Value,
    f: &Filter,
    linear: bool,
    c: &[Value],
    dim: u8,
) -> Vec<(Vec<Value>, Option<Value>, Option<Value>)> {
    let undef = cx.b.module.undef(cx.t.i32);
    let (spatial, layer) = match dim {
        0 => (1, None),
        1 => (2, None),
        2 => (3, None),
        4 => (1, Some(1)),
        _ => (2, Some(2)),
    };
    let dims_ty = cx.b.module.ty(Type::Struct(Some("dx.types.Dimensions".into()), vec![cx.t.i32; 4]));
    let dims = cx.op_call("dx.op.getDimensions", 72, dims_ty, &[cx.t.handle, cx.t.i32], RO, &[view, undef]);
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
fn filtered_as(cx: &mut Ctx<'_, '_>, view: Value, f: &Filter, linear: bool, c: &[Value], dim: u8) -> Vec<Value> {
    let undef = cx.b.module.undef(cx.t.i32);
    let taps = taps(cx, view, f, linear, c, dim);
    let border = border_colour(cx, f);
    let mut sum: Vec<Value> = Vec::new();
    for (at, inside, w) in taps {
        let at: Vec<Value> = (0..3).map(|i| at.get(i).copied().unwrap_or(undef)).collect();
        let texel = texture_load(cx, view, undef, &at, true);
        let values: Vec<Value> = (0..4)
            .map(|ch| {
                let v = cx.bitcast(texel[ch], cx.t.f32);
                let v = match inside {
                    Some(inside) => cx.b.select(inside, v, border[ch]),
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
    sum.into_iter().map(|v| cx.bitcast(v, cx.t.i32)).collect()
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

/// The view a T# in SGPRs from `srsrc` is read through, by its format's number format: 0 float, 1 UINT, 2 SINT. The
/// buffer formats (1-77) have theirs; an image-only one is UINT if it's in [`IMAGE_UINT`] and float otherwise.
fn number_class(cx: &mut Ctx<'_, '_>, srsrc: u8) -> Value {
    let word1 = cx.get(Slot::from(srsrc) + 1);
    let k = cx.i32(20);
    let format = cx.b.bin(BinOp::LShr, word1, k);
    let k = cx.i32(0x1FF);
    let format = cx.b.bin(BinOp::And, format, k);
    let nf = element(cx, format).nf;
    let (u, s) = (cx.i32(UINT.into()), cx.i32(SINT.into()));
    let (is_u, is_s) = (cx.b.cmp(Pred::IEq, nf, u), cx.b.cmp(Pred::IEq, nf, s));
    let is_u = IMAGE_UINT.iter().fold(is_u, |acc, &f| {
        let f = cx.i32(f.into());
        let is = cx.b.cmp(Pred::IEq, format, f);
        cx.b.bin(BinOp::Or, acc, is)
    });
    let (one, two, zero) = (cx.i32(1), cx.i32(2), cx.i32(0));
    let class = cx.b.select(is_s, two, zero);
    cx.b.select(is_u, one, class)
}
