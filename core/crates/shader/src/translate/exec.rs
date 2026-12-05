//! Where EXEC is whole: the program's launch mask (a compute or mesh group's threads in their wave, a pixel wave's
//! pixels that aren't helpers, a vertex wave's vertices: what the prologue sets EXEC to) or every lane of the wave. A
//! forward dataflow over the console's blocks, run before lowering. A vector write where EXEC is whole writes its
//! value without a select on EXEC ([`super::Ctx::vdst`]).
//!
//! A lane mask is known as the launch mask, every lane, some of the launch lanes, or not known, for EXEC and for each
//! whole mask saved in SGPRs (a pair in a wave64 program). `s_mov`, `s_and`, `s_or`, `s_andn2` and the `saveexec` and
//! `wrexec` forms carry it through; a compare writing EXEC keeps it within the launch lanes where it was; any other
//! write of EXEC, or of an SGPR holding a saved mask, makes that one not known. Paths join at each block's start.
//!
//! Where EXEC is the launch mask, a direct write also writes the host lanes outside it: in a compute or mesh group
//! whose last wave is partial, its threads past the group's end, and a pixel wave's helpers. It is taken only where
//! nothing sees them ([`Facts::quiet`]): the program has no such lanes, or EXEC never holds any of them and nothing
//! reads another lane whatever EXEC holds (`v_readlane`, `v_readfirstlane`, which reads lane 0 under an empty EXEC,
//! DPP and `v_permlane` with `fetch_inactive`, the samples and the LOD query, which take the quad's derivatives).

use std::collections::BTreeMap;

use crate::container::Wave;
use crate::ir::Program;
use crate::ir::effects::{EXEC, Reg, effects, reads_sampler};
use crate::isa::{Dpp, Fields, Inst, Operand};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mask {
    Launch,
    Ones,
    /// Some of the launch lanes: none, all of them or any between.
    Within,
    Unknown,
}

impl Mask {
    fn within(self) -> bool {
        matches!(self, Mask::Launch | Mask::Within)
    }

    fn join(self, other: Mask) -> Mask {
        match (self, other) {
            (a, b) if a == b => a,
            (a, b) if a.within() && b.within() => Mask::Within,
            _ => Mask::Unknown,
        }
    }

    /// `a op b` for the operations of `s_<op>_b*` and `s_<op>_saveexec_b*` that keep something known.
    fn logic(op: &str, a: Mask, b: Mask) -> Mask {
        match (op, a, b) {
            ("and", Mask::Ones, m) | ("and", m, Mask::Ones) => m,
            ("and", Mask::Launch, Mask::Launch) => Mask::Launch,
            ("and", a, b) if a.within() || b.within() => Mask::Within,
            ("or", Mask::Ones, _) | ("or", _, Mask::Ones) => Mask::Ones,
            ("or", a, b) if a.within() && b.within() => {
                if a == Mask::Launch || b == Mask::Launch {
                    Mask::Launch
                } else {
                    Mask::Within
                }
            }
            ("andn2", a, _) | ("andn1", _, a) if a.within() => Mask::Within,
            _ => Mask::Unknown,
        }
    }
}

/// What is known of EXEC and of the masks saved in SGPRs at one place in the program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct State {
    exec: Mask,
    /// By the scalar operand code of the mask's first SGPR.
    saved: BTreeMap<u8, Mask>,
}

impl State {
    fn launch() -> State {
        State { exec: Mask::Launch, saved: BTreeMap::new() }
    }

    fn join(&mut self, other: &State) {
        self.exec = self.exec.join(other.exec);
        self.saved = self
            .saved
            .iter()
            .filter_map(|(&k, &m)| other.saved.get(&k).map(|&o| (k, m.join(o))))
            .filter(|&(_, m)| m != Mask::Unknown)
            .collect();
    }

    /// Whether a vector write here can leave out its select on EXEC, in a program as quiet as `quiet`.
    pub(super) fn whole(&self, quiet: bool) -> bool {
        self.exec == Mask::Ones || (self.exec == Mask::Launch && quiet)
    }

    fn of(&self, o: Operand, wave: Wave) -> Mask {
        match o {
            Operand::ExecLo => self.exec,
            Operand::Int(-1) => Mask::Ones,
            Operand::Int(0) => Mask::Within,
            Operand::Literal(u32::MAX) if wave == Wave::W32 => Mask::Ones,
            o => saved_at(o).and_then(|k| self.saved.get(&k).copied()).unwrap_or(Mask::Unknown),
        }
    }

