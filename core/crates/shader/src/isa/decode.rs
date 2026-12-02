//! Words to [`Inst`]. Every encoding's field layout is written out here; the GFX10 manuals' tables are the reference.

use super::{Buf, Dpp, Ds, Exp, Fields, Flat, Format, Inst, LITERAL, Mimg, Op, Operand, Sdwa, Smem, Valu, ValuEnc};

/// Why the words at an offset aren't an instruction this decoder knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DecodeError {
    /// The code ends inside the instruction.
    Truncated,
    /// No encoding has these top bits.
    Encoding(u8),
    /// The encoding is known, the opcode number isn't.
    Unknown(Format, u16),
    /// A field holds a value the encoding doesn't allow.
    Invalid(Format, &'static str),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::Truncated => f.write_str("the code ends inside an instruction"),
            DecodeError::Encoding(top) => write!(f, "no encoding starts with {top:#04x}"),
            DecodeError::Unknown(format, code) => write!(f, "{} opcode {code:#x} is unknown", format.label()),
            DecodeError::Invalid(format, what) => write!(f, "{}: {what}", format.label()),
        }
    }
}

type Result<T> = std::result::Result<T, DecodeError>;

fn bits(w: u32, lo: u32, n: u32) -> u32 {
    (w >> lo) & ((1 << n) - 1)
}

fn bit(w: u32, at: u32) -> bool {
    (w >> at) & 1 != 0
}

fn sext(v: u32, n: u32) -> i32 {
    ((v << (32 - n)) as i32) >> (32 - n)
}

const DPP8: u16 = 233;
const DPP8_FI: u16 = 234;
const SDWA: u16 = 249;
const DPP16: u16 = 250;
const NULL: u32 = 125;

/// The words of one instruction, read as needed.
struct Words<'a> {
    code: &'a [u32],
    at: usize,
    used: usize,
}

impl Words<'_> {
    fn next(&mut self) -> Result<u32> {
        let w = self.code.get(self.at + self.used).copied().ok_or(DecodeError::Truncated)?;
        self.used += 1;
        Ok(w)
    }

    /// The literal dword when one of `codes` asks for it.
    fn literal(&mut self, codes: &[u16]) -> Result<u32> {
        if codes.contains(&LITERAL) { self.next() } else { Ok(0) }
    }
}

fn lookup(format: Format, code: u32) -> Result<Op> {
    Op::lookup(format, code as u16).ok_or(DecodeError::Unknown(format, code as u16))
}

fn source(format: Format, code: u16, literal: u32) -> Result<Operand> {
    Operand::from_code(code, literal).ok_or(DecodeError::Invalid(format, "a source field holds a reserved code"))
}

fn scalar(format: Format, code: u32) -> Result<Operand> {
    Operand::scalar(code as u8).ok_or(DecodeError::Invalid(format, "a scalar destination holds a reserved code"))
}

/// Decodes the instruction at dword `at`.
pub fn decode(code: &[u32], at: usize) -> Result<Inst> {
    let mut w = Words { code, at, used: 0 };
    let w0 = w.next()?;
    let (op, fields) = if w0 >> 31 == 0 {
        valu_short(&mut w, w0)?
    } else if w0 >> 30 == 0b10 {
        salu(&mut w, w0)?
    } else if w0 >> 24 == 0xCC {
        vop3p(&mut w, w0)?
    } else {
        match w0 >> 26 {
            0b11_1101 => smem(&mut w, w0)?,
            0b11_0101 => vop3(&mut w, w0)?,
            0b11_0010 => vintrp(w0)?,
            0b11_0110 => ds(&mut w, w0)?,
            0b11_0111 => flat(&mut w, w0)?,
            0b11_1000 => buf(&mut w, w0, false)?,
            0b11_1010 => buf(&mut w, w0, true)?,
            0b11_1100 => mimg(&mut w, w0)?,
            0b11_1110 => exp(&mut w, w0)?,
            top => return Err(DecodeError::Encoding(top as u8)),
        }
    };
    Ok(Inst { op, words: w.used as u8, fields })
}

