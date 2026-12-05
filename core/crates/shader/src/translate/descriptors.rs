//! Where a descriptor in SGPRs came from, traced back through the program to the scalar loads that read it: through
//! SGPR copies and the lanes of a VGPR the program spilled it to (`v_writelane_b32`, back with `v_readlane_b32`), over
//! every path that reaches the instruction, a dword at a time. One load, or the same place on every path, is a table
//! root parameter (or a table address in root constants, [`Address`]) and a byte offset in its table (the heap-indexed
//! form, `crate::binding`); loads that differ by path
//! are followed as the program runs, in a shadow register beside each SGPR and spill lane they pass through
//! ([`Origin::Followed`], [`shadow`], `Ctx::follow`); anything else is named for the refusal and the census.
//!
//! Every other dword comes from the first dword's own loads, each the next dword of what it read, or, where the first
//! dword is read from one place on every path with no SGPR offset, from loads of that place's next dwords (a descriptor
//! split across loads); a descriptor split across loads is never followed.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use super::{Ctx, SHADOWS, Slot};
use crate::binding::{RESOURCE_STRIDE, SAMPLER_STRIDE};
use crate::container::native::{NativeProgram, RootType};
use crate::dxil::BinOp;
use crate::ir::BlockId;
use crate::ir::effects::Reg;
use crate::ir::sources::{Source, Sources};
use crate::isa::{Fields, Inst, Operand};

/// A descriptor's origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Read by the scalar load `load` (block and index) from the table or heap that root parameter `param` (an index
    /// into the program's layout) points at, `offset` bytes in plus the load's SGPR offset if it has one; `high` says
    /// where the load's high address half came from, and `address` where in a root constants parameter its table's
    /// address is. The load reaches the instruction on every path, or every path's
    /// load reads the same place.
    Indexed {
        param: usize,
        root: RootType,
        load: (BlockId, usize),
        offset: i64,
        soffset: Option<Operand>,
        high: String,
        address: Option<Address>,
    },
    /// Read from tables or heaps by `loads`, a different one on different paths: which one put it there is known only
    /// as the program runs, so its place goes along in shadow registers from each load, through each of `moves`.
    Followed { loads: Vec<Load>, moves: Vec<Move> },
    /// Anything else, by shape: what the census counts and a refusal names.
    Other(String),
}

/// Where a descriptor dword is on its way from its load: an SGPR, or lane `.1` of VGPR `.0`, which the program spilled
/// it to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Holder {
    Sgpr(u8),
    Lane(u8, u8),
}

/// A scalar load of a descriptor from a table or heap: instruction `at` (block and index) reads it to `sdata + dword`
/// on from the table or heap root parameter `param` points at, `offset` bytes in (the immediate and the dword's place)
/// plus the load's SGPR offset if it has one. From a root constants parameter, `address` says which of its constants
/// hold the table's address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Load {
    pub param: usize,
    pub root: RootType,
    pub at: (BlockId, usize),
    pub dword: u8,
    pub offset: i64,
    pub soffset: Option<Operand>,
    pub address: Option<Address>,
}

/// Where a load's table address is in a root constants parameter: constant `dword` is its low half, and its high half
/// is the constant `high` the program puts beside it or, with `None`, the next constant
/// ([`crate::binding::ConstantTable`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Address {
    pub dword: u8,
    pub high: Option<u32>,
}

/// A move of a descriptor's first dword on its way from a load: instruction `at` copies it from one holder to another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Move {
    pub at: (BlockId, usize),
    pub from: Holder,
    pub to: Holder,
}

/// The origin of the `dwords` SGPRs from `first` as instruction `index` of block `block` reads them.
pub fn trace(sources: &Sources, native: &NativeProgram, block: BlockId, index: usize, first: u8, dwords: u8) -> Origin {
    let lead = match walk(sources, block, index, first) {
        Ok(w) => w,
        Err(s) => return Origin::Other(s),
    };
    if lead.made.is_empty() {
        return Origin::Other("no definition".into());
    }
    let several = lead.made.len() > 1;
    let mut loads = Vec::new();
    for &m in &lead.made {
        match load_of(sources, native, m) {
            Ok(l) => loads.push(l),
            Err(s) if several => return Origin::Other(format!("several definitions, one of them {s}")),
            Err(s) => return Origin::Other(s),
        }
    }
    let own: Vec<(BlockId, usize, u8)> = loads.iter().map(|(l, _)| (l.at.0, l.at.1, l.dword)).collect();
    let place = |l: &Load, dword: u8| l.soffset.is_none().then_some((l.param, l.address, l.offset - 4 * i64::from(dword)));
    let lead_place = loads.first().and_then(|(l, _)| place(l, 0));
    let one_place = lead_place.is_some() && loads.iter().all(|(l, _)| place(l, 0) == lead_place);
    for k in 1..dwords {
        let reg = first.wrapping_add(k);
        let same_loads = |d: &[Source]| {
            d.iter().all(|s| matches!(*s, Source::At(b, i) if own.iter().any(|&(ob, oi, _)| (ob, oi) == (b, i))))
                && own.iter().all(|&(b, i, _)| d.contains(&Source::At(b, i)))
        };
        if lead.moves.is_empty() && sources.definitions(block, index, Reg::S(reg)).is_some_and(|d| same_loads(&d)) {
            continue;
        }
        let theirs: Option<Vec<Load>> = walk(sources, block, index, reg)
            .ok()
            .and_then(|w| w.made.iter().map(|&m| load_of(sources, native, m).ok().map(|(l, _)| l)).collect());
        let theirs = theirs.unwrap_or_default();
        let from_own = !theirs.is_empty()
            && theirs.iter().all(|l| own.contains(&(l.at.0, l.at.1, l.dword.wrapping_sub(k))))
            && own.iter().all(|&(b, i, d)| theirs.iter().any(|l| l.at == (b, i) && l.dword == d + k));
        let from_the_place = one_place && !theirs.is_empty() && theirs.iter().all(|l| place(l, k) == lead_place);
        if !from_own && !from_the_place {
            let covered = own.iter().all(|&(b, i, d)| d + k < loaded(&sources.program.blocks[b as usize].insts[i]).unwrap_or(0));
            return Origin::Other(if covered { "its dwords from different definitions" } else { "split across loads" }.into());
        }
    }
    if loads.len() == 1 || one_place {
        let (l, high) = loads.swap_remove(0);
        return Origin::Indexed {
            param: l.param,
            root: l.root,
            load: l.at,
            offset: l.offset,
            soffset: l.soffset,
            high,
            address: l.address,
        };
    }
    if lead.exchanged {
        return Origin::Other("several definitions, through an exchange of registers by s_xor".into());
    }
    Origin::Followed { loads: loads.into_iter().map(|(l, _)| l).collect(), moves: lead.moves }
}

/// Where a register's value was made: an instruction (block, index and the register it wrote), or the program's start
/// (a user SGPR).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Made {
    At(BlockId, usize, u8),
    Entry(u8),
}

/// Every place the value of an SGPR comes from, over every path, seen through moves, and the moves on the way; whether
/// it went through an exchange of registers by `s_xor`s, which the moves don't describe.
struct Walk {
    made: Vec<Made>,
    moves: Vec<Move>,
    exchanged: bool,
}

/// How many holders a walk looks at before it gives up: untrusted code can give a register as many definitions as it
/// has instructions.
const MAX_WALK: usize = 64;

