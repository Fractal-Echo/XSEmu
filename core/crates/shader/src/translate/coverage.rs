//! Which operations the translator takes: each one in its plainest form (registers for every operand, no modifiers, its
//! own encoding) alone in a 32-lane compute program. Scalar, buffer and global memory take a base in s[0:3] or v[0:1] and
//! an offset in v0; LDS, image, export and interpolation operations have no plain form here: the translator doesn't
//! take them yet.

use crate::container::native::ComputeIo;
use crate::container::{HwStage, NativeProgram, StageIo, Wave};
use crate::isa::{Buf, Fields, Flat, Format, Inst, Op, Operand, Smem, Valu, ValuEnc, decode};

use super::{Refusal, Refusals, Translated, translate};

/// The operation in its plainest form, as the decoder reads it back; `None` for the formats without one.
pub fn plain(op: Op) -> Option<Inst> {
    let s = Operand::Sgpr;
    let fields = match op.format() {
        Format::Sop2 => Fields::Sop2 { sdst: s(8), src0: s(0), src1: s(2) },
        Format::Sop1 => Fields::Sop1 { sdst: s(8), src0: s(0) },
        Format::Sopk if super::hwreg::accesses(op) => {
            Fields::Sopk { sdst: s(8), simm16: 31 << 11 | 20, imm32: op.has_imm32().then_some(0) }
        }
        Format::Sopk => Fields::Sopk { sdst: s(8), simm16: 4, imm32: op.has_imm32().then_some(0) },
        Format::Sopc => Fields::Sopc { src0: s(0), src1: s(2) },
        Format::Sopp => Fields::Sopp { simm16: 0 },
        Format::Vop1 | Format::Vop2 | Format::Vopc | Format::Vop3 | Format::Vop3p => Fields::Valu(valu(op)),
        Format::Smem => Fields::Smem(Smem { sdata: 8, sbase: 0, offset: 0, soffset: None, glc: false, dlc: false }),
        Format::Mubuf | Format::Mtbuf => Fields::Buf(Buf {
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
            soffset: Operand::Sgpr(4),
            format: (op.format() == Format::Mtbuf).then_some(77),
        }),
        Format::Global => {
            Fields::Flat(Flat { offset: 0, dlc: false, lds: false, glc: false, slc: false, addr: 0, data: 2, saddr: None, vdst: 8 })
        }
        _ => return None,
    };
    decode(&Inst { op, words: 0, fields }.encode(), 0).ok()
}

/// Vector sources in v0, v2 and v4 (64-bit ones in pairs), the result in v8, a scalar result in s10, VCC where the short
/// encodings imply it, and a lane select in s0.
fn valu(op: Op) -> Valu {
    let enc = match op.format() {
        Format::Vop1 => ValuEnc::Vop1,
        Format::Vop2 => ValuEnc::Vop2,
        Format::Vopc => ValuEnc::Vopc,
        Format::Vop3 => ValuEnc::Vop3,
        _ => ValuEnc::Vop3p,
    };
    let n = op.sources();
    let mut v = Valu { enc: Some(enc), vdst: 8, ..Valu::default() };
    for (i, src) in v.src.iter_mut().take(n).enumerate() {
        *src = Some(Operand::Vgpr(2 * i as u8));
    }
    match enc {
        ValuEnc::Vop2 if n == 3 => v.src[2] = Some(Operand::VccLo),
        ValuEnc::Vopc => v.sdst = Some(Operand::VccLo),
        ValuEnc::Vop3p if !op.name().contains("_mix") => v.opsel_hi = (1 << n) - 1,
        _ => {}
    }
    if op.vop3b() {
        v.sdst = Some(Operand::Sgpr(10));
    }
    if matches!(op, Op::VReadlaneB32 | Op::VWritelaneB32) {
        v.src[1] = Some(Operand::Sgpr(0));
    }
    if op == Op::VWritelaneB32 {
        v.src[0] = Some(Operand::Sgpr(2));
    }
    v.k = op.has_k().then_some(0x3F80_0000);
    v
}

/// The operation's plain form translated, or why it isn't.
pub fn coverage(op: Op) -> Result<Translated, Refusals> {
    let mut code = plain(op).ok_or(Refusal::Op(op))?.encode();
    code.push(0xBF81_0000);
    translate(&NativeProgram {
        stage: HwStage::Cs,
        wave: Wave::W32,
        vgprs: 256,
        sgprs: 106,
        lds_bytes: 0,
        layout: Vec::new(),
        used: Vec::new(),
        io: StageIo::Cs(ComputeIo { rsrc2: 4 << 1 | 1 << 7 | 2 << 11, threads: [64, 1, 1] }),
        code,
    })
}