fn salu(w: &mut Words<'_>, w0: u32) -> Result<(Op, Fields)> {
    let ssrc = |f: Format, code: u32, lit: u32| source(f, code as u16, lit);
    match w0 >> 23 {
        0x17F => Ok((lookup(Format::Sopp, bits(w0, 16, 7))?, Fields::Sopp { simm16: bits(w0, 0, 16) as u16 })),
        0x17E => {
            let op = lookup(Format::Sopc, bits(w0, 16, 7))?;
            let (c0, c1) = (bits(w0, 0, 8), bits(w0, 8, 8));
            let lit = w.literal(&[c0 as u16, c1 as u16])?;
            Ok((op, Fields::Sopc { src0: ssrc(Format::Sopc, c0, lit)?, src1: ssrc(Format::Sopc, c1, lit)? }))
        }
        0x17D => {
            let op = lookup(Format::Sop1, bits(w0, 8, 8))?;
            let c0 = bits(w0, 0, 8);
            let lit = w.literal(&[c0 as u16])?;
            Ok((op, Fields::Sop1 { sdst: scalar(Format::Sop1, bits(w0, 16, 7))?, src0: ssrc(Format::Sop1, c0, lit)? }))
        }
        _ if w0 >> 28 == 0b1011 => {
            let op = lookup(Format::Sopk, bits(w0, 23, 5))?;
            let imm32 = if op.has_imm32() { Some(w.next()?) } else { None };
            Ok((op, Fields::Sopk { sdst: scalar(Format::Sopk, bits(w0, 16, 7))?, simm16: bits(w0, 0, 16) as u16, imm32 }))
        }
        _ => {
            let op = lookup(Format::Sop2, bits(w0, 23, 7))?;
            let (c0, c1) = (bits(w0, 0, 8), bits(w0, 8, 8));
            let lit = w.literal(&[c0 as u16, c1 as u16])?;
            Ok((
                op,
                Fields::Sop2 {
                    sdst: scalar(Format::Sop2, bits(w0, 16, 7))?,
                    src0: ssrc(Format::Sop2, c0, lit)?,
                    src1: ssrc(Format::Sop2, c1, lit)?,
                },
            ))
        }
    }
}

fn smem(w: &mut Words<'_>, w0: u32) -> Result<(Op, Fields)> {
    let op = lookup(Format::Smem, bits(w0, 18, 8))?;
    let w1 = w.next()?;
    let soffset = bits(w1, 25, 7);
    Ok((
        op,
        Fields::Smem(Smem {
            sdata: bits(w0, 6, 7) as u8,
            sbase: (bits(w0, 0, 6) * 2) as u8,
            offset: sext(bits(w1, 0, 21), 21),
            soffset: if soffset == NULL { None } else { Some(scalar(Format::Smem, soffset)?) },
            glc: bit(w0, 16),
            dlc: bit(w0, 14),
        }),
    ))
}

/// The VCC-implied scalar operands of the short encodings, made explicit so every encoding reads alike.
pub(super) fn implied(op: Op, v: &mut Valu) {
    use Op::*;
    match op.format() {
        Format::Vopc => v.sdst = Some(if op.name().starts_with("v_cmpx") { Operand::ExecLo } else { Operand::VccLo }),
        Format::Vop2 if matches!(op, VCndmaskB32) => v.src[2] = Some(Operand::VccLo),
        Format::Vop2 if matches!(op, VAddCoCiU32 | VSubCoCiU32 | VSubrevCoCiU32) => {
            v.src[2] = Some(Operand::VccLo);
            v.sdst = Some(Operand::VccLo);
        }
        _ => {}
    }
}