/// Where SGPR `reg`'s value, as instruction `index` of block `block` reads it, was made on every path, seen through
/// [`moved_from`]'s moves.
fn walk(sources: &Sources, block: BlockId, index: usize, reg: u8) -> Result<Walk, String> {
    let mut out = Walk { made: Vec::new(), moves: Vec::new(), exchanged: false };
    let mut seen = Vec::new();
    let mut work = vec![(block, index, Holder::Sgpr(reg))];
    let define = |out: &mut Walk, work: &mut Vec<(BlockId, usize, Holder)>, (b, i): (BlockId, usize), holder: Holder| {
        let mut at = (b, i, holder);
        for _ in 0..MAX_WALK {
            let (b, i, holder) = at;
            match moved_from(sources, (b, i), holder)? {
                Step::Moved(from) => {
                    push_new(&mut out.moves, Move { at: (b, i), from, to: holder });
                    work.push((b, i, from));
                }
                Step::Past => work.push((b, i, holder)),
                Step::Made(r) => push_new(&mut out.made, Made::At(b, i, r)),
                Step::Exchanged(Term::Entry(r)) => {
                    out.exchanged = true;
                    push_new(&mut out.made, Made::Entry(r));
                }
                Step::Exchanged(Term::Def(db, di, r)) => {
                    out.exchanged = true;
                    at = (db, di, Holder::Sgpr(r));
                    continue;
                }
            }
            return Ok(());
        }
        Err("definitions past the walk's limit".to_string())
    };
    while let Some(at) = work.pop() {
        if seen.contains(&at) {
            continue;
        }
        if seen.len() == MAX_WALK {
            return Err("definitions past the walk's limit".into());
        }
        seen.push(at);
        let (block, index, holder) = at;
        let definitions = match holder {
            Holder::Sgpr(r) => sources.definitions(block, index, Reg::S(r)),
            Holder::Lane(v, l) => {
                sources.part_definitions(block, index, Reg::V(v), l, |b, i| !matches!(moved_from(sources, (b, i), holder), Ok(Step::Past)))
            }
        };
        let Some(definitions) = definitions else {
            return Err("definitions past the walk's limit".into());
        };
        for s in definitions {
            let (b, i) = match (s, holder) {
                (Source::At(b, i), _) => (b, i),
                (_, Holder::Sgpr(r)) => {
                    push_new(&mut out.made, Made::Entry(r));
                    continue;
                }
                (_, Holder::Lane(..)) => return Err("a spill lane the program didn't write".into()),
            };
            define(&mut out, &mut work, (b, i), holder)?;
        }
    }
    Ok(out)
}

fn push_new<T: PartialEq>(v: &mut Vec<T>, x: T) {
    if !v.contains(&x) {
        v.push(x);
    }
}

/// What instruction `at`, which writes `holder`'s register, did to `holder`.
enum Step {
    /// Copied it from another holder.
    Moved(Holder),
    /// Wrote another lane of the VGPR, leaving it as it was.
    Past,
    /// Made the value of the SGPR.
    Made(u8),
    /// Wrote, by `s_xor`s that cancel out (an exchange of two registers), the value another definition made.
    Exchanged(Term),
}

/// A value an `s_xor` reads, by where it was made: a definition (block, index and the SGPR it wrote) or a user SGPR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Term {
    Def(BlockId, usize, u8),
    Entry(u8),
}

/// The values `s_xor_b32` or `s_xor_b64` at `at` combines into `reg`, through the `s_xor`s that made its sources,
/// each that appears twice cancelled; `None` past [`MAX_WALK`] `s_xor`s, for a constant or for a source with several
/// definitions.
fn xor_terms(sources: &Sources, (b, i): (BlockId, usize), reg: u8, terms: &mut Vec<Term>, steps: &mut usize) -> Option<()> {
    *steps = steps.checked_sub(1)?;
    let inst = &sources.program.blocks[b as usize].insts[i];
    let Fields::Sop2 { sdst, src0, src1 } = &inst.fields else { return None };
    let half = reg.wrapping_sub(sgpr(sdst)?);
    let wide = match inst.op.name() {
        "s_xor_b32" if half == 0 => false,
        "s_xor_b64" if half < 2 => true,
        _ => return None,
    };
    for src in [src0, src1] {
        let r = sgpr(src)?.wrapping_add(if wide { half } else { 0 });
        let term = match sources.source(b, i, Reg::S(r)) {
            Source::At(db, di) if xors(sources, (db, di)) => {
                xor_terms(sources, (db, di), r, terms, steps)?;
                continue;
            }
            Source::At(db, di) => Term::Def(db, di, r),
            Source::Entry => Term::Entry(r),
            Source::Many => return None,
        };
        match terms.iter().position(|t| *t == term) {
            Some(k) => {
                terms.swap_remove(k);
            }
            None => terms.push(term),
        }
    }
    Some(())
}

fn xors(sources: &Sources, (b, i): (BlockId, usize)) -> bool {
    matches!(sources.program.blocks[b as usize].insts[i].op.name(), "s_xor_b32" | "s_xor_b64")
}

/// What instruction `at` did to `holder`, which it writes: `s_mov_b32` and `s_mov_b64` of SGPRs and `v_readlane_b32`
/// at a constant lane move a value to an SGPR; `v_writelane_b32` at a constant lane moves an SGPR to that lane and
/// leaves the others; anything else makes an SGPR's value, and a lane's is refused by name.
fn moved_from(sources: &Sources, at: (BlockId, usize), holder: Holder) -> Result<Step, String> {
    let inst = &sources.program.blocks[at.0 as usize].insts[at.1];
    let mask = (sources.program.wave.lanes() - 1) as u8;
    let lane = |o: Option<Operand>| match o? {
        Operand::Int(n) => Some(n as u8 & mask),
        Operand::Literal(n) => Some(n as u8 & mask),
        o => folded(sources, at.0, at.1, sgpr(&o)?, &Fold::default()).map(|n| n as u8 & mask),
    };
    if let Holder::Sgpr(r) = holder
        && let Some(from) = copied(inst, r)
    {
        return Ok(Step::Moved(Holder::Sgpr(from)));
    }
    if let Holder::Sgpr(r) = holder
        && xors(sources, at)
    {
        let mut terms = Vec::new();
        if xor_terms(sources, at, r, &mut terms, &mut { MAX_WALK }).is_some()
            && let [term] = terms[..]
        {
            return Ok(Step::Exchanged(term));
        }
    }
    Ok(match (holder, inst.op.name(), &inst.fields) {
        (Holder::Sgpr(r), "v_readlane_b32", Fields::Valu(v)) => match (v.src[0], lane(v.src[1])) {
            (Some(Operand::Vgpr(x)), Some(l)) => Step::Moved(Holder::Lane(x, l)),
            _ => Step::Made(r),
        },
        (Holder::Sgpr(r), ..) => Step::Made(r),
        (Holder::Lane(_, l), "v_writelane_b32", Fields::Valu(v)) => match (v.src[0], lane(v.src[1])) {
            (_, Some(k)) if k != l => Step::Past,
            (Some(o), Some(_)) if sgpr(&o).is_some() => Step::Moved(Holder::Sgpr(o.code() as u8)),
            (_, Some(_)) => return Err("a spill lane written with other than an SGPR".into()),
            (_, None) => return Err("a spill lane written at a lane the program computes".into()),
        },
        (Holder::Lane(..), name, _) => return Err(format!("a spill lane written by {name}")),
    })
}

/// How many dwords a scalar load of title memory (`s_load_dword*`) reads.
fn loaded(inst: &Inst) -> Option<u8> {
    let w = inst.op.name().strip_prefix("s_load_dword")?;
    if w.is_empty() { Some(1) } else { w.strip_prefix('x')?.parse::<u8>().ok() }
}