    /// The state after `inst`.
    pub(super) fn step(&mut self, inst: &Inst, wave: Wave) {
        let name = inst.op.name();
        let width = if wave == Wave::W64 { "_b64" } else { "_b32" };
        let stem = name.strip_prefix("s_").and_then(|n| n.strip_suffix(width));
        let mut exec = None;
        let mut made = None;
        match (&inst.fields, stem) {
            (Fields::Sop1 { sdst, src0 }, Some("mov")) => made = Some((*sdst, self.of(*src0, wave))),
            (Fields::Sop1 { sdst, src0 }, Some(stem)) => {
                if let Some(op) = stem.strip_suffix("_saveexec").or_else(|| stem.strip_suffix("_wrexec")) {
                    let new = Mask::logic(op, self.of(*src0, wave), self.exec);
                    exec = Some(new);
                    made = Some((*sdst, if stem.ends_with("_saveexec") { self.exec } else { new }));
                }
            }
            (Fields::Sop2 { sdst, src0, src1 }, Some(op)) => {
                made = Some((*sdst, Mask::logic(op, self.of(*src0, wave), self.of(*src1, wave))))
            }
            (Fields::Valu(_), _) if name.starts_with("v_cmp") => exec = Some(Mask::logic("and", Mask::Unknown, self.exec)),
            _ => {}
        }
        let e = effects(inst, wave);
        let mask_slots = if wave == Wave::W64 { 2 } else { 1 };
        if e.indexed && name.starts_with("s_") {
            self.saved.clear();
            self.exec = Mask::Unknown;
        }
        let mut wrote_exec = false;
        for &w in &e.writes {
            let Reg::S(r) = w else { continue };
            if (EXEC..EXEC + mask_slots).contains(&r) {
                wrote_exec = true;
                self.exec = Mask::Unknown;
            }
            self.saved.retain(|&k, _| !(k..k.saturating_add(mask_slots)).contains(&r));
        }
        if let Some(m) = exec.filter(|_| wrote_exec) {
            self.exec = m;
        }
        match made {
            Some((Operand::ExecLo, m)) => self.exec = m,
            Some((o, m)) if m != Mask::Unknown => {
                if let Some(k) = saved_at(o) {
                    self.saved.insert(k, m);
                }
            }
            _ => {}
        }
    }
}

/// The key of a mask saved from `o`: an SGPR, VCC or a trap temporary.
fn saved_at(o: Operand) -> Option<u8> {
    match o {
        Operand::Sgpr(_) | Operand::VccLo | Operand::Ttmp(_) => u8::try_from(o.code()).ok(),
        _ => None,
    }
}

/// What the analysis found for one program.
#[derive(Clone, Debug, Default)]
pub(super) struct Facts {
    entry: Vec<Option<State>>,
    /// Whether a direct write where EXEC is the launch mask writes no lane anything can see.
    pub(super) quiet: bool,
}

impl Facts {
    /// The facts of `program`, whose launch mask holds every host lane where `whole`.
    pub(super) fn of(program: &Program, whole: bool) -> Facts {
        let n = program.blocks.len();
        let mut entry: Vec<Option<State>> = vec![None; n];
        let mut exits: Vec<Option<State>> = vec![None; n];
        let mut work: Vec<usize> = (0..n).rev().collect();
        let mut queued = vec![true; n];
        let mut escapes = false;
        while let Some(b) = work.pop() {
            queued[b] = false;
            let block = &program.blocks[b];
            let mut state = (b == 0).then(State::launch);
            for &p in &block.preds {
                if let Some(e) = &exits[p as usize] {
                    match &mut state {
                        Some(s) => s.join(e),
                        None => state = Some(e.clone()),
                    }
                }
            }
            let Some(start) = state else { continue };
            entry[b] = Some(start.clone());
            let mut s = start;
            escapes |= !s.exec.within();
            for inst in &block.insts {
                s.step(inst, program.wave);
                escapes |= !s.exec.within();
            }
            if exits[b].as_ref() != Some(&s) {
                exits[b] = Some(s);
                for to in block.term.successors() {
                    let to = to as usize;
                    if to < n && !queued[to] {
                        queued[to] = true;
                        work.push(to);
                    }
                }
            }
        }
        let quiet = whole || (!escapes && !program.instructions().any(reads_any_lane));
        Facts { entry, quiet }
    }

    /// What is known at block `b`'s start; nothing for a block no path reaches.
    pub(super) fn entry(&self, b: usize) -> Option<State> {
        self.entry.get(b).cloned().flatten()
    }
}

