//! The f16 VALU operations. An f16 source is the half `opsel` picks (the low one in VOP1 and VOP2), an inline float
//! constant being its half-precision value (LLVM's `getInlineEncodingV216`: "for F16 instructions: corresponding
//! half-precision float values in the LSBs, 0 in the MSBs"), with `abs` and `neg` on its sign bit. The host has no
//! 16-bit floats, so a value is widened to fp32 exactly, computed there and narrowed back to a half by the fp16
//! rounding the instruction runs under (`hwreg.rs`, known when the program is translated): to nearest even by one fp32
//! addition, a directed rounding in integer arithmetic; NaNs quieted with their payload's top bits kept. Rounding to
//! nearest even, one fp32 operation and that rounding give the correctly rounded half for addition, subtraction,
//! multiplication, division and square root (24 bits are at least 2 * 11 + 2); a fused multiply-add's sum is rounded to
//! odd in fp32 first (its error found exactly), which narrows correctly by every rounding, and under a directed
//! rounding so is an addition's or a subtraction's (a product of halves is exact). The transcendental ones are the
//! host's fp32 function, narrowed. fp16 denormals are kept: a program that flushes them is refused (`hwreg.rs`). The
//! result goes to a half of the destination as `half.rs`'s do; `clamp` saturates it; output modifiers are refused but
//! on `v_cvt_f32_f16`'s fp32 result. Under SDWA a source is the part it selects and the result goes to the part it
//! names.

use super::half::{int16, out16};
use super::hwreg::Round;
use super::vector::{acc_bits, read, source};
use super::{Ctx, RN, Refusal, Result};
use crate::dxil::{BinOp, CastOp, Pred, Value};
use crate::isa::{Op, Operand, Valu};

/// The f16 operations this module lowers.
pub(super) fn takes(op: Op) -> bool {
    let name = op.name();
    name.contains("f16")
        && !name.starts_with("v_cmp")
        && !name.contains("pkrtz")
        && !name.starts_with("v_pk_")
        && !name.contains("mix")
        && !name.starts_with("v_dot")
        && !name.starts_with("v_interp")
        && op != Op::VDivFixupF16
}