/// The load that made a value, with where its high address half came from, or the shape of whatever else made it.
fn load_of(sources: &Sources, native: &NativeProgram, made: Made) -> Result<(Load, String), String> {
    let (b, i, at) = match made {
        Made::Entry(r) => return Err(format!("user SGPRs ({})", param_kind(native, r))),
        Made::At(b, i, r) => (b, i, r),
    };
    let inst: &Inst = &sources.program.blocks[b as usize].insts[i];
    let name = inst.op.name();
    let (Fields::Smem(s), Some(n)) = (&inst.fields, loaded(inst)) else {
        return Err(match (name, &inst.fields) {
            ("v_readfirstlane_b32" | "v_readlane_b32", Fields::Valu(v)) => match v.src[0] {
                Some(Operand::Vgpr(x)) => match sources.source(b, i, Reg::V(x)) {
                    Source::At(vb, vi) => {
                        format!("written by {name} of a VGPR by {}", sources.program.blocks[vb as usize].insts[vi].op.name())
                    }
                    Source::Entry => format!("written by {name} of a VGPR the program started with"),
                    Source::Many => format!("written by {name} of a VGPR with several definitions"),
                },
                _ => format!("written by {name}"),
            },
            _ => format!("written by {name}"),
        });
    };
    let dword = at.wrapping_sub(s.sdata);
    if dword >= n {
        return Err(format!("written by {name}"));
    }
    let offset = i64::from(s.offset) + 4 * i64::from(dword);
    let high = match def(sources, b, i, s.sbase.wrapping_add(1)) {
        (Source::Entry, r) => format!("high half from user SGPRs ({})", param_kind(native, r)),
        (Source::Many, _) => "high half from several definitions".into(),
        (Source::At(hb, hi), _) => {
            let h = &sources.program.blocks[hb as usize].insts[hi];
            match (h.op.name(), &h.fields) {
                ("s_mov_b32", Fields::Sop1 { src0: Operand::Literal(_) | Operand::Int(_), .. }) | ("s_movk_i32", _) => {
                    "high half a constant".into()
                }
                (name, _) => format!("high half by {name}"),
            }
        }
    };
    let by = if s.soffset.is_some() { " with an SGPR offset" } else { "" };
    match def(sources, b, i, s.sbase) {
        (Source::Entry, r) => match param_of(native, r) {
            Some(param) if matches!(native.layout[param].root, RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap) => {
                let root = native.layout[param].root;
                Ok((Load { param, root, at: (b, i), dword, offset, soffset: s.soffset, address: None }, high))
            }
            Some(param) if native.layout[param].root == RootType::Constants => {
                let first = native.stage.user_sgpr(native.layout[param].user_data);
                let low = r.wrapping_sub(first);
                let high = match def(sources, b, i, s.sbase.wrapping_add(1)) {
                    (Source::Entry, h) if h == r.wrapping_add(1) && param_of(native, h) == Some(param) => None,
                    (Source::At(..), _) => match folded(sources, b, i, s.sbase.wrapping_add(1), &Fold::default()) {
                        Some(h) => Some(h),
                        None => return Err(format!("s_load{by} from a constants root parameter, {high}")),
                    },
                    _ => return Err(format!("s_load{by} from a constants root parameter, {high}")),
                };
                let address = Some(Address { dword: low, high });
                Ok((Load { param, root: RootType::Constants, at: (b, i), dword, offset, soffset: s.soffset, address }, high_label(high)))
            }
            Some(param) => Err(format!("s_load{by} from a {} root parameter, {high}", root_label(native.layout[param].root))),
            None => Err(format!("s_load{by} from user SGPRs of no parameter, {high}")),
        },
        (Source::At(lb, li), _) => {
            Err(format!("s_load{by} from an address by {}, {high}", sources.program.blocks[lb as usize].insts[li].op.name()))
        }
        (Source::Many, _) => Err(format!("s_load{by} from an address with several definitions, {high}")),
    }
}

/// The definition of `reg` reaching instruction `index` of block `block`, seen through SGPR copies and spill lanes
/// ([`walk`]): where the value was made, and the register it was made in. Where several definitions reach it, the one
/// they all come down to, a loop that copies the value round aside; [`Source::Many`] where they come down to more than
/// one. Where [`walk`] gives up, the definition that reaches it directly.
fn def(sources: &Sources, block: BlockId, index: usize, reg: u8) -> (Source, u8) {
    match walk(sources, block, index, reg).map(|w| w.made) {
        Ok(made) if made.len() == 1 => match made[0] {
            Made::At(b, i, r) => (Source::At(b, i), r),
            Made::Entry(r) => (Source::Entry, r),
        },
        Ok(_) => (Source::Many, reg),
        Err(_) => (sources.source(block, index, Reg::S(reg)), reg),
    }
}

/// The SGPR an operand names, VCC's halves (106 and 107) among them.
fn sgpr(o: &Operand) -> Option<u8> {
    matches!(o, Operand::Sgpr(_) | Operand::VccLo | Operand::VccHi).then(|| o.code() as u8)
}

/// The SGPR `inst` copies into `reg`, where it is an `s_mov_b32` or `s_mov_b64` of SGPRs that writes `reg`.
fn copied(inst: &Inst, reg: u8) -> Option<u8> {
    let Fields::Sop1 { sdst, src0 } = &inst.fields else { return None };
    let (d, x) = (sgpr(sdst)?, sgpr(src0)?);
    match inst.op.name() {
        "s_mov_b32" if d == reg => Some(x),
        "s_mov_b64" if reg.wrapping_sub(d) < 2 => Some(x.wrapping_add(reg.wrapping_sub(d))),
        _ => None,
    }
}

/// The user SGPR whose value `reg` holds as instruction `index` of block `block` reads it, seen through copies: `None`
/// for one the program wrote.
pub fn entry(sources: &Sources, block: BlockId, index: usize, reg: u8) -> Option<u8> {
    match def(sources, block, index, reg) {
        (Source::Entry, r) => Some(r),
        _ => None,
    }
}

/// The values of the `dwords` SGPRs from `first` as instruction `index` of block `block` reads them, where each is a
/// constant the program computes in scalar operations from constants ([`folded`]): the S# a static sampler compiles
/// to, for one.
pub fn constant(sources: &Sources, block: BlockId, index: usize, first: u8, dwords: u8) -> Option<Vec<u32>> {
    (0..dwords).map(|k| folded(sources, block, index, first.wrapping_add(k), &Fold::default())).collect()
}

/// The definitions [`folded`] looks through for one value at most.
const FOLD_STEPS: u32 = 256;

/// A definition: its instruction (block and index) and the register of its result.
type Def = (BlockId, usize, u8);

/// What a register or a definition folds to: a value; nothing yet, where the only way to a value leads back through
/// copies to a definition still being folded (a loop carrying the value round unchanged); or no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Folded {
    Value(u32),
    Cycle,
    Unknown,
}

/// One [`folded`] query's work: what each definition it looked through folded to, so a definition several operands
/// reach is folded once; the definitions being folded, each with how many non-copy instructions were being evaluated
/// when it started; and the steps left. A definition that folds to none makes the whole query none, so what was folded
/// while it was open, taking a loop's value for its own, is never read.
struct Fold {
    values: RefCell<HashMap<Def, Folded>>,
    open: RefCell<Vec<(Def, u32)>>,
    evaluating: Cell<u32>,
    steps: Cell<u32>,
}