/// Whether `inst` reads another lane's VGPRs whatever EXEC holds there.
fn reads_any_lane(inst: &Inst) -> bool {
    let name = inst.op.name();
    match &inst.fields {
        Fields::Valu(v) => {
            name.starts_with("v_readlane")
                || name.starts_with("v_readfirstlane")
                || matches!(v.dpp, Some(Dpp::Row { fetch_inactive: true, .. } | Dpp::Lanes { fetch_inactive: true, .. }))
                || (name.starts_with("v_permlane") && v.opsel & 1 != 0)
        }
        _ => reads_sampler(inst.op),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::HwStage;
    use crate::testing::Asm;
    use Operand::*;

    /// Per instruction, in address order, whether a vector write there leaves out its select.
    fn wholes(a: Asm, wave: Wave, whole: bool) -> Vec<bool> {
        let program = Program::build(&a.finish(), HwStage::Cs, wave).unwrap();
        let facts = Facts::of(&program, whole);
        let mut out = Vec::new();
        for (b, block) in program.blocks.iter().enumerate() {
            let mut s = facts.entry(b);
            for inst in &block.insts {
                out.push(s.as_ref().is_some_and(|s| s.whole(facts.quiet)));
                if let Some(s) = &mut s {
                    s.step(inst, wave);
                }
            }
        }
        out
    }

    #[test]
    fn a_saved_mask_brings_exec_back_on_every_path() {
        let mut a = Asm::new();
        let skip = a.label();
        a.v("v_mov_b32", 1, &[Int(1)]);
        a.sop1("s_and_saveexec_b64", Sgpr(6), VccLo);
        a.branch("s_cbranch_execz", skip);
        a.v("v_mov_b32", 1, &[Int(2)]);
        a.sop1("s_mov_b64", ExecLo, Sgpr(6));
        a.v("v_mov_b32", 1, &[Int(3)]);
        a.place(skip);
        a.sop2("s_or_b64", ExecLo, ExecLo, Sgpr(6));
        a.v("v_mov_b32", 1, &[Int(4)]);
        a.sop1("s_mov_b64", Sgpr(8), Int(0));
        a.sop2("s_or_b64", ExecLo, ExecLo, Sgpr(8));
        a.v("v_mov_b32", 1, &[Int(5)]);
        a.sop1("s_mov_b32", Sgpr(7), Int(0));
        a.sop1("s_mov_b64", ExecLo, Sgpr(6));
        a.v("v_mov_b32", 1, &[Int(6)]);
        let w = wholes(a, Wave::W64, true);
        assert_eq!(w, [true, true, false, false, false, true, false, true, true, true, true, true, true, false, false]);
    }

    #[test]
    fn a_loop_joins_what_its_back_edge_brings() {
        let mut a = Asm::new();
        let top = a.label();
        a.place(top);
        a.v("v_mov_b32", 1, &[Int(1)]);
        a.v("v_cmpx_gt_u32", 0, &[Int(16), Vgpr(0)]);
        a.branch("s_cbranch_execnz", top);
        a.v("v_mov_b32", 1, &[Int(2)]);
        assert_eq!(wholes(a, Wave::W32, true), [false, false, false, false, false]);
    }

    #[test]
    fn a_wave64_saveexec_in_a_wave32_program_writes_both_its_sgprs() {
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(7), Int(-1));
        a.sop1("s_and_saveexec_b64", Sgpr(6), Int(0));
        a.sop1("s_mov_b32", ExecLo, Sgpr(7));
        a.v("v_mov_b32", 1, &[Int(2)]);
        assert_eq!(wholes(a, Wave::W32, true), [true, true, false, false, false]);
    }

    #[test]
    fn lanes_outside_the_launch_mask_are_written_only_where_nothing_sees_them() {
        let program = |section: bool, read: bool| {
            let mut a = Asm::new();
            a.v("v_mov_b32", 1, &[Int(1)]);
            if section {
                a.sop1("s_or_saveexec_b32", Sgpr(6), Int(-1));
                a.v("v_mov_b32", 2, &[Int(2)]);
                a.sop1("s_mov_b32", ExecLo, Sgpr(6));
            }
            if read {
                a.v3("v_readlane_b32", 10, None, &[Vgpr(1), Int(31)], 0, 0);
            }
            a
        };
        assert_eq!(wholes(program(false, false), Wave::W32, false), [true, true]);
        assert_eq!(wholes(program(false, true), Wave::W32, false), [false, false, false]);
        assert_eq!(wholes(program(true, false), Wave::W32, false), [false, false, true, true, false]);
        assert_eq!(wholes(program(true, false), Wave::W32, true), [true, true, true, true, true]);
        let mut a = Asm::new();
        a.v("v_mov_b32", 1, &[Int(1)]);
        a.v("v_readfirstlane_b32", 10, &[Vgpr(1)]);
        assert_eq!(wholes(a, Wave::W32, false), [false, false, false]);
    }
}
