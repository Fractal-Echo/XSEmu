//! Basic blocks from a native program. Decoding follows control flow from the entry, so bytes after an unconditional
//! end (padding, `s_code_end`, data) are never decoded. Indirect jumps and calls are refused: their targets aren't known
//! from the code. The one exception is a vertex program's `s_swappc_b64 s[4:5], s[4:5]`: the call to the fetch
//! subroutine the driver builds from the input layout and hands it in s[4:5], which returns to the next instruction (the translation does its work itself,
//! `translate::fetch`).

use std::collections::{BTreeMap, BTreeSet};

use crate::container::{HwStage, Wave};
use crate::isa::{DecodeError, Fields, Inst, Op, Operand, decode};

/// Why a program can't be put into blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CfgError {
    /// An instruction that doesn't decode, at a dword offset.
    Decode(u32, DecodeError),
    /// A branch to a dword outside the program, or into the middle of an instruction.
    BadTarget(u32),
    /// Control runs off the end of the code.
    FallsOff,
    /// A jump or call whose target is in a register.
    Indirect(Op),
    /// A loop with more than one entry.
    Irreducible,
    /// Control flow the IR doesn't model yet (the subvector loops, which branch and switch EXEC halves).
    Unmodelled(Op),
}

impl std::fmt::Display for CfgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CfgError::Decode(at, e) => write!(f, "dword {at:#x}: {e}"),
            CfgError::BadTarget(at) => write!(f, "a branch to dword {at:#x}, which isn't an instruction"),
            CfgError::FallsOff => f.write_str("control runs off the end of the code"),
            CfgError::Indirect(op) => write!(f, "{} jumps to a register", op.name()),
            CfgError::Irreducible => f.write_str("a loop with more than one entry"),
            CfgError::Unmodelled(op) => write!(f, "{} isn't modelled yet", op.name()),
        }
    }
}

pub type BlockId = u32;

/// What a scalar branch tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cond {
    Scc0,
    Scc1,
    Vccz,
    Vccnz,
    Execz,
    Execnz,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Term {
    /// Falls through or branches unconditionally.
    Jump(BlockId),
    /// To `taken` when `cond` holds, else to `next`.
    Branch { cond: Cond, taken: BlockId, next: BlockId },
    /// The wave ends.
    End,
}

impl Term {
    pub fn successors(&self) -> impl Iterator<Item = BlockId> {
        let (a, b) = match *self {
            Term::Jump(t) => (Some(t), None),
            Term::Branch { taken, next, .. } => (Some(taken), Some(next)),
            Term::End => (None, None),
        };
        a.into_iter().chain(b)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// Dword offset of the first instruction.
    pub at: u32,
    /// The instructions, the terminating branch included (it's still an instruction the emitter may look at).
    pub insts: Vec<Inst>,
    pub term: Term,
    pub preds: Vec<BlockId>,
}

/// A native program in blocks. Block 0 is the entry; blocks are in address order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub stage: HwStage,
    pub wave: Wave,
    pub blocks: Vec<Block>,
}

impl Program {
    pub fn build(code: &[u32], stage: HwStage, wave: Wave) -> Result<Program, CfgError> {
        let insts = discover(code, stage)?;
        let mut starts: BTreeSet<u32> = BTreeSet::from([0]);
        for (&at, inst) in &insts {
            let next = at + u32::from(inst.words);
            match flow(inst, at, stage)? {
                Flow::Next => {}
                Flow::End => {
                    starts.insert(next);
                }
                Flow::Jump(t) => {
                    starts.insert(t);
                    starts.insert(next);
                }
                Flow::Branch(_, t) => {
                    starts.insert(t);
                    starts.insert(next);
                }
            }
        }
        starts.retain(|s| insts.contains_key(s));
        let index: BTreeMap<u32, BlockId> = starts.iter().enumerate().map(|(i, &s)| (s, i as BlockId)).collect();
        let id = |at: u32| index.get(&at).copied().ok_or(CfgError::BadTarget(at));
        let mut blocks = Vec::with_capacity(index.len());
        for &start in &starts {
            let mut at = start;
            let mut body = Vec::new();
            let term = loop {
                let inst = insts.get(&at).ok_or(CfgError::FallsOff)?.clone();
                let next = at + u32::from(inst.words);
                let f = flow(&inst, at, stage)?;
                body.push(inst);
                match f {
                    Flow::End => break Term::End,
                    Flow::Jump(t) => break Term::Jump(id(t)?),
                    Flow::Branch(cond, t) => break Term::Branch { cond, taken: id(t)?, next: id(next)? },
                    Flow::Next if index.contains_key(&next) => break Term::Jump(id(next)?),
                    Flow::Next => at = next,
                }
            };
            blocks.push(Block { at: start, insts: body, term, preds: Vec::new() });
        }
        for b in 0..blocks.len() {
            let succ: Vec<BlockId> = blocks[b].term.successors().collect();
            for s in succ {
                blocks[s as usize].preds.push(b as BlockId);
            }
        }
        let program = Program { stage, wave, blocks };
        program.check_reducible()?;
        Ok(program)
    }