impl Default for Fold {
    fn default() -> Self {
        Fold { values: RefCell::default(), open: RefCell::default(), evaluating: Cell::new(0), steps: Cell::new(FOLD_STEPS) }
    }
}

/// The value of `reg` as instruction `index` of block `block` reads it, where the program makes it from constants:
/// moves (`s_mov_b32`, `s_mov_b64`, `s_movk_i32`), `s_not_b32`, `s_brev_b32`, `s_bfm_b32`, the 32-bit bitwise, shift
/// and arithmetic operations, and their 64-bit forms (`s_not_b64`, `s_bfm_b64`, the 64-bit bitwise operations and
/// shifts, a register their 64-bit result's low or high half), of constants or of SGPRs that are themselves such
/// values. Where several definitions reach it, it is the value they all fold to, a loop that copies it round aside.
/// Each definition it looks through is folded once and takes one of `fold`'s steps, so a value made through more than
/// [`FOLD_STEPS`] definitions isn't one.
fn folded(sources: &Sources, block: BlockId, index: usize, reg: u8, fold: &Fold) -> Option<u32> {
    match fold_register(sources, block, index, reg, fold) {
        Folded::Value(v) => Some(v),
        _ => None,
    }
}

/// [`folded`]'s answer, or [`Folded::Cycle`] where it is still open.
fn fold_register(sources: &Sources, block: BlockId, index: usize, reg: u8, fold: &Fold) -> Folded {
    let definitions = match sources.source(block, index, Reg::S(reg)) {
        Source::At(b, i) => return fold_definition(sources, (b, i, reg), fold),
        Source::Entry => return Folded::Unknown,
        Source::Many => match sources.definitions(block, index, Reg::S(reg)) {
            Some(d) => d,
            None => return Folded::Unknown,
        },
    };
    let mut found = Folded::Cycle;
    for d in definitions {
        let Source::At(b, i) = d else { return Folded::Unknown };
        match (fold_definition(sources, (b, i, reg), fold), found) {
            (Folded::Unknown, _) => return Folded::Unknown,
            (Folded::Cycle, _) => {}
            (Folded::Value(v), Folded::Value(w)) if v != w => return Folded::Unknown,
            (v, _) => found = v,
        }
    }
    found
}

/// What definition `def` folds to: through a copy, what its source does; else what [`evaluate`] finds. Reaching a
/// definition still being folded is [`Folded::Cycle`] only through copies alone; through any other instruction the
/// value may change on each trip round the loop, so it is none.
fn fold_definition(sources: &Sources, def: Def, fold: &Fold) -> Folded {
    if let Some(&v) = fold.values.borrow().get(&def) {
        if v != Folded::Cycle {
            return v;
        }
        let open = fold.open.borrow().iter().find(|(d, _)| *d == def).map(|&(_, evaluating)| evaluating);
        return match open {
            Some(e) if e == fold.evaluating.get() => Folded::Cycle,
            _ => Folded::Unknown,
        };
    }
    let Some(left) = fold.steps.get().checked_sub(1) else { return Folded::Unknown };
    fold.steps.set(left);
    fold.values.borrow_mut().insert(def, Folded::Cycle);
    fold.open.borrow_mut().push((def, fold.evaluating.get()));
    let (b, i, at) = def;
    let inst = &sources.program.blocks[b as usize].insts[i];
    let v = match copied(inst, at) {
        Some(from) => fold_register(sources, b, i, from, fold),
        None => {
            fold.evaluating.set(fold.evaluating.get() + 1);
            let v = evaluate(sources, b, i, at, fold);
            fold.evaluating.set(fold.evaluating.get() - 1);
            v.map_or(Folded::Unknown, Folded::Value)
        }
    };
    fold.open.borrow_mut().pop();
    if v == Folded::Cycle {
        fold.values.borrow_mut().remove(&def);
        return if fold.open.borrow().is_empty() { Folded::Unknown } else { v };
    }
    fold.values.borrow_mut().insert(def, v);
    v
}

/// The value register `at` holds after instruction `i` of block `b` writes it, for [`folded`].
fn evaluate(sources: &Sources, b: BlockId, i: usize, at: u8, fold: &Fold) -> Option<u32> {
    let inst = &sources.program.blocks[b as usize].insts[i];
    let wide = |o: &Operand| match *o {
        Operand::Literal(x) => Some(u64::from(x)),
        Operand::Int(n) => Some(i64::from(n) as u64),
        _ => None,
    };
    let value = |o: &Operand| match sgpr(o) {
        Some(x) => folded(sources, b, i, x, fold),
        None => wide(o).map(|v| v as u32),
    };
    let pair = |o: &Operand| match sgpr(o) {
        Some(x) => Some(u64::from(folded(sources, b, i, x, fold)?) | u64::from(folded(sources, b, i, x.wrapping_add(1), fold)?) << 32),
        None => wide(o),
    };
    let half = |d: &Operand, v: u64| match sgpr(d) {
        Some(d) if at == d => Some(v as u32),
        Some(d) if at == d.wrapping_add(1) => Some((v >> 32) as u32),
        _ => None,
    };
    match (inst.op.name(), &inst.fields) {
        ("s_bfm_b64", Fields::Sop2 { sdst, src0, src1 }) => {
            let (x, y) = (value(src0)?, value(src1)?);
            half(sdst, ((1u64 << (x & 63)) - 1) << (y & 63))
        }
        ("s_not_b64", Fields::Sop1 { sdst, src0 }) => half(sdst, !pair(src0)?),
        (name @ ("s_and_b64" | "s_or_b64" | "s_xor_b64" | "s_andn2_b64" | "s_orn2_b64"), Fields::Sop2 { sdst, src0, src1 }) => {
            let (x, y) = (pair(src0)?, pair(src1)?);
            half(
                sdst,
                match name {
                    "s_and_b64" => x & y,
                    "s_or_b64" => x | y,
                    "s_xor_b64" => x ^ y,
                    "s_andn2_b64" => x & !y,
                    _ => x | !y,
                },
            )
        }
        (name @ ("s_lshl_b64" | "s_lshr_b64"), Fields::Sop2 { sdst, src0, src1 }) => {
            let (x, y) = (pair(src0)?, value(src1)? & 63);
            half(sdst, if name == "s_lshl_b64" { x << y } else { x >> y })
        }
        ("s_mov_b32", Fields::Sop1 { src0, .. }) => value(src0),
        ("s_movk_i32", Fields::Sopk { simm16, .. }) => Some(i32::from(*simm16 as i16) as u32),
        ("s_mov_b64", Fields::Sop1 { sdst, src0 }) => half(sdst, wide(src0)?),
        ("s_not_b32", Fields::Sop1 { src0, .. }) => Some(!value(src0)?),
        ("s_brev_b32", Fields::Sop1 { src0, .. }) => Some(value(src0)?.reverse_bits()),
        (name, Fields::Sop2 { src0, src1, .. }) => {
            let (x, y) = (value(src0)?, value(src1)?);
            Some(match name {
                "s_bfm_b32" => (((1u64 << (x & 31)) - 1) as u32) << (y & 31),
                "s_and_b32" => x & y,
                "s_or_b32" => x | y,
                "s_xor_b32" => x ^ y,
                "s_andn2_b32" => x & !y,
                "s_orn2_b32" => x | !y,
                "s_lshl_b32" => x << (y & 31),
                "s_lshr_b32" => x >> (y & 31),
                "s_ashr_i32" => ((x as i32) >> (y & 31)) as u32,
                "s_add_u32" | "s_add_i32" => x.wrapping_add(y),
                "s_sub_u32" | "s_sub_i32" => x.wrapping_sub(y),
                "s_mul_i32" => x.wrapping_mul(y),
                _ => return None,
            })
        }
        _ => None,
    }
}

