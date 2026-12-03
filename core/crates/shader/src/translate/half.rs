//! 16-bit integer VALU operations. A 16-bit source is the low half of its operand, or the high half where VOP3's
//! `opsel` picks it; an inline integer constant is its sign-extended 32 bits and an inline float its fp32 bits (LLVM's
//! `getInlineEncodingV216`: "integer encodings ... sign-extended 32-bit values", "for UI16 instructions: corresponding
//! single-precision float value"). A 16-bit result goes to the destination's low half, or its high half with `opsel`
//! bit 3, the other half kept (`Op::half_result`). `clamp` saturates the adds and subtractions; elsewhere it is refused,
//! as is SDWA.

use super::vector::read;
use super::{Ctx, Refusal, Result};
use crate::dxil::{BinOp, Pred, Value};
use crate::isa::{Op, Valu};

/// The 16-bit integer operations this module lowers.
pub(super) fn takes(op: Op) -> bool {
    use Op::*;
    matches!(
        op,
        VAddNcU16
            | VAddNcI16
            | VSubNcU16
            | VSubNcI16
            | VMulLoU16
            | VLshlrevB16
            | VLshrrevB16
            | VAshrrevI16
            | VMaxU16
            | VMaxI16
            | VMinU16
            | VMinI16
            | VMax3U16
            | VMax3I16
            | VMin3U16
            | VMin3I16
            | VMed3U16
            | VMed3I16
            | VMadU16
            | VMadI16
            | VMadU32U16
            | VMadI32I16
            | VSadU16
    )
}

pub(super) fn lower(cx: &mut Ctx<'_, '_>, op: Op, v: &Valu) -> Result<()> {
    if v.sdwa.is_some() {
        return Err(Refusal::Form(op, "SDWA on a 16-bit operation"));
    }
    let name = op.name();
    let saturates = matches!(op, Op::VAddNcU16 | Op::VAddNcI16 | Op::VSubNcU16 | Op::VSubNcI16);
    if (v.clamp && !saturates) || v.omod != 0 {
        return Err(Refusal::Form(op, "an integer clamp or output modifier"));
    }
    let signed = name.contains("i16");
    let s = |cx: &mut Ctx<'_, '_>, i| int16(cx, v, i, signed);
    let bin = |cx: &mut Ctx<'_, '_>, op, a, b| cx.b.bin(op, a, b);
    let r = match op {
        Op::VAddNcU16 | Op::VAddNcI16 | Op::VSubNcU16 | Op::VSubNcI16 => {
            let (a, b) = (s(cx, 0)?, s(cx, 1)?);
            let add = matches!(op, Op::VAddNcU16 | Op::VAddNcI16);
            let r = bin(cx, if add { BinOp::Add } else { BinOp::Sub }, a, b);
            if v.clamp {
                let (lo, hi) = if signed { (-0x8000, 0x7FFF) } else { (0, 0xFFFF) };
                let (lo, hi) = (cx.i32(lo), cx.i32(hi));
                let below = cx.b.cmp(Pred::ISlt, r, lo);
                let r = cx.b.select(below, lo, r);
                let above = cx.b.cmp(Pred::ISgt, r, hi);
                cx.b.select(above, hi, r)
            } else {
                r
            }
        }
        Op::VMulLoU16 => {
            let (a, b) = (s(cx, 0)?, s(cx, 1)?);
            bin(cx, BinOp::Mul, a, b)
        }
        Op::VLshlrevB16 | Op::VLshrrevB16 | Op::VAshrrevI16 => {
            let (n, x) = (int16(cx, v, 0, false)?, s(cx, 1)?);
            let k = cx.i32(15);
            let n = bin(cx, BinOp::And, n, k);
            let shift = match op {
                Op::VLshlrevB16 => BinOp::Shl,
                Op::VLshrrevB16 => BinOp::LShr,
                _ => BinOp::AShr,
            };
            bin(cx, shift, x, n)
        }
        Op::VMaxU16 | Op::VMaxI16 | Op::VMinU16 | Op::VMinI16 => {
            let (a, b) = (s(cx, 0)?, s(cx, 1)?);
            let max = name.starts_with("v_max");
            extreme(cx, max, a, b)
        }
        Op::VMax3U16 | Op::VMax3I16 | Op::VMin3U16 | Op::VMin3I16 => {
            let (a, b, c) = (s(cx, 0)?, s(cx, 1)?, s(cx, 2)?);
            let max = name.starts_with("v_max");
            let r = extreme(cx, max, a, b);
            extreme(cx, max, r, c)
        }
        Op::VMed3U16 | Op::VMed3I16 => {
            let (a, b, c) = (s(cx, 0)?, s(cx, 1)?, s(cx, 2)?);
            let low = extreme(cx, false, a, b);
            let high = extreme(cx, true, a, b);
            let r = extreme(cx, false, high, c);
            extreme(cx, true, low, r)
        }
        Op::VMadU16 | Op::VMadI16 => {
            let (a, b, c) = (s(cx, 0)?, s(cx, 1)?, s(cx, 2)?);
            let p = bin(cx, BinOp::Mul, a, b);
            bin(cx, BinOp::Add, p, c)
        }
        Op::VMadU32U16 | Op::VMadI32I16 | Op::VSadU16 => {
            if v.opsel & 8 != 0 {
                return Err(Refusal::Form(op, "the high half of a 32-bit result"));
            }
            let (a, b) = (s(cx, 0)?, s(cx, 1)?);
            let c = super::vector::int(cx, v, 2)?;
            let r = if op == Op::VSadU16 {
                let d = bin(cx, BinOp::Sub, a, b);
                let zero = cx.i32(0);
                let neg = bin(cx, BinOp::Sub, zero, d);
                let below = cx.b.cmp(Pred::ISlt, d, zero);
                cx.b.select(below, neg, d)
            } else {
                bin(cx, BinOp::Mul, a, b)
            };
            let r = bin(cx, BinOp::Add, r, c);
            cx.vdst(v.vdst, r);
            return Ok(());
        }
        _ => return Err(Refusal::Op(op)),
    };
    out16(cx, v, r);
    Ok(())
}