pub(super) fn lower(cx: &mut Ctx<'_, '_>, op: Op, v: &Valu) -> Result<()> {
    let name = op.name();
    let exact = matches!(
        name,
        "v_min_f16"
            | "v_max_f16"
            | "v_min3_f16"
            | "v_max3_f16"
            | "v_med3_f16"
            | "v_floor_f16"
            | "v_ceil_f16"
            | "v_trunc_f16"
            | "v_rndne_f16"
            | "v_frexp_mant_f16"
    );
    let rounds = !exact && !matches!(name, "v_cvt_f32_f16" | "v_pack_b32_f16") && !name.contains("16_f16");
    let round = if rounds { cx.round16()? } else { Round::NearestEven };
    let s = |cx: &mut Ctx<'_, '_>, i| src(cx, v, i);
    let r = match name {
        "v_add_f16" | "v_sub_f16" | "v_subrev_f16" if round != Round::NearestEven => {
            let (a, b) = (s(cx, 0)?, s(cx, 1)?);
            let (one, minus) = (cx.f32(1.0), cx.f32(-1.0));
            match name {
                "v_add_f16" => fma(cx, a, one, b, round),
                "v_sub_f16" => fma(cx, b, minus, a, round),
                _ => fma(cx, a, minus, b, round),
            }
        }
        "v_add_f16" | "v_sub_f16" | "v_subrev_f16" | "v_mul_f16" => {
            let (a, b) = (s(cx, 0)?, s(cx, 1)?);
            match name {
                "v_add_f16" => cx.b.bin(BinOp::Add, a, b),
                "v_sub_f16" => cx.b.bin(BinOp::Sub, a, b),
                "v_subrev_f16" => cx.b.bin(BinOp::Sub, b, a),
                _ => cx.b.bin(BinOp::Mul, a, b),
            }
        }
        "v_fma_f16" | "v_fmac_f16" | "v_fmamk_f16" | "v_fmaak_f16" => {
            let (a, b) = (s(cx, 0)?, s(cx, 1)?);
            let k = || v.k.map(|k| k & 0xFFFF).ok_or(Refusal::Form(op, "a missing constant"));
            let (a, b, c) = match name {
                "v_fma_f16" => (a, b, s(cx, 2)?),
                "v_fmac_f16" => {
                    if v.opsel & 0b1100 != 0 {
                        return Err(Refusal::Form(op, "a half-selected accumulator"));
                    }
                    let d = acc_bits(cx, v);
                    let m = cx.i32(0xFFFF);
                    let d = cx.b.bin(BinOp::And, d, m);
                    (a, b, widen(cx, d))
                }
                "v_fmamk_f16" => {
                    let k = cx.i32(k()?.into());
                    (a, widen(cx, k), b)
                }
                _ => {
                    let k = cx.i32(k()?.into());
                    (a, b, widen(cx, k))
                }
            };
            fma(cx, a, b, c, round)
        }
        "v_min_f16" | "v_max_f16" => {
            let (a, b) = (s(cx, 0)?, s(cx, 1)?);
            if name == "v_min_f16" { min(cx, a, b) } else { max(cx, a, b) }
        }
        "v_min3_f16" | "v_max3_f16" | "v_med3_f16" => {
            let (a, b, c) = (s(cx, 0)?, s(cx, 1)?, s(cx, 2)?);
            match name {
                "v_min3_f16" | "v_max3_f16" => {
                    let f = if name == "v_min3_f16" { min } else { max };
                    let t = f(cx, a, b);
                    f(cx, t, c)
                }
                _ => {
                    let lo = min(cx, a, b);
                    let hi = max(cx, a, b);
                    let t = min(cx, hi, c);
                    max(cx, lo, t)
                }
            }
        }
        "v_ldexp_f16" => {
            let a = s(cx, 0)?;
            let n = bits(cx, v, 1, false)?;
            let k = cx.i32(16);
            let n = cx.b.bin(BinOp::Shl, n, k);
            let n = cx.b.bin(BinOp::AShr, n, k);
            let (lo, hi) = (cx.i32(-64), cx.i32(64));
            let n = cx.op_call("dx.op.binary.i32", 37, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[n, lo]);
            let n = cx.op_call("dx.op.binary.i32", 38, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[n, hi]);
            let bias = cx.i32(127);
            let e = cx.b.bin(BinOp::Add, n, bias);
            let k = cx.i32(23);
            let e = cx.b.bin(BinOp::Shl, e, k);
            let p = cx.bitcast(e, cx.t.f32);
            cx.b.bin(BinOp::Mul, a, p)
        }
        "v_rcp_f16" => {
            let a = s(cx, 0)?;
            let one = cx.f32(1.0);
            cx.b.bin(BinOp::SDiv, one, a)
        }
        "v_sqrt_f16" | "v_rsq_f16" | "v_log_f16" | "v_exp_f16" | "v_floor_f16" | "v_ceil_f16" | "v_trunc_f16" | "v_rndne_f16" => {
            let a = s(cx, 0)?;
            let code = match name {
                "v_sqrt_f16" => 24,
                "v_rsq_f16" => 25,
                "v_log_f16" => 23,
                "v_exp_f16" => 21,
                "v_floor_f16" => 27,
                "v_ceil_f16" => 28,
                "v_trunc_f16" => 29,
                _ => 26,
            };
            unary(cx, code, a)
        }
        "v_fract_f16" => {
            let a = s(cx, 0)?;
            let floor = unary(cx, 27, a);
            cx.b.bin(BinOp::Sub, a, floor)
        }
        "v_sin_f16" | "v_cos_f16" => {
            let a = s(cx, 0)?;
            let k = cx.f32(std::f32::consts::TAU);
            let rad = cx.b.bin(BinOp::Mul, a, k);
            unary(cx, if name == "v_sin_f16" { 13 } else { 12 }, rad)
        }
        "v_frexp_mant_f16" => {
            let a = s(cx, 0)?;
            let b = cx.bitcast(a, cx.t.i32);
            let (k, exp, zero) = (cx.i32(0x7F80_0000), cx.i32(0x7FFF_FFFF), cx.i32(0));
            let e = cx.b.bin(BinOp::And, b, k);
            let special = cx.b.cmp(Pred::IEq, e, k);
            let magnitude = cx.b.bin(BinOp::And, b, exp);
            let is_zero = cx.b.cmp(Pred::IEq, magnitude, zero);
            let keep = cx.b.bin(BinOp::Or, special, is_zero);
            let m = cx.i32(0x807F_FFFFu32 as i32 as i64);
            let mant = cx.b.bin(BinOp::And, b, m);
            let half = cx.i32(0x3F00_0000);
            let mant = cx.b.bin(BinOp::Or, mant, half);
            let r = cx.b.select(keep, b, mant);
            cx.bitcast(r, cx.t.f32)
        }
        "v_frexp_exp_i16_f16" => {
            let a = s(cx, 0)?;
            let b = cx.bitcast(a, cx.t.i32);
            let k = cx.i32(23);
            let e = cx.b.bin(BinOp::LShr, b, k);
            let m = cx.i32(0xFF);
            let e = cx.b.bin(BinOp::And, e, m);
            let bias = cx.i32(126);
            let r = cx.b.bin(BinOp::Sub, e, bias);
            let (zero, max) = (cx.i32(0), cx.i32(0xFF));
            let none = cx.b.cmp(Pred::IEq, e, zero);
            let special = cx.b.cmp(Pred::IEq, e, max);
            let none = cx.b.bin(BinOp::Or, none, special);
            let r = cx.b.select(none, zero, r);
            return int_out(cx, v, r);
        }
        "v_cvt_f16_u16" | "v_cvt_f16_i16" => {
            let signed = name == "v_cvt_f16_i16";
            let x = int16(cx, v, 0, signed)?;
            cx.b.cast(if signed { CastOp::SIToFP } else { CastOp::UIToFP }, x, cx.t.f32)
        }
        "v_cvt_u16_f16" | "v_cvt_i16_f16" => {
            let a = s(cx, 0)?;
            let r = to_int16(cx, a, name == "v_cvt_i16_f16");
            return int_out(cx, v, r);
        }
        "v_cvt_norm_i16_f16" | "v_cvt_norm_u16_f16" => {
            let a = s(cx, 0)?;
            let r = norm(cx, a, name == "v_cvt_norm_i16_f16");
            return int_out(cx, v, r);
        }
        "v_cvt_pknorm_i16_f16" | "v_cvt_pknorm_u16_f16" => {
            let signed = name == "v_cvt_pknorm_i16_f16";
            let (a, b) = (s(cx, 0)?, s(cx, 1)?);
            let (lo, hi) = (norm(cx, a, signed), norm(cx, b, signed));
            return packed(cx, v, op, lo, hi);
        }
        "v_pack_b32_f16" => {
            let (lo, hi) = (bits(cx, v, 0, true)?, bits(cx, v, 1, true)?);
            return packed(cx, v, op, lo, hi);
        }
        "v_cvt_f16_f32" => super::vector::f(cx, v, 0)?,
        "v_cvt_f32_f16" => {
            let a = s(cx, 0)?;
            if v.opsel & 8 != 0 {
                return Err(Refusal::Form(op, "the high half of a 32-bit result"));
            }
            return super::vector::fout(cx, v, a);
        }
        _ => return Err(Refusal::Op(op)),
    };
    if v.omod != 0 {
        return Err(Refusal::Form(op, "an output modifier on a 16-bit result"));
    }
    let r = if v.clamp { cx.op_call("dx.op.unary.f32", 7, cx.t.f32, &[cx.t.f32], RN, &[r]) } else { r };
    let h = narrow(cx, r, round);
    out16(cx, v, h);
    Ok(())
}