/// VOP1, VOP2 and VOPC, with their DPP and SDWA forms.
fn valu_short(w: &mut Words<'_>, w0: u32) -> Result<(Op, Fields)> {
    let (format, op, vdst, vsrc1) = match w0 >> 25 {
        0x3E => (Format::Vopc, lookup(Format::Vopc, bits(w0, 17, 8))?, 0, Some(bits(w0, 9, 8) as u8)),
        0x3F => (Format::Vop1, lookup(Format::Vop1, bits(w0, 9, 8))?, bits(w0, 17, 8) as u8, None),
        opc => (Format::Vop2, lookup(Format::Vop2, opc)?, bits(w0, 17, 8) as u8, Some(bits(w0, 9, 8) as u8)),
    };
    let enc = match format {
        Format::Vopc => ValuEnc::Vopc,
        Format::Vop1 => ValuEnc::Vop1,
        _ => ValuEnc::Vop2,
    };
    let mut v = Valu { enc: Some(enc), vdst, ..Valu::default() };
    let src0 = bits(w0, 0, 9) as u16;
    let reads = if format == Format::Vop1 { op.sources().min(1) } else { 2 };
    if reads == 0 {
        // The console's compiler stores a hash in the fields of operand-free operations; the length still follows src0.
        if matches!(src0, LITERAL | DPP16 | DPP8 | DPP8_FI | SDWA) {
            w.next()?;
        }
        return Ok((op, Fields::Valu(v)));
    }
    if reads > 1 {
        v.src[1] = vsrc1.map(Operand::Vgpr);
    }
    match src0 {
        DPP16 | DPP8 | DPP8_FI | SDWA if op.has_k() => return Err(DecodeError::Invalid(format, "a constant form with DPP or SDWA")),
        DPP16 => {
            let d = w.next()?;
            v.src[0] = Some(Operand::Vgpr(bits(d, 0, 8) as u8));
            v.neg = u8::from(bit(d, 20)) | (u8::from(bit(d, 22)) << 1);
            v.abs = u8::from(bit(d, 21)) | (u8::from(bit(d, 23)) << 1);
            v.dpp = Some(Dpp::Row {
                ctrl: bits(d, 8, 9) as u16,
                fetch_inactive: bit(d, 18),
                bound_ctrl: bit(d, 19),
                bank_mask: bits(d, 24, 4) as u8,
                row_mask: bits(d, 28, 4) as u8,
            });
        }
        DPP8 | DPP8_FI => {
            let d = w.next()?;
            v.src[0] = Some(Operand::Vgpr(bits(d, 0, 8) as u8));
            v.dpp = Some(Dpp::Lanes { selectors: bits(d, 8, 24), fetch_inactive: src0 == DPP8_FI });
        }
        SDWA => {
            let d = w.next()?;
            let s0 = bits(d, 0, 8) as u16;
            v.src[0] = Some(if bit(d, 23) { source(format, s0, 0)? } else { Operand::Vgpr(s0 as u8) });
            if bit(d, 23) && s0 == LITERAL {
                return Err(DecodeError::Invalid(format, "SDWA takes no literal"));
            }
            if let (Some(s1), true) = (vsrc1, bit(d, 31)) {
                if reads > 1 {
                    v.src[1] = Some(source(format, s1.into(), 0)?);
                }
                if s1 == LITERAL as u8 {
                    return Err(DecodeError::Invalid(format, "SDWA takes no literal"));
                }
            }
            v.neg = u8::from(bit(d, 20)) | (u8::from(bit(d, 28)) << 1);
            v.abs = u8::from(bit(d, 21)) | (u8::from(bit(d, 29)) << 1);
            let mut s = Sdwa {
                dst_sel: 0,
                dst_unused: 0,
                src0_sel: bits(d, 16, 3) as u8,
                src0_sext: bit(d, 19),
                src1_sel: bits(d, 24, 3) as u8,
                src1_sext: bit(d, 27),
            };
            if format == Format::Vopc {
                if bit(d, 15) {
                    v.sdst = Some(scalar(format, bits(d, 8, 7))?);
                }
            } else {
                s.dst_sel = bits(d, 8, 3) as u8;
                s.dst_unused = bits(d, 11, 2) as u8;
                v.clamp = bit(d, 13);
                v.omod = bits(d, 14, 2) as u8;
            }
            v.sdwa = Some(s);
        }
        _ => {
            let lit = if op.has_k() || reads > 0 && src0 == LITERAL { w.next()? } else { 0 };
            if reads > 0 {
                v.src[0] = Some(source(format, src0, lit)?);
            }
            if op.has_k() {
                v.k = Some(lit);
            }
        }
    }
    if v.sdst.is_none() || format != Format::Vopc {
        implied(op, &mut v);
    }
    Ok((op, Fields::Valu(v)))
}