    /// Blocks in reverse post-order from the entry.
    pub fn rpo(&self) -> Vec<BlockId> {
        let mut seen = vec![false; self.blocks.len()];
        let mut post = Vec::with_capacity(self.blocks.len());
        let mut stack: Vec<(BlockId, Vec<BlockId>)> = vec![(0, self.blocks[0].term.successors().collect())];
        seen[0] = true;
        while let Some((b, succ)) = stack.last_mut() {
            if let Some(s) = succ.pop() {
                if !seen[s as usize] {
                    seen[s as usize] = true;
                    let next = self.blocks[s as usize].term.successors().collect();
                    stack.push((s, next));
                }
            } else {
                post.push(*b);
                stack.pop();
            }
        }
        post.reverse();
        post
    }

    /// Immediate dominators by block (the entry's is itself), with the Cooper-Harvey-Kennedy iteration.
    pub fn idom(&self) -> Vec<BlockId> {
        let rpo = self.rpo();
        let mut order = vec![u32::MAX; self.blocks.len()];
        for (i, &b) in rpo.iter().enumerate() {
            order[b as usize] = i as u32;
        }
        let mut idom = vec![u32::MAX; self.blocks.len()];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &rpo[1..] {
                let mut new = u32::MAX;
                for &p in &self.blocks[b as usize].preds {
                    if idom[p as usize] == u32::MAX {
                        continue;
                    }
                    new = if new == u32::MAX { p } else { intersect(&idom, &order, p, new) };
                }
                if idom[b as usize] != new {
                    idom[b as usize] = new;
                    changed = true;
                }
            }
        }
        idom
    }

    pub fn dominates(idom: &[BlockId], a: BlockId, mut b: BlockId) -> bool {
        loop {
            if a == b {
                return true;
            }
            if b == 0 || idom[b as usize] == u32::MAX {
                return false;
            }
            b = idom[b as usize];
        }
    }

    /// Every edge back in reverse post-order must go to a block that dominates its source (a natural loop's header).
    fn check_reducible(&self) -> Result<(), CfgError> {
        let rpo = self.rpo();
        let mut order = vec![u32::MAX; self.blocks.len()];
        for (i, &b) in rpo.iter().enumerate() {
            order[b as usize] = i as u32;
        }
        let idom = self.idom();
        for &b in &rpo {
            for s in self.blocks[b as usize].term.successors() {
                if order[s as usize] <= order[b as usize] && !Self::dominates(&idom, s, b) {
                    return Err(CfgError::Irreducible);
                }
            }
        }
        Ok(())
    }

    /// The headers of natural loops, with the blocks of each loop's back edges.
    pub fn loops(&self) -> BTreeMap<BlockId, Vec<BlockId>> {
        let idom = self.idom();
        let mut loops: BTreeMap<BlockId, Vec<BlockId>> = BTreeMap::new();
        for (b, block) in self.blocks.iter().enumerate() {
            for s in block.term.successors() {
                if Self::dominates(&idom, s, b as BlockId) {
                    loops.entry(s).or_default().push(b as BlockId);
                }
            }
        }
        loops
    }

    pub fn instructions(&self) -> impl Iterator<Item = &Inst> {
        self.blocks.iter().flat_map(|b| &b.insts)
    }
}

