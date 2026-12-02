//! Which operations of a 64-lane program reach across its two 32-lane halves. A host without 64-lane waves runs each
//! half on its own 32 lanes, so these are the operations that cost an exchange between them; everything else (vector
//! ALU, memory, DPP, swizzles and `v_permlane*`, which stay inside 32 lanes) runs on each half as it is.
//!
//! The scan is linear over the program's instructions in address order. A scalar slot holds a lane mask once a vector
//! instruction writes it (compares, carries) or a mask operation combines masks into it; EXEC starts as one.

use std::collections::BTreeSet;
use std::fmt;

use super::effects::{EXEC, Reg, VCC, effects};
use crate::container::Wave;
use crate::isa::{Fields, Format, Inst, Op, Operand};

/// A kind of cross-half operation, in the order the census lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Cross {
    /// A branch or SCC that tests whether a whole mask is empty (`s_cbranch_execz`, a mask operation's SCC).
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
}

impl Cross {
    pub fn label(self) -> &'static str {
        match self {
            Cross::MaskTest => "mask test",
            Cross::MaskData => "mask as data",
            Cross::Mbcnt => "mbcnt",
            Cross::Readfirstlane => "readfirstlane",
            Cross::LaneLow => "lane op, low lane",
            Cross::LaneHigh => "lane op, high lane",
            Cross::LaneDynamic => "lane op, lane in a register",
            Cross::Permute => "permute",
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

/// Vector operations that read a mask one bit per lane.
fn per_lane_mask(op: Op) -> bool {
    matches!(
        op.name(),
        "v_cndmask_b32" | "v_add_co_ci_u32" | "v_sub_co_ci_u32" | "v_subrev_co_ci_u32" | "v_div_fmas_f32" | "v_div_fmas_f64"
    )
}

fn lane(o: Option<Operand>) -> Cross {
    match o {
        Some(Operand::Int(n)) if (0..32).contains(&n) => Cross::LaneLow,
        Some(Operand::Int(_)) => Cross::LaneHigh,
        Some(Operand::Literal(n)) if n % 64 < 32 => Cross::LaneLow,
        Some(Operand::Literal(_)) => Cross::LaneHigh,
        _ => Cross::LaneDynamic,
    }
}

/// The cross-half operations of a 64-lane program's instructions, given in address order.
pub fn cross_half<'a>(insts: impl IntoIterator<Item = &'a Inst>) -> BTreeSet<Cross> {
    let mut out = BTreeSet::new();
    let mut mask = [false; 128];
    mask[usize::from(EXEC)] = true;
    mask[usize::from(EXEC) + 1] = true;
    let mut scc_tests_mask = false;
    let explicit = |o: &Operand| match *o {
        Operand::Sgpr(n) => Some(usize::from(n)),
        Operand::VccLo => Some(usize::from(VCC)),
        Operand::VccHi => Some(usize::from(VCC) + 1),
        Operand::ExecLo => Some(usize::from(EXEC)),
        Operand::ExecHi => Some(usize::from(EXEC) + 1),
        _ => None,
    };
    for inst in insts {
        let op = inst.op;
        let name = op.name();
        let e = effects(inst, Wave::W64);
        let reads_mask = e.reads.iter().any(|r| matches!(r, Reg::S(s) if mask[usize::from(*s)]));
        let salu = matches!(op.format(), Format::Sop1 | Format::Sop2 | Format::Sopc | Format::Sopk);
        if e.reads.contains(&Reg::Scc) && scc_tests_mask {
            out.insert(Cross::MaskTest);
        }
        let mut writes_mask = false;
        match &inst.fields {
            Fields::Valu(v) => match name {
                "v_readfirstlane_b32" => {
                    out.insert(Cross::Readfirstlane);
                }
                "v_readlane_b32" | "v_writelane_b32" => {
                    out.insert(lane(v.src[1]));
                }
                _ if name.starts_with("v_mbcnt_") => {
                    out.insert(Cross::Mbcnt);
                }
                _ => {
                    let reads_one = v.src.iter().flatten().filter_map(explicit).any(|s| mask[s]);
                    if reads_one && !per_lane_mask(op) {
                        out.insert(Cross::MaskData);
                    }
                    writes_mask = true;
                }
            },
            Fields::Ds(_) if matches!(name, "ds_permute_b32" | "ds_bpermute_b32") => {
                out.insert(Cross::Permute);
            }
            _ if salu && mask_logic(op) => writes_mask = reads_mask || name.ends_with("_saveexec_b64"),
            _ if salu && reads_mask => {
                out.insert(if matches!(name, "s_cmp_eq_u64" | "s_cmp_lg_u64") { Cross::MaskTest } else { Cross::MaskData });
            }
            _ if matches!(op, Op::SCbranchExecz | Op::SCbranchExecnz | Op::SCbranchVccz | Op::SCbranchVccnz) => {
                out.insert(Cross::MaskTest);
            }
            _ => {}
        }
        if e.writes.contains(&Reg::Scc) {
            scc_tests_mask = salu && mask_logic(op) && reads_mask;
        }
        for r in &e.writes {
            if let Reg::S(s) = *r {
                mask[usize::from(s)] = writes_mask || s == EXEC || s == EXEC + 1;
            }
        }
    }
    out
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
    use crate::isa::{Valu, ValuEnc};

    fn sop1(op: Op, sdst: Operand, src0: Operand) -> Inst {
        Inst { op, words: 1, fields: Fields::Sop1 { sdst, src0 } }
    }

    fn sop2(op: Op, sdst: Operand, src0: Operand, src1: Operand) -> Inst {
        Inst { op, words: 1, fields: Fields::Sop2 { sdst, src0, src1 } }
    }

    fn sopp(op: Op) -> Inst {
        Inst { op, words: 1, fields: Fields::Sopp { simm16: 0 } }
    }

    fn vop(op: Op, enc: ValuEnc, vdst: u8, src: [Option<Operand>; 3], sdst: Option<Operand>) -> Inst {
        let v = Valu { enc: Some(enc), vdst, src, sdst, ..Valu::default() };
        Inst { op, words: 2, fields: Fields::Valu(v) }
    }

    fn cmp(sdst: Operand) -> Inst {
        vop(Op::VCmpLtF32, ValuEnc::Vop3, 0, [Some(Operand::Vgpr(0)), Some(Operand::Vgpr(1)), None], Some(sdst))
    }

    #[test]
    fn masks_used_only_for_control_cross_nothing() {
        let p = [
            cmp(Operand::Sgpr(4)),
            sop1(Op::SAndSaveexecB64, Operand::Sgpr(6), Operand::Sgpr(4)),
            vop(Op::VCndmaskB32, ValuEnc::Vop3, 2, [Some(Operand::Vgpr(0)), Some(Operand::Vgpr(1)), Some(Operand::Sgpr(4))], None),
            sop2(Op::SOrB64, Operand::ExecLo, Operand::ExecLo, Operand::Sgpr(6)),
        ];
        assert_eq!(label(&cross_half(&p)), "none");
    }

    #[test]
    fn a_mask_counted_or_tested_crosses_and_plain_scalars_do_not() {
        let p = [
            cmp(Operand::Sgpr(4)),
            sop2(Op::SAndB64, Operand::Sgpr(8), Operand::Sgpr(4), Operand::ExecLo),
            sopp(Op::SCbranchScc0),
            sop1(Op::SBcnt1I32B64, Operand::Sgpr(10), Operand::Sgpr(8)),
            sop2(Op::SAddU32, Operand::Sgpr(12), Operand::Sgpr(0), Operand::Sgpr(1)),
            sop1(Op::SBcnt1I32B64, Operand::Sgpr(14), Operand::Sgpr(12)),
        ];
        assert_eq!(cross_half(&p), BTreeSet::from([Cross::MaskTest, Cross::MaskData]));
        let plain = [
            sop2(Op::SAddU32, Operand::Sgpr(12), Operand::Sgpr(0), Operand::Sgpr(1)),
            sop1(Op::SBcnt1I32B64, Operand::Sgpr(14), Operand::Sgpr(12)),
        ];
        assert!(cross_half(&plain).is_empty());
    }

    #[test]
    fn lane_operations_are_placed_by_their_lane() {
        let read = |l: Operand| vop(Op::VReadlaneB32, ValuEnc::Vop3, 0, [Some(Operand::Vgpr(0)), Some(l), None], None);
        assert_eq!(cross_half(&[read(Operand::Int(5))]), BTreeSet::from([Cross::LaneLow]));
        assert_eq!(cross_half(&[read(Operand::Int(40))]), BTreeSet::from([Cross::LaneHigh]));
        assert_eq!(cross_half(&[read(Operand::Literal(63))]), BTreeSet::from([Cross::LaneHigh]));
        assert_eq!(cross_half(&[read(Operand::Sgpr(3))]), BTreeSet::from([Cross::LaneDynamic]));
        let first = vop(Op::VReadfirstlaneB32, ValuEnc::Vop1, 0, [Some(Operand::Vgpr(0)), None, None], None);
        let mbcnt = vop(Op::VMbcntHiU32B32, ValuEnc::Vop3, 1, [Some(Operand::ExecHi), Some(Operand::Vgpr(0)), None], None);
        assert_eq!(label(&cross_half(&[first, mbcnt, sopp(Op::SCbranchExecz)])), "mask test + mbcnt + readfirstlane");
    }
}