fn vop3(w: &mut Words<'_>, w0: u32) -> Result<(Op, Fields)> {
    let op = lookup(Format::Vop3, bits(w0, 16, 10))?;
    let w1 = w.next()?;
    let codes = [bits(w1, 0, 9) as u16, bits(w1, 9, 9) as u16, bits(w1, 18, 9) as u16];
    let n = op.sources();
    let lit = w.literal(if n == 0 { &codes } else { &codes[..n] })?;
    let mut v = Valu {
        enc: Some(ValuEnc::Vop3),
        vdst: bits(w0, 0, 8) as u8,
        clamp: bit(w0, 15),
        omod: bits(w1, 27, 2) as u8,
        neg: bits(w1, 29, 3) as u8,
        ..Valu::default()
    };
    for (i, &c) in codes[..n].iter().enumerate() {
        v.src[i] = Some(source(Format::Vop3, c, lit)?);
    }
    if op.vop3b() {
        v.sdst = Some(scalar(Format::Vop3, bits(w0, 8, 7))?);
    } else {
        v.abs = bits(w0, 8, 3) as u8;
        v.opsel = bits(w0, 11, 4) as u8;
    }
    if op.format() == Format::Vopc {
        // GFX10's CMPX writes EXEC whatever the destination field holds; `vdst` keeps the encoded bits.
        v.sdst = Some(if op.name().starts_with("v_cmpx") {
            Operand::ExecLo
        } else {
            Operand::scalar(v.vdst & 0x7F).expect("every 7-bit code is a scalar destination")
        });
    }
    Ok((op, Fields::Valu(v)))
}

fn vop3p(w: &mut Words<'_>, w0: u32) -> Result<(Op, Fields)> {
    let op = lookup(Format::Vop3p, bits(w0, 16, 7))?;
    let w1 = w.next()?;
    let codes = [bits(w1, 0, 9) as u16, bits(w1, 9, 9) as u16, bits(w1, 18, 9) as u16];
    let n = op.sources();
    let lit = w.literal(&codes[..n])?;
    let mut v = Valu {
        enc: Some(ValuEnc::Vop3p),
        vdst: bits(w0, 0, 8) as u8,
        neg_hi: bits(w0, 8, 3) as u8,
        opsel: bits(w0, 11, 3) as u8,
        opsel_hi: (bits(w1, 27, 2) | (bits(w0, 14, 1) << 2)) as u8,
        clamp: bit(w0, 15),
        neg: bits(w1, 29, 3) as u8,
        ..Valu::default()
    };
    for (i, &c) in codes[..n].iter().enumerate() {
        v.src[i] = Some(source(Format::Vop3p, c, lit)?);
    }
    Ok((op, Fields::Valu(v)))
}

fn vintrp(w0: u32) -> Result<(Op, Fields)> {
    let op = lookup(Format::Vintrp, bits(w0, 16, 2))?;
    Ok((
        op,
        Fields::Vintrp { vsrc: bits(w0, 0, 8) as u8, chan: bits(w0, 8, 2) as u8, attr: bits(w0, 10, 6) as u8, vdst: bits(w0, 18, 8) as u8 },
    ))
}

fn ds(w: &mut Words<'_>, w0: u32) -> Result<(Op, Fields)> {
    let op = lookup(Format::Ds, bits(w0, 18, 8))?;
    let w1 = w.next()?;
    Ok((
        op,
        Fields::Ds(Ds {
            offset0: bits(w0, 0, 8) as u8,
            offset1: bits(w0, 8, 8) as u8,
            gds: bit(w0, 17),
            addr: bits(w1, 0, 8) as u8,
            data0: bits(w1, 8, 8) as u8,
            data1: bits(w1, 16, 8) as u8,
            vdst: bits(w1, 24, 8) as u8,
        }),
    ))
}

fn buf(w: &mut Words<'_>, w0: u32, typed: bool) -> Result<(Op, Fields)> {
    let w1 = w.next()?;
    let (format, op) = if typed {
        (Format::Mtbuf, lookup(Format::Mtbuf, bits(w0, 16, 3) | (bits(w1, 21, 1) << 3))?)
    } else {
        (Format::Mubuf, lookup(Format::Mubuf, bits(w0, 18, 7) | (bits(w0, 25, 1) << 7))?)
    };
    let soffset = bits(w1, 24, 8) as u16;
    if soffset == LITERAL {
        return Err(DecodeError::Invalid(format, "a buffer offset takes no literal"));
    }
    Ok((
        op,
        Fields::Buf(Buf {
            offset: bits(w0, 0, 12) as u16,
            offen: bit(w0, 12),
            idxen: bit(w0, 13),
            glc: bit(w0, 14),
            dlc: bit(w0, 15),
            lds: !typed && bit(w0, 16),
            slc: bit(w1, 22),
            tfe: bit(w1, 23),
            vaddr: bits(w1, 0, 8) as u8,
            vdata: bits(w1, 8, 8) as u8,
            srsrc: (bits(w1, 16, 5) * 4) as u8,
            soffset: source(format, soffset, 0)?,
            format: typed.then(|| bits(w0, 19, 7) as u8),
        }),
    ))
}