fn extreme(cx: &mut Ctx<'_, '_>, max: bool, a: Value, b: Value) -> Value {
    let first = cx.b.cmp(if max { Pred::ISgt } else { Pred::ISlt }, a, b);
    cx.b.select(first, a, b)
}

/// Source `i`'s 16 bits as an i32, zero- or sign-extended: its low half, or its high half where `opsel` picks it.
pub(super) fn int16(cx: &mut Ctx<'_, '_>, v: &Valu, i: usize, signed: bool) -> Result<Value> {
    if ((v.abs | v.neg) >> i) & 1 != 0 {
        return Err(Refusal::Form(cx.op, "float modifiers on an integer source"));
    }
    let x = read(cx, v, i)?;
    let x = if (v.opsel >> i) & 1 == 0 {
        let k = cx.i32(16);
        cx.b.bin(BinOp::Shl, x, k)
    } else {
        x
    };
    let k = cx.i32(16);
    Ok(cx.b.bin(if signed { BinOp::AShr } else { BinOp::LShr }, x, k))
}

/// Writes the low 16 bits of `x` to the destination's low half, or its high half where `opsel` bit 3 picks it, keeping
/// the other half; under SDWA, to the part its destination selection names.
pub(super) fn out16(cx: &mut Ctx<'_, '_>, v: &Valu, x: Value) {
    if cx.sdwa.is_some() {
        cx.vdst(v.vdst, x);
        return;
    }
    let old = cx.get(cx.vgpr(v.vdst));
    let high = v.opsel & 8 != 0;
    let k = cx.i32(0xFFFF);
    let x = cx.b.bin(BinOp::And, x, k);
    let x = if high {
        let k = cx.i32(16);
        cx.b.bin(BinOp::Shl, x, k)
    } else {
        x
    };
    let keep = cx.i32(if high { 0xFFFF } else { 0xFFFF_0000u32 as i32 as i64 });
    let kept = cx.b.bin(BinOp::And, old, keep);
    let r = cx.b.bin(BinOp::Or, x, kept);
    cx.vdst(v.vdst, r);
}
