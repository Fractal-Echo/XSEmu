//! Which operations of a 64-lane program reach across its two 32-lane halves. A host without 64-lane waves runs each
//! half on its own 32 lanes, so these are the operations that cost an exchange between them; everything else (vector
//! ALU, title memory, DPP, swizzles and `v_permlane*`, which stay inside 32 lanes) runs on each half as it is.
//!
//! A scalar slot holds a lane mask once a vector instruction writes it (compares, carries) or a mask operation combines
//! masks into it; EXEC starts as one. The scan follows the program's blocks, so a mask reaching an instruction on any
//! path counts.

use std::collections::BTreeSet;
use std::fmt;

use super::effects::{EXEC, Reg, VCC, effects};
use super::{BlockId, Cond, Program, Term};
use crate::container::Wave;
use crate::isa::{Fields, Format, Inst, Op, Operand};

/// A kind of cross-half operation, in the order the census lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Cross {
    /// A forward `s_cbranch_execz`: it skips code that does nothing while EXEC is empty, so a half may run that code with
    /// its own EXEC empty instead, as the console runs it while only the other half is active.
    ExecSkip,
    /// A backward `s_cbranch_execnz`: a loop that runs while any lane is in it. Run per half, each half leaves the loop
    /// when its own lanes have; values the loop leaves behind are merged lane by lane under EXEC.
    ExecLoop,
    /// Any other test of whether a whole mask is empty: `s_cbranch_vccz`, an EXEC branch of another shape, VCCZ or
    /// EXECZ as a source, a mask operation's SCC, `s_cmp_*_u64` on a mask.
    MaskTest,
    /// A lane mask read as a number: counted, searched, shifted, compared, split into halves or moved to a VGPR.
    MaskData,
    /// `v_mbcnt_*`: a lane in the upper half counts bits of the lower half's mask.
    Mbcnt,
    Readfirstlane,
    /// `v_readlane`/`v_writelane` with a constant lane in the lower half, the upper half, or a lane in a register.
    LaneLow,
    LaneHigh,
    LaneDynamic,
    /// `ds_permute_b32`/`ds_bpermute_b32`: any lane reads any other.
    Permute,
    /// A read of LDS, which may see what the other half wrote with no barrier between, as a workgroup of one wave
    /// does.
    Lds,
}

impl Cross {
    pub fn label(self) -> &'static str {
        match self {
            Cross::ExecSkip => "exec skip",
            Cross::ExecLoop => "exec loop",
            Cross::MaskTest => "mask test",
            Cross::MaskData => "mask as data",
            Cross::Mbcnt => "mbcnt",
            Cross::Readfirstlane => "readfirstlane",
            Cross::LaneLow => "lane op, low lane",
            Cross::LaneHigh => "lane op, high lane",
            Cross::LaneDynamic => "lane op, lane in a register",
            Cross::Permute => "permute",
            Cross::Lds => "LDS read",
        }
    }
}

impl fmt::Display for Cross {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Scalar operations that combine masks into a mask, the 64-bit forms a 64-lane program uses.
fn mask_logic(op: Op) -> bool {
    let name = op.name();
    name.ends_with("_saveexec_b64")
        || matches!(
            name,
            "s_and_b64"
                | "s_or_b64"
                | "s_xor_b64"
                | "s_andn2_b64"
                | "s_orn2_b64"
                | "s_nand_b64"
                | "s_nor_b64"
                | "s_xnor_b64"
                | "s_not_b64"
                | "s_mov_b64"
                | "s_cmov_b64"
                | "s_cselect_b64"
                | "s_wqm_b64"
        )
}

/// The lane mask a vector operation reads one bit per lane: its third source, or VCC for `v_div_fmas`.
fn per_lane_mask(op: Op, v: &crate::isa::Valu) -> Option<usize> {
    match op.name() {
        "v_cndmask_b32" | "v_add_co_ci_u32" | "v_sub_co_ci_u32" | "v_subrev_co_ci_u32" => v.src[2].and_then(slot),
        "v_div_fmas_f32" | "v_div_fmas_f64" => Some(usize::from(VCC)),
        _ => None,
    }
}

fn lane(o: Option<Operand>) -> Cross {
    match o {
        Some(Operand::Int(n)) if (n & 63) < 32 => Cross::LaneLow,
        Some(Operand::Int(_)) => Cross::LaneHigh,
        Some(Operand::Literal(n)) if n % 64 < 32 => Cross::LaneLow,
        Some(Operand::Literal(_)) => Cross::LaneHigh,
        _ => Cross::LaneDynamic,
    }
}

/// The scalar slot an operand starts at, for the registers that can hold a lane mask.
fn slot(o: Operand) -> Option<usize> {
    match o {
        Operand::Sgpr(n) => Some(usize::from(n)),
        Operand::VccLo => Some(usize::from(VCC)),
        Operand::VccHi => Some(usize::from(VCC) + 1),
        Operand::ExecLo => Some(usize::from(EXEC)),
        Operand::ExecHi => Some(usize::from(EXEC) + 1),
        _ => None,
    }
}

fn sources(inst: &Inst) -> Vec<Operand> {
    match &inst.fields {
        Fields::Sop2 { src0, src1, .. } | Fields::Sopc { src0, src1 } => vec![*src0, *src1],
        Fields::Sop1 { src0, .. } => vec![*src0],
        Fields::Valu(v) => v.src.iter().flatten().copied().collect(),
        Fields::Smem(s) => s.soffset.into_iter().collect(),
        Fields::Buf(b) => vec![b.soffset],
        Fields::Flat(f) => f.saddr.into_iter().collect(),
        _ => Vec::new(),
    }
}

/// Which scalar slots may hold a lane mask, and which whole-mask test SCC may hold.
#[derive(Clone, Copy, PartialEq, Eq)]
struct State {
    mask: [bool; 128],
    scc: Option<Cross>,
}

impl State {
    fn entry() -> State {
        let mut mask = [false; 128];
        mask[usize::from(EXEC)] = true;
        mask[usize::from(EXEC) + 1] = true;
        State { mask, scc: None }
    }

