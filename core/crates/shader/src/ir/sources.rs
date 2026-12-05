//! Where a register's value comes from at an instruction: the one instruction whose write reaches it on every path
//! from the entry, the program's start (a user SGPR or a system value the hardware loaded), or several, and each of the
//! several. The translator uses it to trace a descriptor's SGPRs back to the loads that read them; the census counts
//! what it finds.

use std::cell::RefCell;
use std::collections::HashMap;

use super::effects::{Reg, effects, writes_indexed};
use super::{BlockId, Program};

/// The definition of a register that reaches an instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Nothing writes it before: its value is the one the program started with.
    Entry,
    /// Instruction `index` of block `block`.
    At(BlockId, usize),
    /// Different paths bring different definitions (or the start on some and a write on others).
    Many,
}

/// Where register values come from in one program, worked out once: each register's writes in each block, and for
/// each register asked about, the definition reaching each block's start, and the definitions where several do.
pub struct Sources<'p> {
    pub program: &'p Program,
    /// Per block, the instructions that write each register, in order.
    writes: Vec<HashMap<Reg, Vec<usize>>>,
    /// Per block, the instructions that write by an index, in order, with whether they write SGPRs and VGPRs.
    indexed: Vec<Vec<(usize, bool, bool)>>,
    reaching: RefCell<HashMap<Reg, Vec<Option<Source>>>>,
    definitions: RefCell<HashMap<Reg, Vec<Definitions>>>,
    parts: RefCell<HashMap<(Reg, u8), Vec<Definitions>>>,
}

/// The most definitions [`Sources::definitions`] lists for one register at one place; past it, none.
pub const MAX_DEFINITIONS: usize = 16;

/// The definitions reaching a block's start: not yet known, some, or more than [`MAX_DEFINITIONS`].
#[derive(Clone, Debug, PartialEq, Eq)]
enum Definitions {
    Unreached,
    Some(Vec<Source>),
    Past,
}

impl Definitions {
    /// Adds `other`'s definitions.
    fn join(&mut self, other: &Definitions) {
        match (&mut *self, other) {
            (_, Definitions::Unreached) | (Definitions::Past, _) => {}
            (_, Definitions::Past) => *self = Definitions::Past,
            (Definitions::Unreached, Definitions::Some(o)) => *self = Definitions::Some(o.clone()),
            (Definitions::Some(v), Definitions::Some(o)) => {
                for &x in o {
                    if !v.contains(&x) {
                        v.push(x);
                    }
                }
                if v.len() > MAX_DEFINITIONS {
                    *self = Definitions::Past;
                }
            }
        }
    }
}

impl<'p> Sources<'p> {
    pub fn new(program: &'p Program) -> Self {
        let mut writes = Vec::with_capacity(program.blocks.len());
        let mut indexed = Vec::with_capacity(program.blocks.len());
        for b in &program.blocks {
            let mut by_reg: HashMap<Reg, Vec<usize>> = HashMap::new();
            let mut by_index = Vec::new();
            for (i, inst) in b.insts.iter().enumerate() {
                let regs = effects(inst, program.wave).writes;
                if writes_indexed(inst.op) {
                    let file = |f: fn(&Reg) -> bool| regs.iter().any(f);
                    by_index.push((i, file(|r| matches!(r, Reg::S(_))), file(|r| matches!(r, Reg::V(_)))));
                }
                for r in regs {
                    let at = by_reg.entry(r).or_default();
                    if at.last() != Some(&i) {
                        at.push(i);
                    }
                }
            }
            writes.push(by_reg);
            indexed.push(by_index);
        }
        Sources {
            program,
            writes,
            indexed,
            reaching: RefCell::new(HashMap::new()),
            definitions: RefCell::new(HashMap::new()),
            parts: RefCell::new(HashMap::new()),
        }
    }

    /// The definition of `reg` that reaches instruction `index` of block `block` (before it runs).
    pub fn source(&self, block: BlockId, index: usize, reg: Reg) -> Source {
        if let Some(i) = self.last_write(block, index, reg) {
            return Source::At(block, i);
        }
        let mut reaching = self.reaching.borrow_mut();
        let start = reaching.entry(reg).or_insert_with(|| self.reaching(reg));
        start[block as usize].unwrap_or(Source::Entry)
    }

    /// Every definition of `reg` that reaches instruction `index` of block `block` on some path: the instructions whose
    /// writes reach it, and [`Source::Entry`] where a path from the program's start writes nothing; each once, never
    /// [`Source::Many`]. `None` past [`MAX_DEFINITIONS`] of them.
    pub fn definitions(&self, block: BlockId, index: usize, reg: Reg) -> Option<Vec<Source>> {
        let one = self.source(block, index, reg);
        if one != Source::Many {
            return Some(vec![one]);
        }
        let mut cache = self.definitions.borrow_mut();
        let start = cache.entry(reg).or_insert_with(|| self.reaching_definitions(reg, &|_, _| true));
        match &start[block as usize] {
            Definitions::Some(v) => Some(v.clone()),
            Definitions::Unreached | Definitions::Past => None,
        }
    }