/// Writes a 16-bit integer result; `clamp` there is refused.
fn int_out(cx: &mut Ctx<'_, '_>, v: &Valu, r: Value) -> Result<()> {
    if v.clamp || v.omod != 0 {
        return Err(Refusal::Form(cx.op, "an integer clamp or output modifier"));
    }
    out16(cx, v, r);
    Ok(())
}

/// Writes two 16-bit results packed into the whole destination, `lo` in the low half.
fn packed(cx: &mut Ctx<'_, '_>, v: &Valu, op: Op, lo: Value, hi: Value) -> Result<()> {
    if v.clamp || v.omod != 0 || v.opsel & 8 != 0 {
        return Err(Refusal::Form(op, "a clamp, an output modifier or a high half on a packed result"));
    }
    let m = cx.i32(0xFFFF);
    let lo = cx.b.bin(BinOp::And, lo, m);
    let k = cx.i32(16);
    let hi = cx.b.bin(BinOp::Shl, hi, k);
    let r = cx.b.bin(BinOp::Or, lo, hi);
    cx.vdst(v.vdst, r);
    Ok(())
}

/// Source `i`'s half bits (an i32, zero-extended): the half `opsel` picks, an inline float as its half, with `abs` and
/// `neg` on the sign bit where `float` (and refused otherwise).
pub(super) fn bits(cx: &mut Ctx<'_, '_>, v: &Valu, i: usize, float: bool) -> Result<Value> {
    let x = match source(cx, v, i)? {
        Operand::Float(f) => cx.i32(f.half_bits().into()),
        _ => read(cx, v, i)?,
    };
    let x = if (v.opsel >> i) & 1 != 0 {
        let k = cx.i32(16);
        cx.b.bin(BinOp::LShr, x, k)
    } else {
        x
    };
    let m = cx.i32(0xFFFF);
    let mut x = cx.b.bin(BinOp::And, x, m);
    let (abs, neg) = ((v.abs >> i) & 1 != 0, (v.neg >> i) & 1 != 0);
    if (abs || neg) && !float {
        return Err(Refusal::Form(cx.op, "float modifiers on an integer source"));
    }
    if abs {
        let m = cx.i32(0x7FFF);
        x = cx.b.bin(BinOp::And, x, m);
    }
    if neg {
        let m = cx.i32(0x8000);
        x = cx.b.bin(BinOp::Xor, x, m);
    }
    Ok(x)
}