    fn join(&mut self, other: &State) {
        for (a, b) in self.mask.iter_mut().zip(other.mask) {
            *a |= b;
        }
        self.scc = self.scc.max(other.scc);
    }

    /// Steps over one instruction, adding the cross-half operations it uses to `out`.
    fn step(&mut self, inst: &Inst, e: &crate::ir::Effects, out: &mut BTreeSet<Cross>) {
        let op = inst.op;
        let name = op.name();
        let salu = matches!(op.format(), Format::Sop1 | Format::Sop2 | Format::Sopc | Format::Sopk);
        let srcs = sources(inst);
        if srcs.iter().any(|o| matches!(o, Operand::Vccz | Operand::Execz)) {
            out.insert(Cross::MaskTest);
        }
        if let Some(test) = self.scc
            && e.reads.contains(&Reg::Scc)
        {
            out.insert(test);
        }
        let reads_mask = data_reads(inst, e).into_iter().any(|s| self.mask[s]);
        let mut writes_mask = false;
        match &inst.fields {
            Fields::Valu(_) => match name {
                "v_readfirstlane_b32" => {
                    out.insert(Cross::Readfirstlane);
                }
                "v_readlane_b32" | "v_writelane_b32" => {
                    let Fields::Valu(v) = &inst.fields else { unreachable!() };
                    out.insert(lane(v.src[1]));
                }
                _ if name.starts_with("v_mbcnt_") => {
                    out.insert(Cross::Mbcnt);
                }
                _ => {
                    if reads_mask {
                        out.insert(Cross::MaskData);
                    }
                    writes_mask = true;
                }
            },
            Fields::Ds(_) if matches!(name, "ds_permute_b32" | "ds_bpermute_b32") => {
                out.insert(Cross::Permute);
            }
            Fields::Ds(_) if e.reads.contains(&Reg::Lds) => {
                out.insert(Cross::Lds);
            }
            _ if salu && mask_logic(op) => writes_mask = reads_mask || name.ends_with("_saveexec_b64"),
            _ if salu && reads_mask => {
                out.insert(if matches!(name, "s_cmp_eq_u64" | "s_cmp_lg_u64") { Cross::MaskTest } else { Cross::MaskData });
            }
            _ if matches!(op, Op::SCbranchVccz | Op::SCbranchVccnz) => {
                out.insert(Cross::MaskTest);
            }
            _ if reads_mask => {
                out.insert(Cross::MaskData);
            }
            _ => {}
        }
        if e.writes.contains(&Reg::Scc) {
            self.scc = (salu && mask_logic(op) && writes_mask).then_some(Cross::MaskTest);
        }
        for r in &e.writes {
            if let Reg::S(s) = *r {
                self.mask[usize::from(s)] = writes_mask || s == EXEC || s == EXEC + 1;
            }
        }
    }
}

/// The scalar slots an instruction reads as data, at the width it reads them: every slot it reads, less EXEC where only
/// the hardware reads it, the mask a vector operation reads one bit per lane, and the mask behind a VCCZ or EXECZ source
/// (counted as a test on its own).
fn data_reads(inst: &Inst, e: &crate::ir::Effects) -> Vec<usize> {
    let srcs = sources(inst);
    let per_lane = match &inst.fields {
        Fields::Valu(v) => per_lane_mask(inst.op, v),
        _ => None,
    };
    let mut pairs = vec![usize::from(EXEC)];
    if srcs.iter().any(|o| matches!(o, Operand::Vccz)) {
        pairs.push(usize::from(VCC));
    }
    pairs.extend(per_lane);
    let named = |s: usize| {
        srcs.iter().enumerate().any(|(i, o)| {
            let is_per_lane = matches!(&inst.fields, Fields::Valu(_)) && i == 2 && per_lane.is_some() && slot(*o) == per_lane;
            !is_per_lane && slot(*o).is_some_and(|start| start == s || start + 1 == s && pairs.contains(&start))
        })
    };
    let implicit: Vec<usize> = pairs.iter().flat_map(|&p| [p, p + 1]).collect();
    e.reads
        .iter()
        .filter_map(|r| if let Reg::S(s) = r { Some(usize::from(*s)) } else { None })
        .filter(|&s| !implicit.contains(&s) || named(s))
        .collect()
}

/// The cross-half operations of a 64-lane program. A slot may hold a mask at an instruction when it does on any path
/// there, found by iterating over the blocks until nothing changes.
pub fn cross_half(program: &Program) -> BTreeSet<Cross> {
    let n = program.blocks.len();
    let mut exit: Vec<Option<State>> = vec![None; n];
    let order = program.rpo();
    let effects: Vec<Vec<_>> = program.blocks.iter().map(|b| b.insts.iter().map(|i| effects(i, Wave::W64)).collect()).collect();
    let mut scratch = BTreeSet::new();
    let entry_of = |exit: &[Option<State>], b: usize| {
        let mut s = if b == 0 { Some(State::entry()) } else { None };
        for &p in &program.blocks[b].preds {
            if let Some(ps) = &exit[p as usize] {
                match &mut s {
                    Some(s) => s.join(ps),
                    None => s = Some(*ps),
                }
            }
        }
        s
    };
    loop {
        let mut changed = false;
        for &b in &order {
            let b = b as usize;
            let Some(mut s) = entry_of(&exit, b) else { continue };
            for (inst, e) in program.blocks[b].insts.iter().zip(&effects[b]) {
                s.step(inst, e, &mut scratch);
            }
            if exit[b] != Some(s) {
                exit[b] = Some(s);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let mut out = BTreeSet::new();
    for &b in &order {
        let b = b as usize;
        let Some(mut s) = entry_of(&exit, b) else { continue };
        for (inst, e) in program.blocks[b].insts.iter().zip(&effects[b]) {
            s.step(inst, e, &mut out);
        }
        if let Some(c) = exec_branch(program, b as BlockId) {
            out.insert(c);
        }
    }
    out
}

/// How a block's branch on EXEC reaches across the halves: [`Cross::ExecSkip`], [`Cross::ExecLoop`], or a
/// [`Cross::MaskTest`] for any other shape; `None` when it doesn't branch on EXEC.
pub fn exec_branch(program: &Program, b: BlockId) -> Option<Cross> {
    let block = &program.blocks[b as usize];
    let Term::Branch { cond, taken, .. } = block.term else { return None };
    let forward = program.blocks[taken as usize].at > block.at;
    match cond {
        Cond::Execz if forward => Some(Cross::ExecSkip),
        Cond::Execnz if !forward => Some(Cross::ExecLoop),
        Cond::Execz | Cond::Execnz => Some(Cross::MaskTest),
        _ => None,
    }
}

/// The label of a set of cross-half operations: their labels joined with "+", or "none".
pub fn label(set: &BTreeSet<Cross>) -> String {
    if set.is_empty() {
        return "none".into();
    }
    set.iter().map(|c| c.label()).collect::<Vec<_>>().join(" + ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::HwStage;
    use crate::isa::{Valu, ValuEnc};

    fn sop1(op: Op, sdst: Operand, src0: Operand) -> Inst {
        Inst { op, words: 1, fields: Fields::Sop1 { sdst, src0 } }
    }

    fn sop2(op: Op, sdst: Operand, src0: Operand, src1: Operand) -> Inst {
        Inst { op, words: 1, fields: Fields::Sop2 { sdst, src0, src1 } }
    }

    fn sopp(op: Op, simm16: i16) -> Inst {
        Inst { op, words: 1, fields: Fields::Sopp { simm16: simm16 as u16 } }
    }

    fn vop(op: Op, vdst: u8, src: [Option<Operand>; 3], sdst: Option<Operand>) -> Inst {
        let v = Valu { enc: Some(ValuEnc::Vop3), vdst, src, sdst, ..Valu::default() };
        Inst { op, words: 2, fields: Fields::Valu(v) }
    }

    fn cmp(sdst: Operand) -> Inst {
        vop(Op::VCmpLtF32, sdst.code() as u8, [Some(Operand::Vgpr(0)), Some(Operand::Vgpr(1)), None], Some(sdst))
    }

    /// The program of these instructions and \`s_endpgm\`, as 64 lanes.
    fn uses(insts: &[Inst]) -> BTreeSet<Cross> {
        let mut code: Vec<u32> = insts.iter().flat_map(|i| i.encode()).collect();
        code.extend(sopp(Op::SEndpgm, 0).encode());
        cross_half(&Program::build(&code, HwStage::Cs, Wave::W64).unwrap())
    }

    #[test]
    fn masks_used_only_for_control_cross_nothing() {
        let p = [
            cmp(Operand::Sgpr(4)),
            sop1(Op::SAndSaveexecB64, Operand::Sgpr(6), Operand::Sgpr(4)),
            vop(Op::VCndmaskB32, 2, [Some(Operand::Vgpr(0)), Some(Operand::Vgpr(1)), Some(Operand::Sgpr(4))], None),
            sop2(Op::SOrB64, Operand::ExecLo, Operand::ExecLo, Operand::Sgpr(6)),
        ];
        assert_eq!(label(&uses(&p)), "none");
    }

    #[test]
    fn a_mask_counted_or_tested_crosses_and_plain_scalars_do_not() {
        let p = [
            cmp(Operand::Sgpr(4)),
            sop2(Op::SAndB64, Operand::Sgpr(8), Operand::Sgpr(4), Operand::ExecLo),
            sop2(Op::SCselectB64, Operand::Sgpr(10), Operand::Sgpr(8), Operand::Int(0)),
            sop1(Op::SBcnt1I32B64, Operand::Sgpr(10), Operand::Sgpr(8)),
        ];
        assert_eq!(uses(&p), BTreeSet::from([Cross::MaskTest, Cross::MaskData]));
        let plain = [
            sop2(Op::SAddU32, Operand::Sgpr(12), Operand::Sgpr(0), Operand::Sgpr(1)),
            sop1(Op::SBcnt1I32B64, Operand::Sgpr(14), Operand::Sgpr(12)),
        ];
        assert!(uses(&plain).is_empty());
        let zero_test = [cmp(Operand::VccLo), vop(Op::VMovB32, 0, [Some(Operand::Vccz), None, None], None)];
        assert_eq!(uses(&zero_test), BTreeSet::from([Cross::MaskTest]));
    }

    #[test]
    fn a_mask_on_either_arm_reaches_the_join() {
        let p = [
            Inst { op: Op::SCmpEqU32, words: 1, fields: Fields::Sopc { src0: Operand::Sgpr(0), src1: Operand::Int(0) } },
            sopp(Op::SCbranchScc1, 3),
            cmp(Operand::Sgpr(4)),
            sopp(Op::SBranch, 1),
            sop1(Op::SMovB64, Operand::Sgpr(4), Operand::Int(0)),
            sop1(Op::SBcnt1I32B64, Operand::Sgpr(8), Operand::Sgpr(4)),
        ];
        assert_eq!(uses(&p), BTreeSet::from([Cross::MaskData]));
    }

    #[test]
    fn a_mask_in_a_memory_address_is_data() {
        let load = |soffset| Inst {
            op: Op::SLoadDword,
            words: 2,
            fields: Fields::Smem(crate::isa::Smem { sdata: 8, sbase: 0, offset: 0, soffset, glc: false, dlc: false }),
        };
        assert_eq!(uses(&[cmp(Operand::Sgpr(4)), load(Some(Operand::Sgpr(5)))]), BTreeSet::from([Cross::MaskData]));
        assert_eq!(uses(&[cmp(Operand::Sgpr(4)), load(Some(Operand::Sgpr(6)))]), BTreeSet::new());
        assert_eq!(uses(&[load(Some(Operand::ExecLo))]), BTreeSet::from([Cross::MaskData]));
        let buffer = Inst {
            op: Op::BufferLoadDword,
            words: 2,
            fields: Fields::Buf(crate::isa::Buf {
                offset: 0,
                offen: true,
                idxen: false,
                glc: false,
                dlc: false,
                slc: false,
                tfe: false,
                lds: false,
                vaddr: 0,
                vdata: 8,
                srsrc: 0,
                soffset: Operand::ExecHi,
                format: None,
            }),
        };
        assert_eq!(uses(&[buffer]), BTreeSet::from([Cross::MaskData]));
    }

    #[test]
    fn a_skip_on_exec_is_apart_from_other_tests() {
        let skip = [
            cmp(Operand::VccLo),
            sop1(Op::SAndSaveexecB64, Operand::Sgpr(6), Operand::VccLo),
            sopp(Op::SCbranchExecz, 2),
            cmp(Operand::VccLo),
        ];
        assert_eq!(uses(&skip), BTreeSet::from([Cross::ExecSkip]));
        let lp = [cmp(Operand::VccLo), sop2(Op::SAndn2B64, Operand::ExecLo, Operand::ExecLo, Operand::VccLo), sopp(Op::SCbranchExecnz, -4)];
        assert_eq!(uses(&lp), BTreeSet::from([Cross::ExecLoop]));
        let on_scc = [cmp(Operand::VccLo), sop1(Op::SAndSaveexecB64, Operand::Sgpr(6), Operand::VccLo), sopp(Op::SCbranchScc0, 0)];
        assert_eq!(uses(&on_scc), BTreeSet::from([Cross::MaskTest]));
        assert_eq!(uses(&[sopp(Op::SCbranchExecnz, 0)]), BTreeSet::from([Cross::MaskTest]));
        let test = [cmp(Operand::VccLo), sop2(Op::SAndB64, Operand::Sgpr(8), Operand::VccLo, Operand::ExecLo), sopp(Op::SCbranchScc1, 0)];
        assert_eq!(uses(&test), BTreeSet::from([Cross::MaskTest]));
        assert_eq!(uses(&[cmp(Operand::VccLo), sopp(Op::SCbranchVccz, 0)]), BTreeSet::from([Cross::MaskTest]));
    }

    #[test]
    fn every_slot_an_operand_reads_is_checked() {
        let p = [
            cmp(Operand::Sgpr(4)),
            sop1(Op::SMovB32, Operand::Sgpr(4), Operand::Int(0)),
            sop1(Op::SBcnt1I32B64, Operand::Sgpr(6), Operand::Sgpr(4)),
        ];
        assert_eq!(uses(&p), BTreeSet::from([Cross::MaskData]));
        let fmas = [
            cmp(Operand::Sgpr(4)),
            vop(Op::VDivFmasF32, 0, [Some(Operand::Vgpr(0)), Some(Operand::Vgpr(1)), Some(Operand::Sgpr(4))], None),
        ];
        assert_eq!(uses(&fmas), BTreeSet::from([Cross::MaskData]));
    }

    #[test]
    fn only_the_per_lane_operand_of_a_select_is_exempt() {
        let p = [vop(Op::VCndmaskB32, 0, [Some(Operand::ExecLo), Some(Operand::Int(0)), Some(Operand::Sgpr(4))], None)];
        assert_eq!(uses(&p), BTreeSet::from([Cross::MaskData]));
        let beside = [
            cmp(Operand::Sgpr(4)),
            vop(Op::VCndmaskB32, 2, [Some(Operand::Sgpr(3)), Some(Operand::Vgpr(1)), Some(Operand::Sgpr(4))], None),
        ];
        assert!(uses(&beside).is_empty());
    }

    #[test]
    fn lane_operations_are_placed_by_their_lane() {
        let read = |l: Operand| vop(Op::VReadlaneB32, 0, [Some(Operand::Vgpr(0)), Some(l), None], None);
        assert_eq!(uses(&[read(Operand::Int(5))]), BTreeSet::from([Cross::LaneLow]));
        assert_eq!(uses(&[read(Operand::Int(40))]), BTreeSet::from([Cross::LaneHigh]));
        assert_eq!(uses(&[read(Operand::Int(64))]), BTreeSet::from([Cross::LaneLow]));
        assert_eq!(uses(&[read(Operand::Literal(63))]), BTreeSet::from([Cross::LaneHigh]));
        assert_eq!(uses(&[read(Operand::Sgpr(3))]), BTreeSet::from([Cross::LaneDynamic]));
        let first = vop(Op::VReadfirstlaneB32, 0, [Some(Operand::Vgpr(0)), None, None], None);
        let mbcnt = vop(Op::VMbcntHiU32B32, 1, [Some(Operand::ExecHi), Some(Operand::Vgpr(0)), None], None);
        assert_eq!(label(&uses(&[first, mbcnt, sopp(Op::SCbranchExecz, 0)])), "exec skip + mbcnt + readfirstlane");
    }
}
