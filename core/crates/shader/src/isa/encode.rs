//! [`Inst`] back to words: the inverse of the decoder, for synthetic programs in tests and for code the Core writes.
//! Fields the decoder made explicit from an encoding's implied operands are not written.

use super::{Dpp, Fields, Format, Inst, LITERAL, Operand, Valu, ValuEnc, promoted};

const NULL: u32 = 125;

fn field(v: impl Into<u32>, lo: u32, n: u32) -> u32 {
    let v = v.into();
    debug_assert!(v < (1 << n), "{v:#x} doesn't fit {n} bits");
    (v & ((1 << n) - 1)) << lo
}

fn flag(b: bool, at: u32) -> u32 {
    u32::from(b) << at
}

/// The instruction's literal: the value of its literal operands, which must all agree.
fn literal<'a>(ops: impl IntoIterator<Item = &'a Option<Operand>>) -> Option<u32> {
    let mut lit = None;
    for v in ops.into_iter().flatten().filter_map(|o| o.literal()) {
        assert!(lit.is_none_or(|l| l == v), "an instruction has one literal");
        lit = Some(v);
    }
    lit
}

fn code(o: Option<Operand>) -> u32 {
    o.map_or(0, |o| o.code().into())
}

impl Inst {
    /// The instruction's words.
    pub fn encode(&self) -> Vec<u32> {
        let op = self.op;
        let mut out = Vec::with_capacity(3);
        match &self.fields {
            Fields::Sop2 { sdst, src0, src1 } => {
                out.push(
                    field(0b10u32, 30, 2)
                        | field(op.code(), 23, 7)
                        | field(sdst.code(), 16, 7)
                        | field(src1.code(), 8, 8)
                        | field(src0.code(), 0, 8),
                );
                out.extend(literal(&[Some(*src0), Some(*src1)]));
            }
            Fields::Sopk { sdst, simm16, imm32 } => {
                out.push(field(0b1011u32, 28, 4) | field(op.code(), 23, 5) | field(sdst.code(), 16, 7) | u32::from(*simm16));
                out.extend(imm32);
            }
            Fields::Sop1 { sdst, src0 } => {
                out.push(field(0x17Du32, 23, 9) | field(sdst.code(), 16, 7) | field(op.code(), 8, 8) | field(src0.code(), 0, 8));
                out.extend(literal(&[Some(*src0)]));
            }
            Fields::Sopc { src0, src1 } => {
                out.push(field(0x17Eu32, 23, 9) | field(op.code(), 16, 7) | field(src1.code(), 8, 8) | field(src0.code(), 0, 8));
                out.extend(literal(&[Some(*src0), Some(*src1)]));
            }
            Fields::Sopp { simm16 } => out.push(field(0x17Fu32, 23, 9) | field(op.code(), 16, 7) | u32::from(*simm16)),
            Fields::Smem(s) => {
                out.push(
                    field(0b11_1101u32, 26, 6)
                        | field(op.code(), 18, 8)
                        | flag(s.glc, 16)
                        | flag(s.dlc, 14)
                        | field(s.sdata, 6, 7)
                        | field(s.sbase / 2, 0, 6),
                );
                out.push(field(s.soffset.map_or(NULL, |o| o.code().into()), 25, 7) | ((s.offset as u32) & 0x1F_FFFF));
            }
            Fields::Valu(v) => valu(op, v, &mut out),
            Fields::Vintrp { vdst, vsrc, attr, chan } => out.push(
                field(0b11_0010u32, 26, 6)
                    | field(*vdst, 18, 8)
                    | field(op.code(), 16, 2)
                    | field(*attr, 10, 6)
                    | field(*chan, 8, 2)
                    | u32::from(*vsrc),
            ),
            Fields::Ds(d) => {
                out.push(
                    field(0b11_0110u32, 26, 6) | field(op.code(), 18, 8) | flag(d.gds, 17) | field(d.offset1, 8, 8) | u32::from(d.offset0),
                );
                out.push(field(d.vdst, 24, 8) | field(d.data1, 16, 8) | field(d.data0, 8, 8) | u32::from(d.addr));
            }
            Fields::Buf(b) => {
                let typed = op.format() == Format::Mtbuf;
                let common = field(b.offset, 0, 12) | flag(b.offen, 12) | flag(b.idxen, 13) | flag(b.glc, 14) | flag(b.dlc, 15);
                if typed {
                    out.push(field(0b11_1010u32, 26, 6) | field(b.format.unwrap_or(0), 19, 7) | field(op.code() & 7, 16, 3) | common);
                } else {
                    out.push(
                        field(0b11_1000u32, 26, 6)
                            | field(op.code() >> 7, 25, 1)
                            | field(op.code() & 0x7F, 18, 7)
                            | flag(b.lds, 16)
                            | common,
                    );
                }
                out.push(
                    field(b.soffset.code(), 24, 8)
                        | flag(b.tfe, 23)
                        | flag(b.slc, 22)
                        | flag(typed && op.code() & 8 != 0, 21)
                        | field(b.srsrc / 4, 16, 5)
                        | field(b.vdata, 8, 8)
                        | u32::from(b.vaddr),
                );
            }
            Fields::Mimg(m) => {
                let extra = if m.nsa { (m.vaddr.len() - 1).div_ceil(4) as u32 } else { 0 };
                out.push(
                    field(0b11_1100u32, 26, 6)
                        | flag(m.slc, 25)
                        | field(op.code() & 0x7F, 18, 7)
                        | flag(m.lwe, 17)
                        | flag(m.tfe, 16)
                        | flag(m.r128, 15)
                        | flag(m.glc, 13)
                        | flag(m.unorm, 12)
                        | field(m.dmask, 8, 4)
                        | flag(m.dlc, 7)
                        | field(m.dim, 3, 3)
                        | field(extra, 1, 2)
                        | (u32::from(op.code()) >> 7),
                );
                out.push(
                    flag(m.d16, 31)
                        | flag(m.a16, 30)
                        | field(m.ssamp / 4, 21, 5)
                        | field(m.srsrc / 4, 16, 5)
                        | field(m.vdata, 8, 8)
                        | u32::from(m.vaddr[0]),
                );
                if m.nsa {
                    for chunk in m.vaddr[1..].chunks(4) {
                        let mut b = [0u8; 4];
                        b[..chunk.len()].copy_from_slice(chunk);
                        out.push(u32::from_le_bytes(b));
                    }
                }
            }
            Fields::Exp(e) => {
                out.push(
                    field(0b11_1110u32, 26, 6)
                        | flag(e.valid_mask, 12)
                        | flag(e.done, 11)
                        | flag(e.compr, 10)
                        | field(e.target, 4, 6)
                        | field(e.enable, 0, 4),
                );
                out.push(u32::from_le_bytes(e.src));
            }
            Fields::Flat(f) => {
                let seg = match op.format() {
                    Format::Scratch => 1u32,
                    Format::Global => 2,
                    _ => 0,
                };
                out.push(
                    field(0b11_0111u32, 26, 6)
                        | field(op.code(), 18, 7)
                        | flag(f.slc, 17)
                        | flag(f.glc, 16)
                        | field(seg, 14, 2)
                        | flag(f.lds, 13)
                        | flag(f.dlc, 12)
                        | ((f.offset as u32) & 0xFFF),
                );
                out.push(
                    field(f.vdst, 24, 8)
                        | field(f.saddr.map_or(NULL, |o| o.code().into()), 16, 7)
                        | field(f.data, 8, 8)
                        | u32::from(f.addr),
                );
            }
        }
        if let Fields::Valu(v) = &self.fields
            && op.sources() == 0
            && out.len() < usize::from(self.words)
        {
            let at = usize::from(v.enc == Some(ValuEnc::Vop3));
            out[at] |= u32::from(LITERAL);
            out.resize(usize::from(self.words), 0);
        }
        out
    }
}