    /// [`Sources::definitions`] of part `part` of `reg` (a lane of a VGPR, say), which only the writes of `reg` that
    /// `writes` says yes to change: the others leave it as it was. Each part is worked out once, so a part is always
    /// asked about with the same `writes`.
    pub fn part_definitions(
        &self,
        block: BlockId,
        index: usize,
        reg: Reg,
        part: u8,
        writes: impl Fn(BlockId, usize) -> bool,
    ) -> Option<Vec<Source>> {
        if let Some(i) = self.last_write_where(block, index, reg, &writes) {
            return Some(vec![Source::At(block, i)]);
        }
        if !self.parts.borrow().contains_key(&(reg, part)) {
            let start = self.reaching_definitions(reg, &writes);
            self.parts.borrow_mut().insert((reg, part), start);
        }
        match &self.parts.borrow()[&(reg, part)][block as usize] {
            Definitions::Some(v) => Some(v.clone()),
            Definitions::Unreached | Definitions::Past => None,
        }
    }

    /// The last of block `block`'s first `end` instructions that writes `reg`.
    fn last_write(&self, block: BlockId, end: usize, reg: Reg) -> Option<usize> {
        self.last_write_where(block, end, reg, &|_, _| true)
    }

    /// The last of block `block`'s first `end` instructions that writes `reg` by an index, or writes it and `writes`
    /// says yes to.
    fn last_write_where(&self, block: BlockId, end: usize, reg: Reg, writes: &dyn Fn(BlockId, usize) -> bool) -> Option<usize> {
        let own = self.writes[block as usize]
            .get(&reg)
            .and_then(|v| v[..v.partition_point(|&i| i < end)].iter().rev().copied().find(|&i| writes(block, i)));
        let indexed = &self.indexed[block as usize];
        let file = |&(_, s, v): &(usize, bool, bool)| match reg {
            Reg::S(_) => s,
            Reg::V(_) => v,
            _ => false,
        };
        let by_index = indexed[..indexed.partition_point(|&(i, ..)| i < end)].iter().rev().find(|w| file(w)).map(|w| w.0);
        own.max(by_index)
    }