/// Source `i` as an f16 widened to fp32.
pub(super) fn src(cx: &mut Ctx<'_, '_>, v: &Valu, i: usize) -> Result<Value> {
    let h = bits(cx, v, i, true)?;
    Ok(widen(cx, h))
}

/// The fp32 value of half bits `h` (an i32 holding them in its low 16 bits), exactly: the host's conversion, which D3D
/// makes exact for every finite half (a denormal becoming a normal float), with a NaN's bits put back as they were, as
/// D3D leaves the payload a conversion gives open. A constant converts here.
pub(super) fn widen(cx: &mut Ctx<'_, '_>, h: Value) -> Value {
    if let Some(k) = cx.b.module.int_value(h) {
        return cx.f32(half_value(k as u16));
    }
    let r = cx.op_call("dx.op.legacyF16ToF32", 131, cx.t.f32, &[cx.t.i32], RN, &[h]);
    let nan = cx.b.cmp(Pred::FUno, r, r);
    let (k16, k3, inf) = (cx.i32(16), cx.i32(3), cx.i32(0x7F80_0000));
    let bits = cx.b.bin(BinOp::Shl, h, k16);
    let bits = cx.b.bin(BinOp::AShr, bits, k3);
    let bits = cx.b.bin(BinOp::Or, bits, inf);
    let bits = cx.bitcast(bits, cx.t.f32);
    cx.b.select(nan, bits, r)
}

/// The value of half bits `h`.
pub(super) fn half_value(h: u16) -> f32 {
    let sign = u32::from(h & 0x8000) << 16;
    let (e, m) = (u32::from(h >> 10 & 31), u32::from(h & 0x3FF));
    let magnitude = match e {
        0 => m as f32 / 16_777_216.0,
        31 => f32::from_bits(0x7F80_0000 | m << 13),
        _ => f32::from_bits((e + 112) << 23 | m << 13),
    };
    f32::from_bits(magnitude.to_bits() | sign)
}