/// Which remap a followed place indexes, and so the size of its slots: a T#'s or V#'s, or an S#'s.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Bank {
    Resource,
    Sampler,
}

impl Bank {
    fn stride(self) -> u32 {
        match self {
            Bank::Resource => RESOURCE_STRIDE,
            Bank::Sampler => SAMPLER_STRIDE,
        }
    }
}

/// What an instruction does to the shadow registers beside what it does to the console's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Follow {
    /// A load puts in the shadow of `sdata + dword` the remap position (`Ctx::console_slot`) of root slot `k`'s
    /// descriptor it reads there: its byte offset, the load's immediate plus its SGPR offset, over `bank`'s stride.
    Load { dword: u8, k: u32, bank: Bank },
    /// A move copies one shadow register to another.
    Move { from: Slot, to: Slot },
}

/// The shadow registers' writes, by instruction (block and index).
pub(super) type Follows = crate::hash::FxMap<(usize, usize), Vec<Follow>>;

/// Shadow registers in each bank: one per SGPR code, then one per lane of each VGPR.
const BANK_SHADOWS: Slot = 256 + 256 * 64;
const _: () = assert!(SHADOWS as u32 + 2 * BANK_SHADOWS as u32 <= Slot::MAX as u32 + 1);

/// The shadow register that holds, for `bank`, the remap position of the descriptor whose first dword `holder` holds.
pub(super) fn shadow(holder: Holder, bank: Bank) -> Slot {
    let base = SHADOWS + BANK_SHADOWS * Slot::from(bank == Bank::Sampler);
    match holder {
        Holder::Sgpr(r) => base + Slot::from(r),
        Holder::Lane(v, l) => base + 256 + 64 * Slot::from(v) + Slot::from(l & 63),
    }
}

/// Adds to `follows` what following a descriptor of `bank` from `loads` through `moves` takes, root slot `k_of(load)`
/// for each load; the shadow register that holds its place at the reader, whose first dword is SGPR `first`.
pub(super) fn follow(follows: &mut Follows, loads: &[Load], moves: &[Move], first: u8, bank: Bank, k_of: impl Fn(&Load) -> u32) -> Slot {
    let mut add = |at: (BlockId, usize), f: Follow| {
        let v = follows.entry((at.0 as usize, at.1)).or_default();
        if !v.contains(&f) {
            v.push(f);
        }
    };
    for l in loads {
        add(l.at, Follow::Load { dword: l.dword, k: k_of(l), bank });
    }
    for m in moves {
        add(m.at, Follow::Move { from: shadow(m.from, bank), to: shadow(m.to, bank) });
    }
    shadow(Holder::Sgpr(first), bank)
}

impl Ctx<'_, '_> {
    /// Writes the shadow registers the current instruction writes, after it ran: every move's source read before any
    /// write.
    pub(super) fn follow(&mut self, inst: &Inst) {
        let Some(follows) = self.follows.get(&(self.cur, self.index)).cloned() else { return };
        let mut writes = Vec::with_capacity(follows.len());
        for f in follows {
            match (f, &inst.fields) {
                (Follow::Load { dword, k, bank }, Fields::Smem(s)) => {
                    let mut at = self.i32(i64::from(s.offset) + 4 * i64::from(dword));
                    if let Some(&o) = self.soffsets.get(&(self.cur, self.index)) {
                        at = self.b.bin(BinOp::Add, at, o);
                    }
                    let shift = self.i32(bank.stride().trailing_zeros().into());
                    let slot = self.b.bin(BinOp::LShr, at, shift);
                    let position = self.console_slot(k, slot);
                    writes.push((shadow(Holder::Sgpr(s.sdata.wrapping_add(dword)), bank), position));
                }
                (Follow::Move { from, to }, _) => {
                    let v = self.get(from);
                    writes.push((to, v));
                }
                _ => {}
            }
        }
        for (slot, v) in writes {
            self.set(slot, v);
        }
    }
}

impl Origin {
    /// Its shape, without offsets or parameter numbers: what the census counts.
    pub fn shape(&self) -> String {
        match self {
            Origin::Indexed { root, soffset, high, .. } => {
                let by = if soffset.is_some() { " with an SGPR offset" } else { "" };
                format!("s_load{by} from a {} root parameter, {high}", root_label(*root))
            }
            Origin::Followed { loads, .. } => {
                let mut roots: Vec<&str> = loads.iter().map(|l| root_label(l.root)).collect();
                roots.sort_unstable();
                roots.dedup();
                format!("s_loads chosen as the program runs, from {} root parameters", roots.join(" and "))
            }
            Origin::Other(s) => s.clone(),
        }
    }
}

/// How a load from a root constants parameter came by its address's high half, as a load's shape names it.
fn high_label(high: Option<u32>) -> String {
    if high.is_some() { "high half a constant".into() } else { "high half the next constant".into() }
}

/// The root parameter whose user SGPRs hold `sgpr`.
fn param_of(native: &NativeProgram, sgpr: u8) -> Option<usize> {
    native.layout.iter().position(|p| {
        let first = u32::from(native.stage.user_sgpr(p.user_data));
        (first..first + p.sgprs.max(1)).contains(&u32::from(sgpr))
    })
}

fn param_kind(native: &NativeProgram, sgpr: u8) -> &'static str {
    param_of(native, sgpr).map_or("no parameter", |p| root_label(native.layout[p].root))
}