fn mimg(w: &mut Words<'_>, w0: u32) -> Result<(Op, Fields)> {
    let op = lookup(Format::Mimg, bits(w0, 18, 7) | (bits(w0, 0, 1) << 7))?;
    let w1 = w.next()?;
    let extra = bits(w0, 1, 2);
    let mut vaddr = vec![bits(w1, 0, 8) as u8];
    for _ in 0..extra {
        vaddr.extend_from_slice(&w.next()?.to_le_bytes());
    }
    Ok((
        op,
        Fields::Mimg(Mimg {
            dmask: bits(w0, 8, 4) as u8,
            dim: bits(w0, 3, 3) as u8,
            unorm: bit(w0, 12),
            glc: bit(w0, 13),
            dlc: bit(w0, 7),
            slc: bit(w0, 25),
            r128: bit(w0, 15),
            tfe: bit(w0, 16),
            lwe: bit(w0, 17),
            a16: bit(w1, 30),
            d16: bit(w1, 31),
            vaddr,
            nsa: extra > 0,
            vdata: bits(w1, 8, 8) as u8,
            srsrc: (bits(w1, 16, 5) * 4) as u8,
            ssamp: (bits(w1, 21, 5) * 4) as u8,
        }),
    ))
}

fn exp(w: &mut Words<'_>, w0: u32) -> Result<(Op, Fields)> {
    let w1 = w.next()?;
    Ok((
        Op::Exp,
        Fields::Exp(Exp {
            enable: bits(w0, 0, 4) as u8,
            target: bits(w0, 4, 6) as u8,
            compr: bit(w0, 10),
            done: bit(w0, 11),
            valid_mask: bit(w0, 12),
            src: w1.to_le_bytes(),
        }),
    ))
}

fn flat(w: &mut Words<'_>, w0: u32) -> Result<(Op, Fields)> {
    let format = match bits(w0, 14, 2) {
        0 => Format::Flat,
        1 => Format::Scratch,
        2 => Format::Global,
        _ => return Err(DecodeError::Invalid(Format::Flat, "segment 3")),
    };
    let op = lookup(format, bits(w0, 18, 7))?;
    let w1 = w.next()?;
    let raw = bits(w0, 0, 12);
    let saddr = bits(w1, 16, 7);
    Ok((
        op,
        Fields::Flat(Flat {
            offset: if format == Format::Flat { raw as i16 } else { sext(raw, 12) as i16 },
            dlc: bit(w0, 12),
            lds: bit(w0, 13),
            glc: bit(w0, 16),
            slc: bit(w0, 17),
            addr: bits(w1, 0, 8) as u8,
            data: bits(w1, 8, 8) as u8,
            saddr: if format == Format::Flat || saddr == NULL || saddr == 0x7F { None } else { Some(scalar(format, saddr)?) },
            vdst: bits(w1, 24, 8) as u8,
        }),
    ))
}

/// Decodes a program from its start to its end, one instruction after another.
pub struct Decoder<'a> {
    code: &'a [u32],
    at: usize,
}

impl<'a> Decoder<'a> {
    pub fn new(code: &'a [u32]) -> Self {
        Decoder { code, at: 0 }
    }
}

impl Iterator for Decoder<'_> {
    /// The instruction's dword offset, and it or why it isn't one. After an error, decoding goes on at the next dword.
    type Item = (usize, Result<Inst>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.at >= self.code.len() {
            return None;
        }
        let at = self.at;
        let r = decode(self.code, at);
        self.at += r.as_ref().map_or(1, |i| usize::from(i.words));
        Some((at, r))
    }
}