    /// The definition reaching each block's start, by forward dataflow to a fixed point: `None` until a path reaches it.
    fn reaching(&self, reg: Reg) -> Vec<Option<Source>> {
        let program = self.program;
        let n = program.blocks.len();
        let out_own: Vec<Option<Source>> = (0..n)
            .map(|b| self.last_write(b as BlockId, program.blocks[b].insts.len(), reg).map(|i| Source::At(b as BlockId, i)))
            .collect();
        let mut start: Vec<Option<Source>> = vec![None; n];
        start[0] = Some(Source::Entry);
        let merge = |a: Option<Source>, b: Option<Source>| match (a, b) {
            (None, x) | (x, None) => x,
            (Some(x), Some(y)) if x == y => Some(x),
            _ => Some(Source::Many),
        };
        let rpo = program.rpo();
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &rpo {
                let block = &program.blocks[b as usize];
                let mut s = if b == 0 { Some(Source::Entry) } else { None };
                for &p in &block.preds {
                    s = merge(s, out_own[p as usize].or(start[p as usize]));
                }
                if s != start[b as usize] {
                    start[b as usize] = s;
                    changed = true;
                }
            }
        }
        start
    }

    /// The definitions reaching each block's start, by the same dataflow as [`Sources::reaching`] with sets for its
    /// values, each capped at [`MAX_DEFINITIONS`]; only the writes `writes` says yes to define.
    fn reaching_definitions(&self, reg: Reg, writes: &dyn Fn(BlockId, usize) -> bool) -> Vec<Definitions> {
        let program = self.program;
        let n = program.blocks.len();
        let out_own: Vec<Option<Definitions>> = (0..n)
            .map(|b| {
                let last = self.last_write_where(b as BlockId, program.blocks[b].insts.len(), reg, writes);
                last.map(|i| Definitions::Some(vec![Source::At(b as BlockId, i)]))
            })
            .collect();
        let mut start = vec![Definitions::Unreached; n];
        let rpo = program.rpo();
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &rpo {
                let mut s = if b == 0 { Definitions::Some(vec![Source::Entry]) } else { Definitions::Unreached };
                for &p in &program.blocks[b as usize].preds {
                    s.join(out_own[p as usize].as_ref().unwrap_or(&start[p as usize]));
                }
                if s != start[b as usize] {
                    start[b as usize] = s;
                    changed = true;
                }
            }
        }
        start
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::{HwStage, Wave};
    use crate::isa::{Fields, Operand};
    use crate::testing::{Asm, op};

    fn program(code: &[u32]) -> Program {
        Program::build(code, HwStage::Cs, Wave::W32).unwrap()
    }

    #[test]
    fn a_write_on_every_path_reaches_and_two_writes_are_many() {
        use Operand::*;
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(4), Literal(1));
        let skip = a.label();
        a.sopc("s_cmp_eq_u32", Sgpr(0), Int(0));
        a.branch("s_cbranch_scc1", skip);
        a.sop1("s_mov_b32", Sgpr(5), Literal(2));
        a.place(skip);
        a.sop1("s_mov_b32", Sgpr(6), Sgpr(4));
        let p = program(&a.finish());
        let last = p.blocks.len() as BlockId - 1;
        assert_eq!(Sources::new(&p).source(last, 0, Reg::S(4)), Source::At(0, 0));
        assert_eq!(Sources::new(&p).source(last, 0, Reg::S(5)), Source::Many);
        assert_eq!(Sources::new(&p).source(last, 0, Reg::S(0)), Source::Entry);
        assert_eq!(Sources::new(&p).source(0, 0, Reg::S(4)), Source::Entry);
        let s = Sources::new(&p);
        assert_eq!(s.definitions(last, 0, Reg::S(5)), Some(vec![Source::Entry, Source::At(1, 0)]));
        assert_eq!(s.definitions(last, 0, Reg::S(4)), Some(vec![Source::At(0, 0)]));
        assert_eq!(s.definitions(last, 0, Reg::S(0)), Some(vec![Source::Entry]));
    }

    #[test]
    fn definitions_past_the_cap_are_none() {
        use Operand::*;
        let diamonds = |n: usize| {
            let mut a = Asm::new();
            for k in 0..n {
                let skip = a.label();
                a.sopc("s_cmp_eq_u32", Sgpr(0), Literal(k as u32));
                a.branch("s_cbranch_scc1", skip);
                a.sop1("s_mov_b32", Sgpr(4), Literal(k as u32));
                a.place(skip);
            }
            a.sop1("s_mov_b32", Sgpr(6), Sgpr(4));
            program(&a.finish())
        };
        let p = diamonds(MAX_DEFINITIONS - 1);
        let last = p.blocks.len() as BlockId - 1;
        assert_eq!(Sources::new(&p).definitions(last, 0, Reg::S(4)).map(|d| d.len()), Some(MAX_DEFINITIONS));
        let p = diamonds(MAX_DEFINITIONS);
        let last = p.blocks.len() as BlockId - 1;
        assert_eq!(Sources::new(&p).definitions(last, 0, Reg::S(4)), None);
    }

    #[test]
    fn an_indexed_write_may_be_any_register_of_its_file_and_an_indexed_read_writes_its_destination() {
        use Operand::*;
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(8), Literal(1));
        a.sop1("s_movreld_b32", Sgpr(0), Int(0));
        a.sop1("s_mov_b32", Sgpr(9), Sgpr(8));
        let p = program(&a.finish());
        assert_eq!(Sources::new(&p).source(0, 2, Reg::S(8)), Source::At(0, 1));
        assert_eq!(Sources::new(&p).source(0, 2, Reg::V(8)), Source::Entry);
        let mut a = Asm::new();
        a.sop1("s_movrels_b32", Sgpr(10), Sgpr(0));
        a.sop1("s_mov_b32", Sgpr(9), Sgpr(4));
        let p = program(&a.finish());
        assert_eq!(Sources::new(&p).source(0, 1, Reg::S(4)), Source::Entry, "an indexed read writes only its destination");
        assert_eq!(Sources::new(&p).source(0, 1, Reg::S(10)), Source::At(0, 0));
    }

    #[test]
    fn a_loop_that_writes_the_register_makes_it_many_at_its_head() {
        use Operand::*;
        let mut a = Asm::new();
        let head = a.label();
        a.place(head);
        a.sop1("s_mov_b32", Sgpr(9), Sgpr(4));
        a.sop2("s_add_u32", Sgpr(4), Sgpr(4), Int(1));
        a.sopc("s_cmp_lt_u32", Sgpr(4), Int(8));
        a.branch("s_cbranch_scc1", head);
        a.inst(op("s_nop"), Fields::Sopp { simm16: 0 });
        let p = program(&a.finish());
        assert_eq!(Sources::new(&p).source(0, 0, Reg::S(4)), Source::Many);
        assert_eq!(Sources::new(&p).source(0, 2, Reg::S(4)), Source::At(0, 1));
        assert_eq!(Sources::new(&p).source(0, 0, Reg::S(0)), Source::Entry);
        let s = Sources::new(&p);
        assert_eq!(s.definitions(0, 0, Reg::S(4)), Some(vec![Source::Entry, Source::At(0, 1)]));
    }
}