fn root_label(root: RootType) -> &'static str {
    match root {
        RootType::Constants => "constants",
        RootType::Descriptor => "root descriptor",
        RootType::Table => "table",
        RootType::StaticSampler => "static sampler",
        RootType::ResourceHeap => "resource heap",
        RootType::SamplerHeap => "sampler heap",
        RootType::VertexBuffers => "vertex-buffer table",
        RootType::BaseVertex => "base vertex",
        RootType::StartInstance => "start instance",
        RootType::Other(_) => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::native::{ComputeIo, RootParam};
    use crate::container::{HwStage, StageIo, Wave};
    use crate::ir::Program;
    use crate::testing::Asm;
    use Operand::*;

    fn param(root: RootType, user_data: u8, sgprs: u32) -> RootParam {
        RootParam { root, table_offset_dwords: 0, sgprs, base_register: 0, user_data, slot: 0 }
    }

    fn native(code: Vec<u32>) -> NativeProgram {
        NativeProgram {
            stage: HwStage::Cs,
            wave: Wave::W32,
            vgprs: 256,
            sgprs: 106,
            lds_bytes: 0,
            layout: vec![param(RootType::Constants, 0, 2), param(RootType::Table, 4, 1)],
            used: Vec::new(),
            io: StageIo::Cs(ComputeIo { rsrc2: 6 << 1, threads: [32, 1, 1] }),
            code,
        }
    }

    fn traced(a: Asm, first: u8, dwords: u8) -> Origin {
        let n = native(a.finish());
        let p = Program::build(&n.code, n.stage, n.wave).unwrap();
        let last = p.blocks.len() as BlockId - 1;
        trace(&Sources::new(&p), &n, last, p.blocks[last as usize].insts.len(), first, dwords)
    }

    fn table_load(a: &mut Asm, soffset: Option<Operand>) {
        a.sop1("s_mov_b32", Sgpr(5), Literal(0x1234));
        a.smem("s_load_dwordx8", 8, 4, 0x40, soffset);
    }

    #[test]
    fn a_descriptor_loaded_from_a_table_parameter_is_that_table_at_its_offset_and_sgpr_offset() {
        let mut a = Asm::new();
        table_load(&mut a, None);
        let high = "high half a constant".to_string();
        assert_eq!(
            traced(a, 8, 8),
            Origin::Indexed {
                param: 1,
                root: RootType::Table,
                load: (0, 1),
                offset: 0x40,
                soffset: None,
                high: high.clone(),
                address: None
            }
        );
        let mut a = Asm::new();
        table_load(&mut a, Some(Sgpr(1)));
        assert_eq!(
            traced(a, 12, 4),
            Origin::Indexed { param: 1, root: RootType::Table, load: (0, 1), offset: 0x50, soffset: Some(Sgpr(1)), high, address: None }
        );
    }

    #[test]
    fn constant_sgprs_are_read_through_the_ways_compilers_build_them() {
        let mut a = Asm::new();
        a.sopk("s_movk_i32", Sgpr(16), 0x3092);
        a.sop2("s_bfm_b32", Sgpr(17), Int(12), Int(12));
        a.sop1("s_mov_b64", Sgpr(18), Literal(0x1850_0000));
        a.sop1("s_mov_b64", Sgpr(20), Int(-2));
        a.sop1("s_mov_b32", Sgpr(22), Sgpr(17));
        a.sopk("s_movk_i32", Sgpr(23), 0x8000);
        a.sop1("s_not_b32", Sgpr(24), Sgpr(16));
        a.sop1("s_brev_b32", Sgpr(25), Int(1));
        a.sop2("s_or_b32", Sgpr(26), Sgpr(25), Sgpr(17));
        a.sop2("s_lshl_b32", Sgpr(27), Literal(0x30), Int(4));
        a.smem("s_load_dword", 28, 4, 0, None);
        a.sop2("s_or_b32", Sgpr(29), Sgpr(28), Int(1));
        let n = native(a.finish());
        let p = Program::build(&n.code, n.stage, n.wave).unwrap();
        let p = Sources::new(&p);
        let end = p.program.blocks[0].insts.len();
        assert_eq!(constant(&p, 0, end, 16, 4), Some(vec![0x3092, 0xFF_F000, 0x1850_0000, 0]), "a 64-bit literal zero-extends");
        assert_eq!(constant(&p, 0, end, 20, 4), Some(vec![0xFFFF_FFFE, 0xFFFF_FFFF, 0xFF_F000, 0xFFFF_8000]));
        assert_eq!(constant(&p, 0, end, 24, 4), Some(vec![!0x3092, 0x8000_0000, 0x80FF_F000, 0x300]), "folded from constants");
        assert_eq!(constant(&p, 0, end, 26, 3), None, "loaded");
        assert_eq!(constant(&p, 0, end, 29, 1), None, "made from a loaded value");
    }

    #[test]
    fn constants_in_vcc_and_carried_round_loops_by_copies_are_folded() {
        let mut a = Asm::new();
        a.sopk("s_movk_i32", Sgpr(104), 0x3092);
        a.sop2("s_bfm_b32", Sgpr(105), Int(2), Int(22));
        a.sop1("s_mov_b64", VccLo, Literal(0x1850_0000));
        a.sopk("s_movk_i32", Sgpr(76), 0x92);
        a.sop2("s_bfm_b32", Sgpr(77), Int(2), Int(22));
        a.sop2("s_bfm_b64", Sgpr(78), Int(2), Int(54));
        a.sop1("s_mov_b32", Sgpr(30), Int(0));
        a.sop1("s_mov_b32", Sgpr(50), Int(1));
        a.sop1("s_mov_b32", Sgpr(60), Int(0));
        let top = a.label();
        a.place(top);
        a.sop1("s_mov_b64", Sgpr(88), Sgpr(76));
        a.sop1("s_mov_b64", Sgpr(90), Sgpr(78));
        a.sop1("s_mov_b64", Sgpr(76), Sgpr(88));
        a.sop1("s_mov_b64", Sgpr(78), Sgpr(90));
        a.sop2("s_add_u32", Sgpr(30), Sgpr(30), Int(1));
        a.sop1("s_mov_b32", Sgpr(52), Int(2));
        a.sop1("s_mov_b32", Sgpr(50), Sgpr(52));
        a.sop2("s_add_u32", Sgpr(61), Sgpr(60), Int(1));
        a.sop1("s_mov_b32", Sgpr(60), Sgpr(61));
        a.branch("s_cbranch_scc0", top);
        a.sop1("s_mov_b32", Sgpr(0), Sgpr(0));
        let n = native(a.finish());
        let p = Program::build(&n.code, n.stage, n.wave).unwrap();
        let p = Sources::new(&p);
        let last = p.program.blocks.len() as BlockId - 1;
        let end = p.program.blocks[last as usize].insts.len();
        assert_eq!(constant(&p, last, end, 104, 4), Some(vec![0x3092, 0xC0_0000, 0x1850_0000, 0]), "dwords in VCC");
        assert_eq!(constant(&p, last, end, 88, 4), Some(vec![0x92, 0xC0_0000, 0, 0xC0_0000]), "copied round the loop");
        assert_eq!(constant(&p, last, end, 76, 4), Some(vec![0x92, 0xC0_0000, 0, 0xC0_0000]), "copied back");
        assert_eq!(constant(&p, last, end, 30, 1), None, "a counter");
        assert_eq!(constant(&p, last, end, 60, 1), None, "a counter copied back");
        assert_eq!(constant(&p, last, end, 50, 1), Some(vec![2]), "set in the loop, read after it");
        assert_eq!(constant(&p, last - 1, 0, 50, 1), None, "1 on entry, 2 round the loop");
        assert_eq!(constant(&p, last - 1, 0, 76, 2), Some(vec![0x92, 0xC0_0000]), "at the loop's top");
        assert_eq!(constant(&p, last - 1, 0, 88, 1), None, "unset on the first trip");
    }

    #[test]
    fn a_loop_of_copies_that_also_takes_a_loaded_value_folds_to_none() {
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(70), Int(7));
        let (top, skip) = (a.label(), a.label());
        a.place(top);
        a.sop1("s_mov_b32", Sgpr(71), Sgpr(70));
        a.sop2("s_add_u32", Sgpr(72), Sgpr(71), Sgpr(70));
        a.branch("s_cbranch_scc0", skip);
        a.smem("s_load_dword", 71, 4, 0, None);
        a.place(skip);
        a.sop1("s_mov_b32", Sgpr(70), Sgpr(71));
        a.branch("s_cbranch_scc1", top);
        a.sop1("s_mov_b32", Sgpr(0), Sgpr(0));
        let n = native(a.finish());
        let p = Program::build(&n.code, n.stage, n.wave).unwrap();
        let p = Sources::new(&p);
        let last = p.program.blocks.len() as BlockId - 1;
        let end = p.program.blocks[last as usize].insts.len();
        assert_eq!(constant(&p, last, end, 70, 1), None);
        assert_eq!(constant(&p, last, end, 72, 1), None);
        assert_eq!(constant(&p, 1, 1, 71, 1), None);
    }

    #[test]
    fn copies_of_the_base_and_of_the_descriptor_are_seen_through() {
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(20), Sgpr(4));
        a.sopk("s_movk_i32", Sgpr(21), 0);
        a.smem("s_load_dwordx8", 8, 20, 0x60, None);
        a.sop1("s_mov_b64", Sgpr(30), Sgpr(12));
        a.sop1("s_mov_b64", Sgpr(32), Sgpr(14));
        let high = "high half a constant".into();
        assert_eq!(
            traced(a, 30, 4),
            Origin::Indexed { param: 1, root: RootType::Table, load: (0, 2), offset: 0x70, soffset: None, high, address: None }
        );
    }

    #[test]
    fn a_base_copied_round_a_loop_or_on_one_path_is_one_definition() {
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(68), Sgpr(4));
        a.sopk("s_movk_i32", Sgpr(69), 0);
        let top = a.label();
        a.place(top);
        a.sop1("s_mov_b64", Sgpr(58), Sgpr(68));
        a.smem("s_load_dwordx8", 96, 68, 0x40, None);
        a.sop1("s_mov_b64", Sgpr(68), Sgpr(58));
        a.branch("s_cbranch_scc0", top);
        let high = "high half a constant".to_string();
        assert_eq!(
            traced(a, 96, 8),
            Origin::Indexed { param: 1, root: RootType::Table, load: (1, 1), offset: 0x40, soffset: None, high, address: None }
        );
        let paths = |other: Operand| {
            let mut a = Asm::new();
            a.sop1("s_mov_b32", Sgpr(20), Sgpr(4));
            a.sopk("s_movk_i32", Sgpr(21), 0);
            let (skip, join) = (a.label(), a.label());
            a.branch("s_cbranch_scc1", skip);
            a.sop1("s_mov_b32", Sgpr(20), other);
            a.branch("s_branch", join);
            a.place(skip);
            a.place(join);
            a.smem("s_load_dwordx8", 8, 20, 0x60, None);
            a
        };
        assert!(matches!(traced(paths(Sgpr(4)), 8, 8), Origin::Indexed { param: 1, .. }), "copied from the same user SGPR on both");
        assert_eq!(
            traced(paths(Sgpr(0)), 8, 8),
            Origin::Other("s_load from an address with several definitions, high half a constant".into()),
            "from another user SGPR on one path"
        );
    }

    #[test]
    fn a_loop_that_swaps_two_bases_is_several_definitions() {
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(20), Sgpr(4));
        a.sop1("s_mov_b32", Sgpr(21), Sgpr(0));
        a.sopk("s_movk_i32", Sgpr(31), 0);
        let top = a.label();
        a.place(top);
        a.sop1("s_mov_b64", Sgpr(22), Sgpr(20));
        a.sop1("s_mov_b32", Sgpr(20), Sgpr(23));
        a.sop1("s_mov_b32", Sgpr(21), Sgpr(22));
        a.sop1("s_mov_b32", Sgpr(30), Sgpr(20));
        a.smem("s_load_dwordx8", 8, 30, 0x40, None);
        a.branch("s_cbranch_scc0", top);
        assert_eq!(traced(a, 8, 8), Origin::Other("s_load from an address with several definitions, high half a constant".into()));
    }

    /// Block 1 loads `s[8:15]` from `offsets[0]` and block 2 from `offsets[1]`, as `s0` picks; block 3 joins them.
    fn two_paths(offsets: [i32; 2], soffset: Option<Operand>) -> Asm {
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(5), Literal(0x1234));
        let (other, join) = (a.label(), a.label());
        a.sopc("s_cmp_eq_u32", Sgpr(0), Int(0));
        a.branch("s_cbranch_scc1", other);
        a.smem("s_load_dwordx8", 8, 4, offsets[0], soffset);
        a.branch("s_branch", join);
        a.place(other);
        a.smem("s_load_dwordx8", 8, 4, offsets[1], soffset);
        a.place(join);
        a
    }

    fn load(at: (BlockId, usize), offset: i64, soffset: Option<Operand>) -> Load {
        Load { param: 1, root: RootType::Table, at, dword: 0, offset, soffset, address: None }
    }

    #[test]
    fn loads_on_different_paths_are_followed_and_the_same_place_on_every_path_is_indexed() {
        let high = "high half a constant".to_string();
        assert_eq!(
            traced(two_paths([0x40, 0x40], None), 8, 8),
            Origin::Indexed { param: 1, root: RootType::Table, load: (1, 0), offset: 0x40, soffset: None, high, address: None }
        );
        let loads = vec![load((1, 0), 0x40, None), load((2, 0), 0x60, None)];
        assert_eq!(traced(two_paths([0x40, 0x60], None), 8, 8), Origin::Followed { loads, moves: Vec::new() });
        let s1 = Some(Sgpr(1));
        let loads = vec![load((1, 0), 0x40, s1), load((2, 0), 0x40, s1)];
        assert_eq!(traced(two_paths([0x40, 0x40], s1), 8, 8), Origin::Followed { loads, moves: Vec::new() });
        assert_eq!(traced(two_paths([0x40, 0x60], None), 8, 8).shape(), "s_loads chosen as the program runs, from table root parameters");

        let mut a = two_paths([0x40, 0x60], None);
        a.sop1("s_mov_b64", Sgpr(20), Sgpr(8));
        for k in (22..28).step_by(2) {
            a.sop1("s_mov_b64", Sgpr(k), Sgpr(k - 12));
        }
        let Origin::Followed { moves, .. } = traced(a, 20, 8) else { panic!("followed") };
        assert_eq!(moves, vec![Move { at: (3, 0), from: Holder::Sgpr(8), to: Holder::Sgpr(20) }]);
    }

    #[test]
    fn a_descriptor_split_across_loads_of_one_place_is_indexed_by_its_first_dword() {
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(5), Literal(0x1234));
        a.smem("s_load_dwordx4", 8, 4, 0x40, None);
        a.smem("s_load_dwordx4", 12, 4, 0x50, None);
        let high = "high half a constant".to_string();
        assert_eq!(
            traced(a, 8, 8),
            Origin::Indexed { param: 1, root: RootType::Table, load: (0, 1), offset: 0x40, soffset: None, high, address: None }
        );
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(5), Literal(0x1234));
        a.smem("s_load_dwordx4", 8, 4, 0x40, None);
        a.smem("s_load_dwordx4", 12, 4, 0x60, None);
        assert_eq!(traced(a, 8, 8), Origin::Other("split across loads".into()));
    }

    #[test]
    fn a_descriptor_split_across_loads_at_sgpr_offsets_or_across_paths_is_refused() {
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(5), Literal(0x1234));
        for (dst, offset, values) in [(8, 0x40, [16, 32]), (12, 0x50, [48, 64])] {
            let (other, join) = (a.label(), a.label());
            a.sopc("s_cmp_eq_u32", Sgpr(0), Int(0));
            a.branch("s_cbranch_scc1", other);
            a.sop1("s_mov_b32", Sgpr(3), Int(values[0]));
            a.branch("s_branch", join);
            a.place(other);
            a.sop1("s_mov_b32", Sgpr(3), Int(values[1]));
            a.place(join);
            a.smem("s_load_dwordx4", dst, 4, offset, Some(Sgpr(3)));
        }
        assert_eq!(traced(a, 8, 8), Origin::Other("split across loads".into()));

        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(5), Literal(0x1234));
        let (other, join) = (a.label(), a.label());
        a.sopc("s_cmp_eq_u32", Sgpr(0), Int(0));
        a.branch("s_cbranch_scc1", other);
        a.smem("s_load_dwordx4", 8, 4, 0x40, None);
        a.smem("s_load_dwordx4", 12, 4, 0x70, None);
        a.branch("s_branch", join);
        a.place(other);
        a.smem("s_load_dwordx4", 8, 4, 0x60, None);
        a.smem("s_load_dwordx4", 12, 4, 0x50, None);
        a.place(join);
        assert_eq!(traced(a, 8, 8), Origin::Other("split across loads".into()));
    }

    #[test]
    fn a_descriptor_spilled_to_vgpr_lanes_is_traced_through_them() {
        let mut a = Asm::new();
        table_load(&mut a, None);
        for k in 0..8u8 {
            a.v("v_writelane_b32", 40, &[Sgpr(8 + k), Int(k as i8 + 3)]);
        }
        for k in (8..16).step_by(2) {
            a.sop1("s_mov_b64", Sgpr(k), Int(0));
        }
        for k in 0..8u8 {
            a.v("v_readlane_b32", 20 + k, &[Vgpr(40), Int(k as i8 + 3)]);
        }
        let high = "high half a constant".to_string();
        assert_eq!(
            traced(a.clone(), 20, 8),
            Origin::Indexed { param: 1, root: RootType::Table, load: (0, 1), offset: 0x40, soffset: None, high, address: None }
        );
        a.v("v_mov_b32", 40, &[Int(0)]);
        a.v("v_readlane_b32", 30, &[Vgpr(40), Int(3)]);
        assert_eq!(traced(a.clone(), 30, 1), Origin::Other("a spill lane written by v_mov_b32".into()));
        a.v("v_readlane_b32", 31, &[Vgpr(41), Int(3)]);
        assert_eq!(traced(a, 31, 1), Origin::Other("a spill lane the program didn't write".into()));
    }

    #[test]
    fn a_descriptor_loaded_up_to_vcc_and_spilled_from_it_is_traced_through_the_lanes() {
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(5), Literal(0x1234));
        a.smem("s_load_dwordx8", 100, 4, 0x40, None);
        for k in 0..8u8 {
            let from = match 100 + k {
                106 => VccLo,
                107 => VccHi,
                r => Sgpr(r),
            };
            a.v("v_writelane_b32", 40, &[from, Int(k as i8 + 21)]);
        }
        a.sop1("s_mov_b64", VccLo, Int(0));
        for k in 0..8u8 {
            a.v("v_readlane_b32", 20 + k, &[Vgpr(40), Int(k as i8 + 21)]);
        }
        let high = "high half a constant".to_string();
        assert_eq!(
            traced(a, 20, 8),
            Origin::Indexed { param: 1, root: RootType::Table, load: (0, 1), offset: 0x40, soffset: None, high, address: None }
        );
    }

    #[test]
    fn a_table_address_spilled_to_vgpr_lanes_is_traced_through_them() {
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(20), Sgpr(4));
        a.sopk("s_movk_i32", Sgpr(21), 0);
        a.v("v_writelane_b32", 40, &[Sgpr(20), Int(3)]);
        a.v("v_writelane_b32", 40, &[Sgpr(21), Int(4)]);
        a.sop1("s_mov_b64", Sgpr(20), Int(0));
        a.v("v_readlane_b32", 30, &[Vgpr(40), Int(3)]);
        a.v("v_readlane_b32", 31, &[Vgpr(40), Int(4)]);
        a.smem("s_load_dwordx8", 8, 30, 0x40, None);
        let high = "high half a constant".to_string();
        assert_eq!(
            traced(a.clone(), 8, 8),
            Origin::Indexed { param: 1, root: RootType::Table, load: (0, 7), offset: 0x40, soffset: None, high, address: None }
        );
        let mut b = Asm::new();
        b.v("v_mov_b32", 40, &[Int(0)]);
        b.v("v_readlane_b32", 30, &[Vgpr(40), Int(3)]);
        b.sopk("s_movk_i32", Sgpr(31), 0);
        b.smem("s_load_dwordx8", 8, 30, 0x40, None);
        assert_eq!(
            traced(b, 8, 8),
            Origin::Other("s_load from an address by v_readlane_b32, high half a constant".into()),
            "a lane the program didn't spill an SGPR to"
        );
    }

    #[test]
    fn registers_exchanged_by_s_xor_keep_their_values() {
        let mut swapped = Asm::new();
        swapped.sop1("s_mov_b32", Sgpr(40), Sgpr(4));
        swapped.sopk("s_movk_i32", Sgpr(41), 0);
        swapped.sop1("s_mov_b64", Sgpr(24), Sgpr(40));
        swapped.sop1("s_mov_b64", Sgpr(40), Int(0));
        swapped.sop2("s_xor_b64", Sgpr(24), Sgpr(24), Sgpr(40));
        swapped.sop2("s_xor_b64", Sgpr(40), Sgpr(24), Sgpr(40));
        swapped.sop2("s_xor_b64", Sgpr(24), Sgpr(24), Sgpr(40));
        swapped.smem("s_load_dwordx8", 8, 40, 0x40, None);
        let high = "high half a constant".to_string();
        assert_eq!(
            traced(swapped, 8, 8),
            Origin::Indexed { param: 1, root: RootType::Table, load: (0, 7), offset: 0x40, soffset: None, high, address: None }
        );
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(40), Sgpr(4));
        a.sopk("s_movk_i32", Sgpr(41), 0);
        a.sop2("s_xor_b64", Sgpr(40), Sgpr(40), Sgpr(0));
        a.smem("s_load_dwordx8", 8, 40, 0x40, None);
        assert_eq!(traced(a, 8, 8), Origin::Other("s_load from an address by s_xor_b64, high half by s_xor_b64".into()), "one s_xor");
    }

    #[test]
    fn a_path_from_the_start_or_another_writer_is_named_among_several() {
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(5), Literal(0x1234));
        let join = a.label();
        a.sopc("s_cmp_eq_u32", Sgpr(0), Int(0));
        a.branch("s_cbranch_scc1", join);
        a.smem("s_load_dwordx8", 8, 4, 0x40, None);
        a.place(join);
        assert_eq!(traced(a, 8, 8), Origin::Other("several definitions, one of them user SGPRs (no parameter)".into()));
    }

    #[test]
    fn every_other_shape_is_named() {
        let mut a = Asm::new();
        table_load(&mut a, None);
        assert_eq!(traced(a, 12, 8), Origin::Other("split across loads".into()));

        let mut a = Asm::new();
        table_load(&mut a, None);
        a.sop1("s_mov_b32", Sgpr(9), Int(0));
        assert_eq!(traced(a, 8, 4), Origin::Other("its dwords from different definitions".into()));

        let mut a = Asm::new();
        a.smem("s_load_dwordx4", 8, 0, 0, None);
        let Origin::Indexed { root: RootType::Constants, address, high, .. } = traced(a, 8, 4) else { panic!("indexed") };
        assert_eq!((address, high.as_str()), (Some(Address { dword: 0, high: None }), "high half the next constant"));

        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(1), Sgpr(4));
        a.smem("s_load_dwordx4", 8, 0, 0, None);
        assert_eq!(traced(a, 8, 4), Origin::Other("s_load from a constants root parameter, high half from user SGPRs (table)".into()));

        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(1), Sgpr(9));
        a.smem("s_load_dwordx4", 8, 0, 0, None);
        assert_eq!(
            traced(a, 8, 4),
            Origin::Other("s_load from a constants root parameter, high half from user SGPRs (no parameter)".into())
        );

        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(8), Int(0));
        assert_eq!(traced(a, 8, 4), Origin::Other("written by s_mov_b32".into()));

        assert_eq!(traced(Asm::new(), 4, 1), Origin::Other("user SGPRs (table)".into()));
    }
}
