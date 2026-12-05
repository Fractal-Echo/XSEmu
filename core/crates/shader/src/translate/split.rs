//! A compute program in parts, for a host that refuses it whole or compiles it faster in pieces: each part is a
//! dispatch of the same groups that runs the instructions between two cuts, and hands its registers on to the next
//! through a scratch UAV, `u0, space 101`.
//!
//! A cut is an instruction of a block in no loop, so a wave passes it at most once; each cut dominates the next. A
//! part runs from its cut (the program's start for the first) to the next cut or an end: a wave that reaches the next
//! cut hands its registers on, one that reaches an end first is done, and each thread says which in the first dword
//! it hands on (1 to go on), so the next part ends a done wave at once. With LDS, the group's LDS goes along: a part
//! ends with a group barrier, where every wave still running has reached the cut (a wave that ended counts as there,
//! as the whole translation assumes for the console's own barriers), and each wave copies all of it, lane by lane, so
//! it doesn't matter which waves are done; the next part copies it back before a group barrier. No cut has a
//! float-mode write before it in its block. A scalar load's SGPR offset, which the translator keeps outside the
//! registers for the image places it names, is handed on like a register when an image after the cut needs it.
//!
//! The host gives each part a header in the root CBV `b2, space 0` ([`HEADER_REGISTER`]): the dispatch's groups along x
//! and y, how many groups the scratch has room for (`cap`), the first group it holds (`first`), then 1 for an indirect
//! dispatch, whose groups along x and y are read instead from its arguments, which the host binds as the root SRV
//! `t0, space 101` ([`SPLIT_SPACE`]). A part runs groups `first` up to `first + cap` (groups flattened
//! x first) and every other group ends at once. The scratch holds each held group's LDS, `cap` times, then the
//! registers the parts hand on, slot-major, after the go-on dword: register `k` of held host thread `t` (held group
//! times host threads plus the flat index) at dword `(k + 1) * cap * host threads + t` of that area.
//!
//! Parts are translated last to first: a part's prologue keeps none of the registers it sets, and each register (or
//! SGPR offset) the part reads before writing is loaded at the prologue's end the first time it's read; the part
//! before stores exactly those, so only live values cross a cut.

use super::{Ctx, Known, NU, PlaceSampler, RN, Refusal, Refusals, SCC, Slot, Translated, Value};
use crate::container::{NativeProgram, StageIo};
use crate::dxil::{BinOp, CastOp, Class, Const, Module, Pred, Type};
use crate::ir::Program;
use crate::isa::{Fields, Format, Op, Operand};

/// The register space of the scratch UAV (`u0`) and of an indirect dispatch's arguments (`t0`).
pub const SPLIT_SPACE: u32 = 101;

/// The header's root CBV, `b<HEADER_REGISTER>, space 0`, and its bytes: groups x and y, `cap`, `first`, then 1 for an
/// indirect dispatch (0 for a direct one), and three dwords of padding.
pub const HEADER_REGISTER: u32 = 2;
pub const HEADER_BYTES: u32 = 32;

/// Instruction `index` of block `block`, the first of a part after the first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cut {
    pub block: usize,
    pub index: usize,
}

/// A program translated as parts, run in order on the same groups with the scratch UAV between them.
#[derive(Clone, Debug)]
pub struct Split {
    pub parts: Vec<Translated>,
    pub cuts: Vec<Cut>,
    /// Dwords handed on at the busiest cut, per host thread: the go-on dword and the registers.
    pub registers: u32,
    /// LDS bytes per group the scratch holds, a multiple of 4.
    pub lds_bytes: u32,
    /// Host threads per group.
    pub host_threads: u32,
}

impl Split {
    /// Scratch bytes per group held.
    pub fn group_bytes(&self) -> u64 {
        u64::from(self.lds_bytes) + u64::from(self.host_threads) * u64::from(self.registers) * 4
    }

    /// Scratch bytes for `cap` groups held.
    pub fn scratch_bytes(&self, cap: u64) -> u64 {
        cap * self.group_bytes()
    }
}

