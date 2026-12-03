//! Where a register's value comes from at an instruction: the one instruction whose write reaches it on every path
//! from the entry, the program's start (a user SGPR or a system value the hardware loaded), or several. The translator
//! uses it to trace a descriptor's SGPRs back to the load that read them; the census counts what it finds.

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

/// The definition of `reg` that reaches instruction `index` of block `block` (before it runs).
pub fn source(program: &Program, block: BlockId, index: usize, reg: Reg) -> Source {
    let insts = &program.blocks[block as usize].insts;
    if let Some(i) = last_write(program, &insts[..index], reg) {
        return Source::At(block, i);
    }
    reaching(program, reg)[block as usize].unwrap_or(Source::Entry)
}

fn last_write(program: &Program, insts: &[crate::isa::Inst], reg: Reg) -> Option<usize> {
    insts.iter().rposition(|i| {
        let e = effects(i, program.wave);
        e.writes.contains(&reg) || (writes_indexed(i.op) && e.writes.iter().any(|&w| same_file(w, reg)))
    })
}

/// Whether an indexed write to `w` may land on `reg`: anywhere in the same register file.
fn same_file(w: Reg, reg: Reg) -> bool {
    matches!((w, reg), (Reg::S(_), Reg::S(_)) | (Reg::V(_), Reg::V(_)))
}

/// The definition reaching each block's start, by forward dataflow to a fixed point: `None` until a path reaches it.
fn reaching(program: &Program, reg: Reg) -> Vec<Option<Source>> {
    let n = program.blocks.len();
    let out_own: Vec<Option<Source>> =
        (0..n).map(|b| last_write(program, &program.blocks[b].insts, reg).map(|i| Source::At(b as BlockId, i))).collect();
    let mut start: Vec<Option<Source>> = vec![None; n];
    start[0] = Some(Source::Entry);
    let merge = |a: Option<Source>, b: Option<Source>| match (a, b) {
        (None, x) | (x, None) => x,
        (Some(x), Some(y)) if x == y => Some(x),
        _ => Some(Source::Many),
    };
    let mut changed = true;
    while changed {
        changed = false;
        for b in program.rpo() {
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
        assert_eq!(source(&p, last, 0, Reg::S(4)), Source::At(0, 0));
        assert_eq!(source(&p, last, 0, Reg::S(5)), Source::Many);
        assert_eq!(source(&p, last, 0, Reg::S(0)), Source::Entry);
        assert_eq!(source(&p, 0, 0, Reg::S(4)), Source::Entry);
    }

    #[test]
    fn an_indexed_write_may_be_any_register_of_its_file_and_an_indexed_read_writes_its_destination() {
        use Operand::*;
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(8), Literal(1));
        a.sop1("s_movreld_b32", Sgpr(0), Int(0));
        a.sop1("s_mov_b32", Sgpr(9), Sgpr(8));
        let p = program(&a.finish());
        assert_eq!(source(&p, 0, 2, Reg::S(8)), Source::At(0, 1));
        assert_eq!(source(&p, 0, 2, Reg::V(8)), Source::Entry);
        let mut a = Asm::new();
        a.sop1("s_movrels_b32", Sgpr(10), Sgpr(0));
        a.sop1("s_mov_b32", Sgpr(9), Sgpr(4));
        let p = program(&a.finish());
        assert_eq!(source(&p, 0, 1, Reg::S(4)), Source::Entry, "an indexed read writes only its destination");
        assert_eq!(source(&p, 0, 1, Reg::S(10)), Source::At(0, 0));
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
        assert_eq!(source(&p, 0, 0, Reg::S(4)), Source::Many);
        assert_eq!(source(&p, 0, 2, Reg::S(4)), Source::At(0, 1));
        assert_eq!(source(&p, 0, 0, Reg::S(0)), Source::Entry);
    }
}