/// fp32 `x` rounded to a half by `round`, as bits in an i32. A NaN stays a NaN, quieted, with its payload's top 9 bits.
pub(super) fn narrow(cx: &mut Ctx<'_, '_>, x: Value, round: Round) -> Value {
    let k = |cx: &mut Ctx<'_, '_>, x: i64| cx.i32(x);
    let b = cx.bitcast(x, cx.t.i32);
    let k16 = k(cx, 16);
    let sign = cx.b.bin(BinOp::LShr, b, k16);
    let m = k(cx, 0x8000);
    let sign = cx.b.bin(BinOp::And, sign, m);
    let m = k(cx, 0x7FFF_FFFF);
    let a = cx.b.bin(BinOp::And, b, m);
    let k13 = k(cx, 13);
    let payload = cx.b.bin(BinOp::LShr, a, k13);
    let m = k(cx, 0x1FF);
    let payload = cx.b.bin(BinOp::And, payload, m);
    let quiet = k(cx, 0x7E00);
    let nan = cx.b.bin(BinOp::Or, quiet, payload);
    let zero = k(cx, 0);
    let h = match round {
        Round::NearestEven => nearest_even(cx, a),
        Round::Up => {
            let away = cx.b.cmp(Pred::IEq, sign, zero);
            directed(cx, a, Some(away))
        }
        Round::Down => {
            let away = cx.b.cmp(Pred::INe, sign, zero);
            directed(cx, a, Some(away))
        }
        Round::Zero => directed(cx, a, None),
    };
    let k_nan = k(cx, 0x7F80_0000);
    let is_nan = cx.b.cmp(Pred::IUgt, a, k_nan);
    let h = cx.b.select(is_nan, nan, h);
    cx.b.bin(BinOp::Or, h, sign)
}

/// `a`, the bits of a positive fp32, rounded to nearest even to a half's bits (a NaN's are the caller's). Adding
/// `1.5 * 2^(e + 13)`, `e` its exponent but at least the halves' smallest (-14), puts it in a binade whose unit is a half's
/// at its exponent, so the host's addition, which D3D rounds to nearest even, rounds it as a half would; the sum's bits
/// less the constant's count those units, a carry into the next binade, or past the largest half to infinity, among
/// them. From 2^16 up it is infinity.
fn nearest_even(cx: &mut Ctx<'_, '_>, a: Value) -> Value {
    let k = |cx: &mut Ctx<'_, '_>, x: i64| cx.i32(x);
    let m = k(cx, 0x7F80_0000);
    let e = cx.b.bin(BinOp::And, a, m);
    let smallest = k(cx, 113 << 23);
    let e = cx.op_call("dx.op.binary.i32", 39, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[e, smallest]);
    let up = k(cx, 13 << 23 | 0x40_0000);
    let c = cx.b.bin(BinOp::Add, e, up);
    let (x, cf) = (cx.bitcast(a, cx.t.f32), cx.bitcast(c, cx.t.f32));
    let s = cx.b.bin(BinOp::Add, x, cf);
    let s = cx.bitcast(s, cx.t.i32);
    let units = cx.b.bin(BinOp::Sub, s, c);
    let k13 = k(cx, 13);
    let e = cx.b.bin(BinOp::LShr, e, k13);
    let h = cx.b.bin(BinOp::Add, e, units);
    let bias = k(cx, 113 << 10);
    let h = cx.b.bin(BinOp::Sub, h, bias);
    let (past, inf) = (k(cx, 0x4780_0000), k(cx, 0x7C00));
    let is_big = cx.b.cmp(Pred::IUge, a, past);
    cx.b.select(is_big, inf, h)
}