/// What one part runs and hands on.
pub(super) struct Part {
    pub start: Option<Cut>,
    end: Option<Cut>,
    /// What the next part reads, stored at `end` in this order.
    saves: Vec<Hand>,
    /// What this part reads from the part before, in the order it's loaded.
    restores: Vec<Hand>,
    /// The blocks this part runs.
    pub blocks: Vec<bool>,
    /// The LDS bytes that go along with the registers.
    lds_bytes: u32,
    at: Option<At>,
    /// The one block every thread of the part returns from.
    exit: Option<crate::dxil::BlockId>,
}

/// A dword one part hands on to the next: a register, or the SGPR offset of a scalar load (block and index) in an
/// earlier part, which a later part's image places add to the descriptor's.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Hand {
    Slot(Slot),
    Soffset((usize, usize)),
}

/// Where the part's thread is in the scratch, once its prologue has read the header.
#[derive(Clone, Copy)]
struct At {
    scratch: Value,
    /// This thread's index among the held host threads, and how many there are.
    thread: Value,
    threads: Value,
    /// The byte its group's LDS starts at, and the byte the registers start at.
    lds: Value,
    registers: Value,
}

impl Part {
    fn new(program: &Program, start: Option<Cut>, end: Option<Cut>, saves: Vec<Hand>, lds_bytes: u32) -> Part {
        let mut blocks = vec![false; program.blocks.len()];
        let from = start.map_or(0, |c| c.block);
        let mut stack = vec![from];
        blocks[from] = true;
        while let Some(b) = stack.pop() {
            if end.is_some_and(|e| e.block == b) {
                continue;
            }
            for s in program.blocks[b].term.successors() {
                if !blocks[s as usize] {
                    blocks[s as usize] = true;
                    stack.push(s as usize);
                }
            }
        }
        Part { start, end, saves, restores: Vec::new(), blocks, lds_bytes, at: None, exit: None }
    }

    /// The instructions of block `b` this part runs: from the first, up to the end (`None`) or before the second.
    pub fn range(&self, b: usize) -> (usize, Option<usize>) {
        let from = self.start.filter(|c| c.block == b).map_or(0, |c| c.index);
        (from, self.end.filter(|c| c.block == b).map(|c| c.index))
    }
}

/// [`super::translate_on_host`] in `pieces` parts.
pub fn translate_on_host(native: &NativeProgram, place: &mut PlaceSampler<'_>, known: &Known, pieces: usize) -> Result<Split, Refusals> {
    split(native, &[], Some(place), known, pieces)
}

/// [`super::translate_dumping_known`] in `pieces` parts; the last part writes the dump.
#[cfg(any(test, feature = "testing"))]
pub fn translate_dumping(native: &NativeProgram, dump: &[Operand], known: &Known, pieces: usize) -> Result<Split, Refusals> {
    split(native, dump, None, known, pieces)
}