fn valu(op: super::Op, v: &Valu, out: &mut Vec<u32>) {
    let enc = v.enc.expect("a VALU instruction has an encoding");
    match enc {
        ValuEnc::Vop1 | ValuEnc::Vop2 | ValuEnc::Vopc => {
            let src0 = match (v.dpp, v.sdwa) {
                (Some(Dpp::Row { .. }), _) => 250,
                (Some(Dpp::Lanes { fetch_inactive, .. }), _) => 233 + u32::from(fetch_inactive),
                (None, Some(_)) => 249,
                (None, None) => code(v.src[0]),
            };
            let vsrc1 = match v.src[1] {
                Some(Operand::Vgpr(r)) => u32::from(r),
                Some(o) => u32::from(o.code() & 0xFF),
                None => 0,
            };
            out.push(match enc {
                ValuEnc::Vop1 => field(0x3Fu32, 25, 7) | field(v.vdst, 17, 8) | field(op.code(), 9, 8) | src0,
                ValuEnc::Vopc => field(0x3Eu32, 25, 7) | field(op.code(), 17, 8) | field(vsrc1, 9, 8) | src0,
                _ => field(op.code(), 25, 6) | field(v.vdst, 17, 8) | field(vsrc1, 9, 8) | src0,
            });
            let src0_reg = match v.src[0] {
                Some(Operand::Vgpr(r)) => u32::from(r),
                o => code(o) & 0xFF,
            };
            match (v.dpp, v.sdwa) {
                (Some(Dpp::Row { ctrl, fetch_inactive, bound_ctrl, bank_mask, row_mask }), _) => out.push(
                    field(row_mask, 28, 4)
                        | field(bank_mask, 24, 4)
                        | flag(v.abs & 2 != 0, 23)
                        | flag(v.neg & 2 != 0, 22)
                        | flag(v.abs & 1 != 0, 21)
                        | flag(v.neg & 1 != 0, 20)
                        | flag(bound_ctrl, 19)
                        | flag(fetch_inactive, 18)
                        | field(ctrl, 8, 9)
                        | src0_reg,
                ),
                (Some(Dpp::Lanes { selectors, .. }), _) => out.push(field(selectors, 8, 24) | src0_reg),
                (None, Some(s)) => {
                    let scalar0 = !matches!(v.src[0], Some(Operand::Vgpr(_)));
                    let scalar1 = v.src[1].is_some_and(|o| !matches!(o, Operand::Vgpr(_)));
                    let dst = if enc == ValuEnc::Vopc {
                        match v.sdst {
                            Some(Operand::VccLo) | None => 0,
                            Some(o) => flag(true, 15) | field(o.code(), 8, 7),
                        }
                    } else {
                        field(v.omod, 14, 2) | flag(v.clamp, 13) | field(s.dst_unused, 11, 2) | field(s.dst_sel, 8, 3)
                    };
                    out.push(
                        flag(scalar1, 31)
                            | flag(v.abs & 2 != 0, 29)
                            | flag(v.neg & 2 != 0, 28)
                            | flag(s.src1_sext, 27)
                            | field(s.src1_sel, 24, 3)
                            | flag(scalar0, 23)
                            | flag(v.abs & 1 != 0, 21)
                            | flag(v.neg & 1 != 0, 20)
                            | flag(s.src0_sext, 19)
                            | field(s.src0_sel, 16, 3)
                            | dst
                            | src0_reg,
                    );
                }
                (None, None) => match v.k {
                    Some(k) => out.push(k),
                    None if code(v.src[0]) == u32::from(LITERAL) => out.extend(literal(&v.src[..1])),
                    None => {}
                },
            }
        }
        ValuEnc::Vop3 => {
            let opcode = op.vop3_code().expect("a VALU operation has a VOP3 number");
            debug_assert!(promoted(op.format()).is_some() || op.format() == Format::Vop3);
            let mods = match (op.vop3b(), v.sdst) {
                (true, Some(s)) => field(s.code(), 8, 7),
                _ => field(v.opsel, 11, 4) | field(v.abs, 8, 3),
            };
            out.push(field(0b11_0101u32, 26, 6) | field(opcode, 16, 10) | flag(v.clamp, 15) | mods | u32::from(v.vdst));
            out.push(
                field(v.neg, 29, 3) | field(v.omod, 27, 2) | field(code(v.src[2]), 18, 9) | field(code(v.src[1]), 9, 9) | code(v.src[0]),
            );
            out.extend(literal(&v.src));
        }
        ValuEnc::Vop3p => {
            out.push(
                field(0xCCu32, 24, 8)
                    | field(op.code(), 16, 7)
                    | flag(v.clamp, 15)
                    | field(u32::from(v.opsel_hi) >> 2, 14, 1)
                    | field(v.opsel, 11, 3)
                    | field(v.neg_hi, 8, 3)
                    | u32::from(v.vdst),
            );
            out.push(
                field(v.neg, 29, 3)
                    | field(u32::from(v.opsel_hi) & 3, 27, 2)
                    | field(code(v.src[2]), 18, 9)
                    | field(code(v.src[1]), 9, 9)
                    | code(v.src[0]),
            );
            out.extend(literal(&v.src));
        }
    }
}