/// `a`, the bits of a positive fp32, rounded to a half's bits toward zero, or away from it where `away`: a finite one
/// past the largest half becomes infinity going away and the largest half otherwise (a NaN's are the caller's).
fn directed(cx: &mut Ctx<'_, '_>, a: Value, away: Option<Value>) -> Value {
    let k = |cx: &mut Ctx<'_, '_>, x: i64| cx.i32(x);
    let (one, zero) = (k(cx, 1), k(cx, 0));
    let r = match away {
        Some(away) => {
            let all = k(cx, 0x1FFF);
            let bias = cx.b.select(away, all, zero);
            cx.b.bin(BinOp::Add, a, bias)
        }
        None => a,
    };
    let rebias = k(cx, 0x3800_0000);
    let r = cx.b.bin(BinOp::Sub, r, rebias);
    let k13 = k(cx, 13);
    let normal = cx.b.bin(BinOp::LShr, r, k13);
    let k23 = k(cx, 23);
    let e = cx.b.bin(BinOp::LShr, a, k23);
    let m = k(cx, 0x7F_FFFF);
    let mant = cx.b.bin(BinOp::And, a, m);
    let implicit = k(cx, 0x80_0000);
    let mant = cx.b.bin(BinOp::Or, mant, implicit);
    let k126 = k(cx, 126);
    let shift = cx.b.bin(BinOp::Sub, k126, e);
    let k31 = k(cx, 31);
    let shift = cx.op_call("dx.op.binary.i32", 38, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[shift, k31]);
    let q = cx.b.bin(BinOp::LShr, mant, shift);
    let tiny = match away {
        Some(away) => {
            let unit = cx.b.bin(BinOp::Shl, one, shift);
            let below = cx.b.bin(BinOp::Sub, unit, one);
            let rest = cx.b.bin(BinOp::And, mant, below);
            let inexact = cx.b.cmp(Pred::INe, rest, zero);
            let nonzero = cx.b.cmp(Pred::INe, a, zero);
            let up = cx.b.bin(BinOp::And, away, inexact);
            let up = cx.b.bin(BinOp::And, up, nonzero);
            let up = cx.zext(up, cx.t.i32);
            cx.b.bin(BinOp::Add, q, up)
        }
        None => q,
    };
    let (k_nan, k_normal, inf) = (k(cx, 0x7F80_0000), k(cx, 0x3880_0000), k(cx, 0x7C00));
    let is_inf = cx.b.cmp(Pred::IUge, a, k_nan);
    let largest = k(cx, 0x7BFF);
    let largest = cx.b.select(is_inf, inf, largest);
    let past = k(cx, 0x4780_0000);
    let (limit, big) = match away {
        Some(away) => {
            let over = k(cx, 0x477F_E001);
            (cx.b.select(away, over, past), cx.b.select(away, inf, largest))
        }
        None => (past, largest),
    };
    let is_normal = cx.b.cmp(Pred::IUge, a, k_normal);
    let h = cx.b.select(is_normal, normal, tiny);
    let is_big = cx.b.cmp(Pred::IUge, a, limit);
    cx.b.select(is_big, big, h)
}