fn split(
    native: &NativeProgram,
    dump: &[Operand],
    mut host: Option<&mut PlaceSampler<'_>>,
    known: &Known,
    pieces: usize,
) -> Result<Split, Refusals> {
    const UNCUT: Refusal = Refusal::Form(Op::SEndpgm, "no places to cut it into parts");
    let StageIo::Cs(io) = &native.io else { return Err(Refusal::Stage(native.stage).into()) };
    let code = native.code_with_exports(|_| super::ExportFormat::Abgr32);
    let program = Program::build(&code, native.stage, native.wave).map_err(Refusal::Cfg)?;
    let uses_lds = program.instructions().any(|i| matches!(i.fields, Fields::Ds(_)));
    let lds_bytes = if uses_lds { native.lds_bytes.div_ceil(4) * 4 } else { 0 };
    let (candidates, total) = candidates(&program);
    let cuts = choose(&program.idom(), &candidates, total, pieces).ok_or(UNCUT)?;
    let host_threads = super::host_threads(super::layout(&program), super::group_threads(io)?);
    let mut saves = Vec::new();
    let mut parts = Vec::with_capacity(cuts.len() + 1);
    let mut registers = 0;
    for j in (0..=cuts.len()).rev() {
        let start = j.checked_sub(1).map(|k| cuts[k]);
        let mut part = Some(Part::new(&program, start, cuts.get(j).copied(), std::mem::take(&mut saves), lds_bytes));
        let place = host.as_mut().map(|h| &mut **h as &mut PlaceSampler<'_>);
        parts.push(super::translate_part(native, dump, false, None, &[], place, known, &mut part)?);
        saves = part.map(|p| p.restores).unwrap_or_default();
        registers = registers.max(saves.len() as u32 + 1);
    }
    parts.reverse();
    Ok(Split { parts, cuts, registers, lds_bytes, host_threads })
}

/// Lever only: why places to cut are missing in `native`.
pub fn census(native: &NativeProgram, known: &Known) -> String {
    let Ok(code) = Ok::<_, ()>(native.code_with_exports(|_| super::ExportFormat::Abgr32)) else { return String::new() };
    let Ok(program) = Program::build(&code, native.stage, native.wave) else { return "cfg".into() };
    let sources = crate::ir::sources::Sources::new(&program);
    let Ok((bounds, _, _)) = super::images::bind(&sources, native, &mut |_| Some(0), known.images_apart) else { return "bind".into() };
    let loads: Vec<((usize, usize), (usize, usize))> = bounds
        .iter()
        .flat_map(|(&at, b)| {
            let sampler = match &b.sampler {
                Some(super::images::SamplerAt::Heap(p)) => Some(p),
                _ => None,
            };
            [Some(&b.place), sampler].into_iter().flatten().filter_map(move |p| match p {
                super::images::Place::At { load: Some(load), .. } => Some((at, *load)),
                _ => None,
            })
        })
        .collect();
    let followed = bounds.values().filter(|b| matches!(b.place, super::images::Place::Followed { .. })).count();
    let uses_lds = program.instructions().any(|i| matches!(i.fields, Fields::Ds(_)));
    let blocked = std::cell::RefCell::new(crate::hash::FxMap::<(usize, usize), u32>::default());
    let (with, total) = candidates(&program, uses_lds, |after| {
        let mut any = false;
        for &(at, load) in &loads {
            if after(at) && !after(load) {
                *blocked.borrow_mut().entry(load).or_default() += 1;
                any = true;
            }
        }
        any
    });
    let (without, _) = candidates(&program, uses_lds, |_| false);
    let (bare, _) = candidates(&program, false, |_| false);
    let bins = |c: &[(Cut, u64)]| {
        let mut b = [0u32; 20];
        for (_, w) in c {
            b[((*w * 20) / total.max(1)).min(19) as usize] += 1;
        }
        b
    };
    let idom = program.idom();
    let mut top: Vec<_> = blocked.into_inner().into_iter().collect();
    top.sort_by_key(|x| std::cmp::Reverse(x.1));
    top.truncate(6);
    let mut out = format!(
        "blocks {} weight {total} lds {uses_lds} images {} soffset-loads {} followed {followed}\n  candidates {} | without soffset rule {} | without lds rule {}\n",
        program.blocks.len(),
        bounds.len(),
        loads.len(),
        with.len(),
        without.len(),
        bare.len()
    );
    out += &format!("  bins with    {:?}\n  bins without {:?}\n  bins bare    {:?}\n", bins(&with), bins(&without), bins(&bare));
    out += &format!("  top blocking loads (block, index) -> places: {top:?}\n");
    for pieces in [2, 3, 4, 6, 8] {
        out += &format!("  choose {pieces}: {:?} / without soffset {:?}\n", choose(&idom, &with, total, pieces), choose(&idom, &without, total, pieces));
    }
    out
}

/// A rough cost of an instruction's lowering, for balancing parts.
fn weight(op: Op, fields: &Fields) -> u64 {
    match fields {
        Fields::Mimg(_) => 900,
        Fields::Buf(_) if op.name().contains("format") => 900,
        Fields::Buf(_) | Fields::Flat(_) => 100,
        Fields::Smem(_) => 120,
        Fields::Valu(_) | Fields::Ds(_) => 10,
        _ if matches!(op.format(), Format::Mubuf | Format::Mtbuf) => 100,
        _ => 3,
    }
}

/// The places a program can be cut, each with the cost of what runs before it, cheapest first, and the whole cost.
fn candidates(program: &Program) -> (Vec<(Cut, u64)>, u64) {
    let n = program.blocks.len();
    let mut in_loop = vec![false; n];
    for (header, backs) in program.loops() {
        in_loop[header as usize] = true;
        let mut stack: Vec<u32> = backs.clone();
        while let Some(b) = stack.pop() {
            if in_loop[b as usize] {
                continue;
            }
            in_loop[b as usize] = true;
            stack.extend(program.blocks[b as usize].preds.iter().copied());
        }
    }
    let weights: Vec<Vec<u64>> = program.blocks.iter().map(|b| b.insts.iter().map(|i| weight(i.op, &i.fields)).collect()).collect();
    let block_weight: Vec<u64> = weights.iter().map(|w| w.iter().sum()).collect();
    let total: u64 = block_weight.iter().sum();
    let mut out = Vec::new();
    for (b, block) in program.blocks.iter().enumerate() {
        if in_loop[b] {
            continue;
        }
        let mut reach = vec![false; n];
        let mut stack = vec![b];
        while let Some(x) = stack.pop() {
            for s in program.blocks[x].term.successors() {
                if s as usize != b && !reach[s as usize] {
                    reach[s as usize] = true;
                    stack.push(s as usize);
                }
            }
        }
        let later: u64 = (0..n).filter(|&x| reach[x]).map(|x| block_weight[x]).sum();
        let mut before = 0;
        for i in 0..block.insts.len() {
            if i > 0 {
                before += weights[b][i - 1];
            }
            if super::hwreg::accesses(block.insts[i].op) {
                break;
            }
            let rest = later + block_weight[b] - before;
            out.push((Cut { block: b, index: i }, total - rest));
        }
    }
    out.sort_by_key(|c| c.1);
    (out, total)
}

/// `pieces - 1` cuts, each dominating the next, whose parts' largest cost is the least, in order, or `None` with too
/// few places to cut. A block keeps at most eight of its places, spread by cost, so the search stays small.
fn choose(idom: &[u32], candidates: &[(Cut, u64)], total: u64, pieces: usize) -> Option<Vec<Cut>> {
    const PER_BLOCK: usize = 8;
    let cuts = pieces.max(2) - 1;
    let mut by_block: crate::hash::FxMap<usize, Vec<(Cut, u64)>> = Default::default();
    for c in candidates.iter().filter(|(_, w)| *w > 0 && *w < total) {
        by_block.entry(c.0.block).or_default().push(*c);
    }
    let mut inside: Vec<(Cut, u64)> = by_block
        .into_values()
        .flat_map(|mut v| {
            v.sort_by_key(|c| c.0.index);
            let n = v.len();
            let keep = n.min(PER_BLOCK);
            (0..keep).map(move |k| v[k * n / keep]).collect::<Vec<_>>()
        })
        .collect();
    inside.sort_by_key(|c| (c.1, c.0.block, c.0.index));
    let n = inside.len();
    let blocks = idom.len();
    let mut dom = vec![false; blocks * blocks];
    for b in 0..blocks {
        let mut a = b;
        loop {
            dom[a * blocks + b] = true;
            if a == 0 || idom[a] as usize >= blocks {
                break;
            }
            a = idom[a] as usize;
        }
    }
    let follows = |a: &(Cut, u64), b: &(Cut, u64)| {
        b.1 > a.1 && if a.0.block == b.0.block { b.0.index > a.0.index } else { dom[a.0.block * blocks + b.0.block] }
    };
    let mut best: Vec<u64> = inside.iter().map(|c| c.1).collect();
    let mut from: Vec<Vec<usize>> = vec![vec![usize::MAX; n]];
    for _ in 1..cuts {
        let mut next = vec![u64::MAX; n];
        let mut back = vec![usize::MAX; n];
        for i in 0..n {
            for j in 0..i {
                if best[j] == u64::MAX || !follows(&inside[j], &inside[i]) {
                    continue;
                }
                let cost = best[j].max(inside[i].1 - inside[j].1);
                if cost < next[i] {
                    (next[i], back[i]) = (cost, j);
                }
            }
        }
        best = next;
        from.push(back);
    }
    let (mut i, _) = (0..n).filter(|&i| best[i] != u64::MAX).map(|i| (i, best[i].max(total - inside[i].1))).min_by_key(|x| x.1)?;
    let mut chain = vec![inside[i].0];
    for back in from.iter().skip(1).rev() {
        i = back[i];
        chain.push(inside[i].0);
    }
    chain.reverse();
    Some(chain)
}

impl Ctx<'_, '_> {
    /// Translates only part `p`'s blocks, with its first block entered from the prologue; the block it ends in
    /// returns there, so it enters none.
    pub(super) fn enter_part(&mut self, p: Part) {
        let n = self.prologue_index();
        for b in 0..p.blocks.len() {
            if !p.blocks[b] || p.start.is_some_and(|c| c.block == b) {
                self.preds[b].clear();
            } else {
                self.preds[b].retain(|&q| q == n || (p.blocks[q] && p.end.is_none_or(|e| e.block != q)));
            }
        }
        if let Some(c) = p.start {
            self.preds[c.block].push(n);
        }
        self.part = Some(p);
    }

    /// Returns from the program, in a part through its one exit block, so its threads all leave at one place.
    pub(super) fn part_return(&mut self) {
        let Some(exit) = self.part.as_ref().map(|p| p.exit) else {
            self.b.ret(None);
            return;
        };
        let exit = exit.unwrap_or_else(|| {
            let (here, e) = (self.b.current(), self.b.new_block());
            self.b.at(e);
            self.b.ret(None);
            self.b.at(here);
            e
        });
        if let Some(p) = self.part.as_mut() {
            p.exit = Some(exit);
        }
        self.b.br(exit);
    }

    /// Ends the prologue of a part after the first in its first block, and the blocks the part doesn't run.
    pub(super) fn leave_part(&mut self) {
        let Some(p) = self.part.as_ref() else { return };
        let (start, blocks) = (p.start, p.blocks.clone());
        if let Some(start) = start {
            self.b.at(self.exit[self.prologue_index()]);
            self.b.br(self.first[start.block]);
        }
        for (b, on) in blocks.into_iter().enumerate() {
            if !on {
                self.b.at(self.first[b]);
                self.b.ret(None);
            }
        }
    }

    /// The scratch UAV, its header, this thread's place, and for a part after the first, the group's LDS back; a
    /// group the scratch doesn't hold ends here.
    pub(super) fn part_prologue(&mut self, host_threads: u32) {
        let Some((restoring, lds_bytes)) = self.part.as_ref().map(|p| (p.start.is_some(), p.lds_bytes)) else { return };
        let scratch = self.split_view(Class::Uav);
        let header = self.cbuffer_handle(HEADER_REGISTER, HEADER_BYTES);
        let ret = self.b.module.ty(Type::Struct(Some("dx.types.CBufRet.i32".into()), vec![self.t.i32; 4]));
        let rows = [0, 1].map(|r| {
            let r = self.i32(r);
            self.op_call("dx.op.cbufferLoadLegacy.i32", 59, ret, &[self.t.handle, self.t.i32], super::RO, &[header, r])
        });
        let [mut x, mut y, cap, first] = [0, 1, 2, 3].map(|i| self.b.extract_value(rows[0], i));
        {
            let arguments = self.split_view(Class::Srv);
            let at = self.i32(0);
            let groups = self.raw_load(arguments, at, None, 3);
            let flag = self.b.extract_value(rows[1], 0);
            let zero = self.i32(0);
            let indirect = self.b.cmp(Pred::INe, flag, zero);
            let gx = self.b.extract_value(groups, 0);
            x = self.b.select(indirect, gx, x);
            let gy = self.b.extract_value(groups, 1);
            y = self.b.select(indirect, gy, y);
        }
        let id = |cx: &mut Self, axis| {
            let axis = cx.i32(axis);
            cx.op_call("dx.op.groupId.i32", 94, cx.t.i32, &[cx.t.i32], RN, &[axis])
        };
        let (gx, gy, gz) = (id(self, 0), id(self, 1), id(self, 2));
        let g = self.b.bin(BinOp::Mul, gz, y);
        let g = self.b.bin(BinOp::Add, g, gy);
        let g = self.b.bin(BinOp::Mul, g, x);
        let g = self.b.bin(BinOp::Add, g, gx);
        let g = self.b.bin(BinOp::Sub, g, first);
        let past = self.b.cmp(Pred::IUge, g, cap);
        let (end, on) = (self.b.new_block(), self.b.new_block());
        self.b.cond_br(past, end, on);
        self.b.at(end);
        self.part_return();
        self.b.at(on);
        let flat = self.op_call("dx.op.flattenedThreadIdInGroup.i32", 96, self.t.i32, &[], RN, &[]);
        let k = self.i32(host_threads.into());
        let t = self.b.bin(BinOp::Mul, g, k);
        let thread = self.b.bin(BinOp::Add, t, flat);
        let threads = self.b.bin(BinOp::Mul, cap, k);
        let per = self.i32(lds_bytes.into());
        let lds = self.b.bin(BinOp::Mul, g, per);
        let registers = self.b.bin(BinOp::Mul, cap, per);
        let at = At { scratch, thread, threads, lds, registers };
        if let Some(p) = self.part.as_mut() {
            p.at = Some(at);
        }
        if restoring {
            let byte = self.dword_byte(at, 0);
            let go = self.raw_load(scratch, byte, None, 1);
            let go = self.b.extract_value(go, 0);
            let zero = self.i32(0);
            let done = self.b.cmp(Pred::IEq, go, zero);
            let (end, on) = (self.b.new_block(), self.b.new_block());
            self.b.cond_br(done, end, on);
            self.b.at(end);
            self.part_return();
            self.b.at(on);
            if lds_bytes > 0 {
                self.copy_lds(false);
                self.group_barrier();
            }
            let n = self.prologue_index();
            self.defs.retain(|&(_, b), _| b != n);
        }
    }

    /// Register `slot` loaded from the scratch at the end of the prologue, as the next dword this part takes.
    pub(super) fn restore(&mut self, slot: Slot) -> Value {
        let Some((at, k)) = self.part.as_mut().and_then(|p| {
            p.restores.push(Hand::Slot(slot));
            Some((p.at?, p.restores.len() - 1))
        }) else {
            return self.i32(0);
        };
        let here = self.b.current();
        self.b.at(self.exit[self.prologue_index()]);
        let byte = self.slot_byte(at, k);
        let v = self.raw_load(at.scratch, byte, None, 1);
        let v = self.b.extract_value(v, 0);
        let v = if slot == SCC {
            let zero = self.i32(0);
            self.b.cmp(Pred::INe, v, zero)
        } else {
            v
        };
        self.b.at(here);
        v
    }

    /// The SGPR offset of the scalar load at `load`: its own in this part, else loaded from the scratch at the end of
    /// the prologue (once), as the next dword this part takes.
    pub(super) fn soffset(&mut self, load: (usize, usize)) -> Value {
        if let Some(&v) = self.soffsets.get(&load) {
            return v;
        }
        let Some((at, k)) = self.part.as_mut().filter(|p| p.start.is_some()).and_then(|p| {
            p.restores.push(Hand::Soffset(load));
            Some((p.at?, p.restores.len() - 1))
        }) else {
            return self.i32(0);
        };
        let here = self.b.current();
        self.b.at(self.exit[self.prologue_index()]);
        let byte = self.slot_byte(at, k);
        let v = self.raw_load(at.scratch, byte, None, 1);
        let v = self.b.extract_value(v, 0);
        self.b.at(here);
        self.soffsets.insert(load, v);
        v
    }

    /// The byte offset of this thread's register `k` in the scratch.
    fn slot_byte(&mut self, at: At, k: usize) -> Value {
        self.dword_byte(at, k + 1)
    }

    /// The byte offset of this thread's handed-on dword `k`: the go-on dword, then the registers.
    fn dword_byte(&mut self, at: At, k: usize) -> Value {
        let k = self.i32(k as i64);
        let i = self.b.bin(BinOp::Mul, k, at.threads);
        let i = self.b.bin(BinOp::Add, i, at.thread);
        let four = self.i32(4);
        let i = self.b.bin(BinOp::Mul, i, four);
        self.b.bin(BinOp::Add, i, at.registers)
    }

    /// An end of the program in a part before the last: the thread is done, so the next part ends it at once.
    pub(super) fn done_in_part(&mut self) {
        let Some(at) = self.part.as_ref().filter(|p| p.end.is_some()).and_then(|p| p.at) else { return };
        let (byte, zero) = (self.dword_byte(at, 0), self.i32(0));
        self.raw_store(at.scratch, byte, zero);
    }

    /// The end of a part: the go-on dword, the registers the next part reads, and the group's LDS, into the scratch.
    pub(super) fn save(&mut self) {
        let Some((saves, at, lds_bytes)) = self.part.as_ref().and_then(|p| Some((p.saves.clone(), p.at?, p.lds_bytes))) else { return };
        let (byte, one) = (self.dword_byte(at, 0), self.i32(1));
        self.raw_store(at.scratch, byte, one);
        for (k, hand) in saves.into_iter().enumerate() {
            let v = match hand {
                Hand::Slot(SCC) => {
                    let v = self.get(SCC);
                    self.b.cast(CastOp::ZExt, v, self.t.i32)
                }
                Hand::Slot(slot) => self.get(slot),
                Hand::Soffset(load) => self.soffset(load),
            };
            let byte = self.slot_byte(at, k);
            self.raw_store(at.scratch, byte, v);
        }
        if lds_bytes > 0 {
            self.group_barrier();
            self.copy_lds(true);
        }
    }

    fn raw_store(&mut self, view: Value, byte: Value, v: Value) {
        let (undef, mask) = (self.b.module.undef(self.t.i32), self.b.module.i8(1));
        let params = [&[self.t.handle][..], &[self.t.i32; 6], &[self.t.i8]].concat();
        self.op_call("dx.op.bufferStore.i32", 69, self.t.void, &params, NU, &[view, byte, undef, v, undef, undef, undef, mask]);
    }

    /// The group's LDS out to the scratch (`out`) or back, all of it by each wave, dword `lane + 32 i` by its lane.
    fn copy_lds(&mut self, out: bool) {
        let Some((at, dwords)) = self.part.as_ref().and_then(|p| Some((p.at?, p.lds_bytes / 4))) else { return };
        let lds = super::lds::array(self);
        let flat = self.op_call("dx.op.waveGetLaneIndex", 111, self.t.i32, &[], super::RO, &[]);
        for i in 0..dwords.div_ceil(32) {
            let off = self.i32(i64::from(i * 32));
            let d = self.b.bin(BinOp::Add, flat, off);
            let n = self.i32(dwords.into());
            let inside = self.b.cmp(Pred::IUlt, d, n);
            let (then, join) = (self.b.new_block(), self.b.new_block());
            self.b.cond_br(inside, then, join);
            self.b.at(then);
            let zero = self.i32(0);
            let ptr = self.b.gep(lds, vec![zero, d]);
            let four = self.i32(4);
            let byte = self.b.bin(BinOp::Mul, d, four);
            let byte = self.b.bin(BinOp::Add, byte, at.lds);
            if out {
                let v = self.b.load(ptr, 4);
                self.raw_store(at.scratch, byte, v);
            } else {
                let v = self.raw_load(at.scratch, byte, None, 1);
                let v = self.b.extract_value(v, 0);
                self.b.store(ptr, v, 4);
            }
            self.b.br(join);
            self.b.at(join);
        }
    }

    /// The scratch UAV (`u0`) or an indirect dispatch's arguments (`t0`), raw buffers in [`SPLIT_SPACE`].
    fn split_view(&mut self, class: Class) -> Value {
        let m = &mut *self.b.module;
        let bind_ty = m.ty(Type::Struct(Some("dx.types.ResBind".into()), vec![self.t.i32, self.t.i32, self.t.i32, self.t.i8]));
        let props_ty = m.ty(Type::Struct(Some("dx.types.ResourceProperties".into()), vec![self.t.i32, self.t.i32]));
        let int = |m: &mut Module, ty, v| m.constant(Const::Int(ty, v));
        let space = int(m, self.t.i32, SPLIT_SPACE.into());
        let bind = vec![int(m, self.t.i32, 0), int(m, self.t.i32, 0), space, int(m, self.t.i8, class as i64)];
        let bind = Value::Const(m.constant(Const::Aggregate(bind_ty, bind)));
        let uav = if class == Class::Uav { 1 << 12 } else { 0 };
        let props = vec![int(m, self.t.i32, i64::from(crate::dxil::entry::shape::RAW_BUFFER) | uav), int(m, self.t.i32, 0)];
        let props = Value::Const(m.constant(Const::Aggregate(props_ty, props)));
        let (index, no) = (self.i32(0), self.b.module.i1(false));
        let h =
            self.op_call("dx.op.createHandleFromBinding", 217, self.t.handle, &[bind_ty, self.t.i32, self.t.i1], RN, &[bind, index, no]);
        self.op_call("dx.op.annotateHandle", 216, self.t.handle, &[self.t.handle, props_ty], RN, &[h, props])
    }
}