fn intersect(idom: &[u32], order: &[u32], mut a: u32, mut b: u32) -> u32 {
    while a != b {
        while order[a as usize] > order[b as usize] {
            a = idom[a as usize];
        }
        while order[b as usize] > order[a as usize] {
            b = idom[b as usize];
        }
    }
    a
}

enum Flow {
    Next,
    End,
    Jump(u32),
    Branch(Cond, u32),
}

/// What an instruction does to control, with branch targets as dword offsets.
fn flow(inst: &Inst, at: u32, stage: HwStage) -> Result<Flow, CfgError> {
    use Op::*;
    let target = || {
        let Fields::Sopp { simm16 } = inst.fields else { unreachable!("branches are SOPP") };
        let t = i64::from(at) + 1 + i64::from(simm16 as i16);
        u32::try_from(t).map_err(|_| CfgError::BadTarget(at))
    };
    Ok(match inst.op {
        SEndpgm | SEndpgmSaved | SEndpgmOrderedPsDone => Flow::End,
        SBranch => Flow::Jump(target()?),
        SCbranchScc0 => Flow::Branch(Cond::Scc0, target()?),
        SCbranchScc1 => Flow::Branch(Cond::Scc1, target()?),
        SCbranchVccz => Flow::Branch(Cond::Vccz, target()?),
        SCbranchVccnz => Flow::Branch(Cond::Vccnz, target()?),
        SCbranchExecz => Flow::Branch(Cond::Execz, target()?),
        SCbranchExecnz => Flow::Branch(Cond::Execnz, target()?),
        SSwappcB64 if stage == HwStage::Vs && inst.fields == Fields::Sop1 { sdst: Operand::Sgpr(4), src0: Operand::Sgpr(4) } => Flow::Next,
        SSetpcB64 | SSwappcB64 | SCallB64 | SRfeB64 => return Err(CfgError::Indirect(inst.op)),
        SSubvectorLoopBegin | SSubvectorLoopEnd => return Err(CfgError::Unmodelled(inst.op)),
        _ => Flow::Next,
    })
}