/// `a * b + c` of fp32 values widened from halves, its sum rounded to odd: `a * b` is exact (22 bits), the sum's
/// rounding error is found exactly (Knuth's two-sum, every term far above fp32's denormals), and an inexact sum with an
/// even last bit steps one unit toward the error. A sum that is infinite or a NaN has a NaN error, so it never steps. Narrowing that rounds, by any rounding, as narrowing the exact value
/// would. An exact zero sum takes the sign `round` gives it ([`zero_sign`]).
pub(super) fn fma(cx: &mut Ctx<'_, '_>, a: Value, b: Value, c: Value, round: Round) -> Value {
    let p = cx.b.bin(BinOp::Mul, a, b);
    let s = cx.b.bin(BinOp::Add, p, c);
    let bb = cx.b.bin(BinOp::Sub, s, p);
    let back = cx.b.bin(BinOp::Sub, s, bb);
    let ep = cx.b.bin(BinOp::Sub, p, back);
    let ec = cx.b.bin(BinOp::Sub, c, bb);
    let err = cx.b.bin(BinOp::Add, ep, ec);
    let bits = cx.bitcast(s, cx.t.i32);
    let (one, zero) = (cx.i32(1), cx.i32(0));
    let last = cx.b.bin(BinOp::And, bits, one);
    let even = cx.b.cmp(Pred::IEq, last, zero);
    let fz = cx.f32(0.0);
    let inexact = cx.b.cmp(Pred::FOne, err, fz);
    let step = cx.b.bin(BinOp::And, even, inexact);
    let err_bits = cx.bitcast(err, cx.t.i32);
    let signs = cx.b.bin(BinOp::Xor, bits, err_bits);
    let away = cx.b.cmp(Pred::ISge, signs, zero);
    let minus = cx.i32(-1);
    let delta = cx.b.select(away, one, minus);
    let delta = cx.b.select(step, delta, zero);
    let bits = cx.b.bin(BinOp::Add, bits, delta);
    let r = cx.bitcast(bits, cx.t.f32);
    zero_sign(cx, r, [a, b, c], round)
}

/// `s`, the result of `a * b + c`, with an exact zero's sign as IEEE 754 gives it under `round`: toward -infinity a
/// zero sum is -0 unless both its terms are +0, under every other rounding +0 unless both are -0, which the host's
/// sum already is.
pub(super) fn zero_sign(cx: &mut Ctx<'_, '_>, s: Value, [a, b, c]: [Value; 3], round: Round) -> Value {
    if round != Round::Down {
        return s;
    }
    let [a, b, c] = [a, b, c].map(|x| cx.bitcast(x, cx.t.i32));
    let product = cx.b.bin(BinOp::Xor, a, b);
    let negative = cx.b.bin(BinOp::Or, product, c);
    let m = cx.i32(i32::MIN.into());
    let negative = cx.b.bin(BinOp::And, negative, m);
    let bits = cx.bitcast(s, cx.t.i32);
    let signed = cx.b.bin(BinOp::Or, bits, negative);
    let z = cx.f32(0.0);
    let is_zero = cx.b.cmp(Pred::FOeq, s, z);
    let bits = cx.b.select(is_zero, signed, bits);
    cx.bitcast(bits, cx.t.f32)
}

/// The smaller of fp32 `a` and `b`, -0 below +0 as on the console (the host's `FMin` may take either zero).
pub(super) fn min(cx: &mut Ctx<'_, '_>, a: Value, b: Value) -> Value {
    zeros(cx, BinOp::Or, 36, a, b)
}

/// The larger of fp32 `a` and `b`, +0 above -0.
pub(super) fn max(cx: &mut Ctx<'_, '_>, a: Value, b: Value) -> Value {
    zeros(cx, BinOp::And, 35, a, b)
}

/// `FMin` or `FMax` of `a` and `b`, but for two zeros their bits combined by `sign`, so a zero of each sign gives -0 by
/// `Or` and +0 by `And`. Two zeros are told by their bits, not by `fcmp oeq`: WARP, given `a == b` for the constants -0
/// and +0, takes one for the other in what the comparison selects, which gave -0 for `v_pk_max_f16 -0, 0` once the
/// operands folded to constants (#484).
fn zeros(cx: &mut Ctx<'_, '_>, sign: BinOp, code: i64, a: Value, b: Value) -> Value {
    let r = binary(cx, code, a, b);
    let (x, y) = (cx.bitcast(a, cx.t.i32), cx.bitcast(b, cx.t.i32));
    let either = cx.b.bin(BinOp::Or, x, y);
    let magnitude = cx.i32(i32::MAX.into());
    let either = cx.b.bin(BinOp::And, either, magnitude);
    let zero = cx.i32(0);
    let zeros = cx.b.cmp(Pred::IEq, either, zero);
    let both = cx.b.bin(sign, x, y);
    let both = cx.bitcast(both, cx.t.f32);
    cx.b.select(zeros, both, r)
}