/// Decodes every instruction control can reach from dword 0.
fn discover(code: &[u32], stage: HwStage) -> Result<BTreeMap<u32, Inst>, CfgError> {
    let mut insts = BTreeMap::new();
    let mut work = vec![0u32];
    while let Some(mut at) = work.pop() {
        loop {
            if insts.contains_key(&at) {
                break;
            }
            if at as usize >= code.len() {
                return Err(CfgError::FallsOff);
            }
            let inst = decode(code, at as usize).map_err(|e| CfgError::Decode(at, e))?;
            let next = at + u32::from(inst.words);
            let f = flow(&inst, at, stage)?;
            insts.insert(at, inst);
            match f {
                Flow::Next => at = next,
                Flow::End => break,
                Flow::Jump(t) => {
                    work.push(t);
                    break;
                }
                Flow::Branch(_, t) => {
                    work.push(t);
                    at = next;
                }
            }
        }
    }
    // A target inside another instruction's words.
    let mut end = 0;
    for (&at, inst) in &insts {
        if at < end {
            return Err(CfgError::BadTarget(at));
        }
        end = at + u32::from(inst.words);
    }
    Ok(insts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isa::Fields;

    fn sopp(op: Op, simm16: i16) -> Vec<u32> {
        Inst { op, words: 1, fields: Fields::Sopp { simm16: simm16 as u16 } }.encode()
    }

    fn nop() -> Vec<u32> {
        sopp(Op::SNop, 0)
    }

    fn build(parts: &[Vec<u32>]) -> Result<Program, CfgError> {
        Program::build(&parts.concat(), HwStage::Cs, Wave::W64)
    }

    #[test]
    fn straight_code_is_one_block_and_padding_is_never_decoded() {
        let p = build(&[nop(), nop(), sopp(Op::SEndpgm, 0), vec![0xC000_0000, 0xFFFF_FFFF]]).unwrap();
        assert_eq!(p.blocks.len(), 1);
        assert_eq!(p.blocks[0].insts.len(), 3);
        assert_eq!(p.blocks[0].term, Term::End);
    }

    #[test]
    fn an_if_and_a_loop_make_their_blocks() {
        // 0: cbranch_execz +2 -> 3; 1: nop; 2: nop; 3: nop; 4: cbranch_scc1 -2 -> 3; 5: endpgm
        let p = build(&[sopp(Op::SCbranchExecz, 2), nop(), nop(), nop(), sopp(Op::SCbranchScc1, -2), sopp(Op::SEndpgm, 0)]).unwrap();
        let ats: Vec<u32> = p.blocks.iter().map(|b| b.at).collect();
        assert_eq!(ats, [0, 1, 3, 5]);
        assert_eq!(p.blocks[0].term, Term::Branch { cond: Cond::Execz, taken: 2, next: 1 });
        assert_eq!(p.blocks[1].term, Term::Jump(2));
        assert_eq!(p.blocks[2].term, Term::Branch { cond: Cond::Scc1, taken: 2, next: 3 });
        assert_eq!(p.blocks[2].preds, [0, 1, 2]);
        assert_eq!(p.rpo(), [0, 1, 2, 3]);
        assert_eq!(p.idom(), [0, 0, 0, 2]);
        assert_eq!(p.loops().get(&2), Some(&vec![2]));
    }

    #[test]
    fn bad_programs_are_refused_with_their_reason() {
        assert_eq!(build(&[nop()]).unwrap_err(), CfgError::FallsOff);
        assert_eq!(build(&[sopp(Op::SBranch, 5), sopp(Op::SEndpgm, 0)]).unwrap_err(), CfgError::FallsOff);
        assert_eq!(build(&[sopp(Op::SBranch, -3)]).unwrap_err(), CfgError::BadTarget(0));
        assert_eq!(build(&[vec![0xC000_0000]]).unwrap_err(), CfgError::Decode(0, DecodeError::Encoding(0x30)));
        let setpc = Inst {
            op: Op::SSetpcB64,
            words: 1,
            fields: Fields::Sop1 { sdst: crate::isa::Operand::Sgpr(0), src0: crate::isa::Operand::Sgpr(2) },
        };
        assert_eq!(build(&[setpc.encode()]).unwrap_err(), CfgError::Indirect(Op::SSetpcB64));
        let swappc = Inst {
            op: Op::SSwappcB64,
            words: 1,
            fields: Fields::Sop1 { sdst: crate::isa::Operand::Sgpr(4), src0: crate::isa::Operand::Sgpr(4) },
        };
        assert_eq!(build(&[swappc.encode(), sopp(Op::SEndpgm, 0)]).unwrap_err(), CfgError::Indirect(Op::SSwappcB64));
        let fetch = Program::build(&[swappc.encode(), sopp(Op::SEndpgm, 0)].concat(), HwStage::Vs, Wave::W64).unwrap();
        assert_eq!((fetch.blocks.len(), fetch.blocks[0].insts.len()), (1, 2), "a vertex program's fetch call returns");
        let subvector = Inst {
            op: Op::SSubvectorLoopBegin,
            words: 1,
            fields: Fields::Sopk { sdst: crate::isa::Operand::Sgpr(0), simm16: 1, imm32: None },
        };
        let p = build(&[subvector.encode(), sopp(Op::SEndpgm, 0)]);
        assert_eq!(p.unwrap_err(), CfgError::Unmodelled(Op::SSubvectorLoopBegin));
        // A branch into the literal of a two-word instruction.
        let lit = decode(&[0x7E00_02FF, 0x3F80_0000], 0).unwrap().encode();
        assert_eq!(build(&[sopp(Op::SCbranchScc0, 1), lit, sopp(Op::SEndpgm, 0)]).unwrap_err(), CfgError::BadTarget(2));
    }

    #[test]
    fn a_loop_entered_twice_is_irreducible() {
        // 0: cbranch_scc0 +2 -> 3; 1: nop (A); 2: nop; 3: nop (B); 4: cbranch_scc1 -4 -> 1; 5: endpgm
        // A (1-2) and B (3-4) form a cycle entered at A from 0 and at B from 0.
        let p = build(&[sopp(Op::SCbranchScc0, 2), nop(), nop(), nop(), sopp(Op::SCbranchScc1, -4), sopp(Op::SEndpgm, 0)]);
        assert_eq!(p.unwrap_err(), CfgError::Irreducible);
    }
}