fn unary(cx: &mut Ctx<'_, '_>, code: i64, x: Value) -> Value {
    cx.op_call("dx.op.unary.f32", code, cx.t.f32, &[cx.t.f32], RN, &[x])
}

fn binary(cx: &mut Ctx<'_, '_>, code: i64, a: Value, b: Value) -> Value {
    cx.op_call("dx.op.binary.f32", code, cx.t.f32, &[cx.t.f32, cx.t.f32], RN, &[a, b])
}

/// fp32 `a` truncated to a signed or unsigned short, saturating, a NaN giving 0.
fn to_int16(cx: &mut Ctx<'_, '_>, a: Value, signed: bool) -> Value {
    let (lo, hi) = if signed { (-32768.0, 32767.0) } else { (0.0, 65535.0) };
    let (lo, hi) = (cx.f32(lo), cx.f32(hi));
    let x = binary(cx, 35, a, lo);
    let x = binary(cx, 36, x, hi);
    let x = cx.b.cast(CastOp::FPToSI, x, cx.t.i32);
    let nan = cx.b.cmp(Pred::FUno, a, a);
    let zero = cx.i32(0);
    cx.b.select(nan, zero, x)
}

/// fp32 `a` as a normalized short: clamped to [-1, 1] (or [0, 1]), scaled by 32767 (or 65535) and rounded to nearest
/// even, as `v_cvt_pknorm_i16_f32` does.
fn norm(cx: &mut Ctx<'_, '_>, a: Value, signed: bool) -> Value {
    let (lo, scale) = if signed { (-1.0, 32767.0) } else { (0.0, 65535.0) };
    let (lo, hi, scale) = (cx.f32(lo), cx.f32(1.0), cx.f32(scale));
    let x = binary(cx, 35, a, lo);
    let x = binary(cx, 36, x, hi);
    let x = cx.b.bin(BinOp::Mul, x, scale);
    let x = unary(cx, 26, x);
    cx.b.cast(CastOp::FPToSI, x, cx.t.i32)
}

/// `v_cmp_class_f16`: whether `h`'s class (as `vector::class` numbers them) is in the mask.
pub(super) fn class(cx: &mut Ctx<'_, '_>, h: Value, mask: Value) -> Value {
    let k = |cx: &mut Ctx<'_, '_>, x: i64| cx.i32(x);
    let (k10, k15, k31, k9, zero, one) = (k(cx, 10), k(cx, 15), k(cx, 31), k(cx, 9), k(cx, 0), k(cx, 1));
    let e = cx.b.bin(BinOp::LShr, h, k10);
    let e = cx.b.bin(BinOp::And, e, k31);
    let m = k(cx, 0x3FF);
    let mant = cx.b.bin(BinOp::And, h, m);
    let neg = cx.b.bin(BinOp::LShr, h, k15);
    let neg = cx.b.bin(BinOp::And, neg, one);
    let neg = cx.b.cmp(Pred::INe, neg, zero);
    let e_max = cx.b.cmp(Pred::IEq, e, k31);
    let e_zero = cx.b.cmp(Pred::IEq, e, zero);
    let m_zero = cx.b.cmp(Pred::IEq, mant, zero);
    let quiet = cx.b.bin(BinOp::LShr, mant, k9);
    let pick = |cx: &mut Ctx<'_, '_>, c: Value, a: i64, b: i64| {
        let (a, b) = (cx.i32(a), cx.i32(b));
        cx.b.select(c, a, b)
    };
    let normal = pick(cx, neg, 3, 8);
    let denorm = pick(cx, neg, 4, 7);
    let zero_c = pick(cx, neg, 5, 6);
    let inf = pick(cx, neg, 2, 9);
    let small = cx.b.select(m_zero, zero_c, denorm);
    let r = cx.b.select(e_zero, small, normal);
    let special = cx.b.select(m_zero, inf, quiet);
    let r = cx.b.select(e_max, special, r);
    let bit = cx.b.bin(BinOp::Shl, one, r);
    let hit = cx.b.bin(BinOp::And, bit, mask);
    cx.b.cmp(Pred::INe, hit, zero)
}
