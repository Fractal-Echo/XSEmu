//! Packed math (VOP3P, and VOP2's `v_pk_fmac_f16`): one operation on the low halves and one on the high halves of its
//! sources, the low result in the destination's low half and the high one in its high half. Each source's half for the
//! low result is the one `opsel` picks and for the high result the one `opsel_hi` picks; `neg` and `neg_hi` negate
//! an f16 source's half for each result, and are refused on an integer operation. A constant is a dword with two
//! halves: an inline integer its sign-extended 32 bits, an inline float an f16 operation's half in the low half and 0 in
//! the high one, and an integer operation's fp32 bits (LLVM's `getInlineEncodingV216`). An f16 half is computed as
//! `f16.rs` computes one and `clamp` saturates it; `clamp` on the integer adds and subtractions saturates too.
//!
//! `v_fma_mix_f32`, `v_fma_mixlo_f16` and `v_fma_mixhi_f16` take each source as an fp32 register, or where `opsel_hi`
//! sets its bit as the f16 half `opsel` picks, an inline float then a dword as a packed f16 operation's is (its half in
//! the low half, as ACO types a mix source `opsel_hi` marks 16-bit); `neg_hi` is their `abs`. The fused multiply-add is
//! the host's `FMad`, as `v_fma_f32`'s is; mixlo and mixhi narrow their sum by the fp16 rounding and write it to the
//! low or high half, keeping the other. Under a directed rounding the sum is rounded to odd first, so it narrows as
//! the exact one would: in fp32 by `f16.rs`'s fused multiply-add when all three sources are halves, else in fp64
//! ([`odd`]).

use super::f16::{fma, max, min, narrow, widen, zero_sign};
use super::hwreg::Round;
use super::vector::{read, source};
use super::{Ctx, RN, Refusal, Result};
use crate::dxil::{BinOp, CastOp, Pred, Value};
use crate::isa::{Op, Operand, Valu, ValuEnc};

pub(super) fn takes(op: Op) -> bool {
    let name = op.name();
    name.starts_with("v_pk_") || name.starts_with("v_fma_mix")
}

pub(super) fn lower(cx: &mut Ctx<'_, '_>, op: Op, v: &Valu) -> Result<()> {
    let name = op.name();
    if cx.sdwa.is_some() {
        return Err(Refusal::Form(op, "SDWA on packed halves"));
    }
    if name.starts_with("v_fma_mix") {
        return mix(cx, op, v);
    }
    let float = name.ends_with("_f16");
    let stem = name.strip_prefix("v_pk_").ok_or(Refusal::Op(op))?;
    let round = if float && !matches!(stem, "min_f16" | "max_f16") { cx.round16()? } else { Round::NearestEven };
    let n = op.sources();
    if !float && (v.neg | v.neg_hi) != 0 {
        return Err(Refusal::Form(op, "negated integer halves"));
    }
    let saturates = matches!(stem, "add_u16" | "add_i16" | "sub_u16" | "sub_i16");
    if v.clamp && !float && !saturates {
        return Err(Refusal::Form(op, "an integer clamp"));
    }
    let (opsel, opsel_hi) = if v.enc == Some(ValuEnc::Vop3p) { (v.opsel, v.opsel_hi) } else { (0, 0b111) };
    let mut words = Vec::with_capacity(n);
    for i in 0..n {
        let w = match source(cx, v, i)? {
            Operand::Float(f) if float => cx.i32(f.half_bits().into()),
            _ => read(cx, v, i)?,
        };
        words.push(w);
    }
    let mut out = [cx.i32(0); 2];
    for (part, picks, negs) in [(0, opsel, v.neg), (1, opsel_hi, v.neg_hi)] {
        let signed = stem.ends_with("i16");
        let halves: Vec<Value> = (0..n)
            .map(|i| {
                let high = (picks >> i) & 1 != 0;
                let k = cx.i32(if high { 0 } else { 16 });
                let x = cx.b.bin(BinOp::Shl, words[i], k);
                let k = cx.i32(16);
                let x = cx.b.bin(if signed && !float { BinOp::AShr } else { BinOp::LShr }, x, k);
                if float && (negs >> i) & 1 != 0 {
                    let m = cx.i32(0x8000);
                    cx.b.bin(BinOp::Xor, x, m)
                } else {
                    x
                }
            })
            .collect();
        out[part] = if float {
            let acc = (stem == "fmac_f16").then(|| {
                let d = cx.get(cx.vgpr(v.vdst));
                let k = cx.i32(16 * part as i64);
                let d = cx.b.bin(BinOp::LShr, d, k);
                let m = cx.i32(0xFFFF);
                cx.b.bin(BinOp::And, d, m)
            });
            let s: Vec<Value> = halves.iter().chain(acc.iter()).map(|&h| widen(cx, h)).collect();
            let r = match stem {
                "add_f16" if round != Round::NearestEven => {
                    let one = cx.f32(1.0);
                    fma(cx, s[0], one, s[1], round)
                }
                "add_f16" => cx.b.bin(BinOp::Add, s[0], s[1]),
                "mul_f16" => cx.b.bin(BinOp::Mul, s[0], s[1]),
                "fma_f16" | "fmac_f16" => fma(cx, s[0], s[1], s[2], round),
                "min_f16" => min(cx, s[0], s[1]),
                "max_f16" => max(cx, s[0], s[1]),
                _ => return Err(Refusal::Op(op)),
            };
            let r = if v.clamp { cx.op_call("dx.op.unary.f32", 7, cx.t.f32, &[cx.t.f32], RN, &[r]) } else { r };
            narrow(cx, r, round)
        } else {
            integer(cx, op, stem, &halves, v.clamp)?
        };
    }
    let m = cx.i32(0xFFFF);
    let lo = cx.b.bin(BinOp::And, out[0], m);
    let k = cx.i32(16);
    let hi = cx.b.bin(BinOp::Shl, out[1], k);
    let r = cx.b.bin(BinOp::Or, lo, hi);
    cx.vdst(v.vdst, r);
    Ok(())
}

/// One half of a packed integer operation on halves `s`, zero- or sign-extended by its type.
fn integer(cx: &mut Ctx<'_, '_>, op: Op, stem: &str, s: &[Value], clamp: bool) -> Result<Value> {
    let signed = stem.ends_with("i16");
    let extreme = |cx: &mut Ctx<'_, '_>, max: bool, a, b| {
        let first = cx.b.cmp(if max { Pred::ISgt } else { Pred::ISlt }, a, b);
        cx.b.select(first, a, b)
    };
    Ok(match stem {
        "add_u16" | "add_i16" | "sub_u16" | "sub_i16" => {
            let r = cx.b.bin(if stem.starts_with("add") { BinOp::Add } else { BinOp::Sub }, s[0], s[1]);
            if clamp {
                let (lo, hi) = if signed { (-0x8000, 0x7FFF) } else { (0, 0xFFFF) };
                let (lo, hi) = (cx.i32(lo), cx.i32(hi));
                let r = extreme(cx, true, r, lo);
                extreme(cx, false, r, hi)
            } else {
                r
            }
        }
        "mul_lo_u16" => cx.b.bin(BinOp::Mul, s[0], s[1]),
        "mad_u16" | "mad_i16" => {
            let p = cx.b.bin(BinOp::Mul, s[0], s[1]);
            cx.b.bin(BinOp::Add, p, s[2])
        }
        "lshlrev_b16" | "lshrrev_b16" | "ashrrev_i16" => {
            let m = cx.i32(15);
            let n = cx.b.bin(BinOp::And, s[0], m);
            let x = s[1];
            let shift = match stem {
                "lshlrev_b16" => BinOp::Shl,
                "lshrrev_b16" => BinOp::LShr,
                _ => BinOp::AShr,
            };
            cx.b.bin(shift, x, n)
        }
        "max_u16" | "max_i16" => extreme(cx, true, s[0], s[1]),
        "min_u16" | "min_i16" => extreme(cx, false, s[0], s[1]),
        _ => return Err(Refusal::Op(op)),
    })
}

/// `v_fma_mix_f32` and its f16 forms.
fn mix(cx: &mut Ctx<'_, '_>, op: Op, v: &Valu) -> Result<()> {
    let mut s = Vec::with_capacity(3);
    for i in 0..3 {
        let half = (v.opsel_hi >> i) & 1 != 0;
        let x = match source(cx, v, i)? {
            Operand::Float(f) if half => cx.i32(f.half_bits().into()),
            _ => read(cx, v, i)?,
        };
        let mut x = if half {
            let k = cx.i32(if (v.opsel >> i) & 1 != 0 { 16 } else { 0 });
            let h = cx.b.bin(BinOp::LShr, x, k);
            let m = cx.i32(0xFFFF);
            let h = cx.b.bin(BinOp::And, h, m);
            widen(cx, h)
        } else {
            cx.bitcast(x, cx.t.f32)
        };
        if (v.neg_hi >> i) & 1 != 0 {
            x = cx.op_call("dx.op.unary.f32", 6, cx.t.f32, &[cx.t.f32], RN, &[x]);
        }
        if (v.neg >> i) & 1 != 0 {
            let bits = cx.bitcast(x, cx.t.i32);
            let m = cx.i32(i32::MIN.into());
            let bits = cx.b.bin(BinOp::Xor, bits, m);
            x = cx.bitcast(bits, cx.t.f32);
        }
        s.push(x);
    }
    let round = if op == Op::VFmaMixF32 { Round::NearestEven } else { cx.round16()? };
    let r = match round {
        Round::NearestEven => cx.op_call("dx.op.tertiary.f32", 46, cx.t.f32, &[cx.t.f32; 3], RN, &[s[0], s[1], s[2]]),
        _ if v.opsel_hi & 0b111 == 0b111 => fma(cx, s[0], s[1], s[2], round),
        _ => odd(cx, s[0], s[1], s[2]),
    };
    let r = zero_sign(cx, r, [s[0], s[1], s[2]], round);
    let r = if v.clamp { cx.op_call("dx.op.unary.f32", 7, cx.t.f32, &[cx.t.f32], RN, &[r]) } else { r };
    if op == Op::VFmaMixF32 {
        let bits = cx.bitcast(r, cx.t.i32);
        cx.vdst(v.vdst, bits);
        return Ok(());
    }
    let h = narrow(cx, r, round);
    let old = cx.get(cx.vgpr(v.vdst));
    let high = op == Op::VFmaMixhiF16;
    let (keep, k) = (cx.i32(if high { 0xFFFF } else { 0xFFFF_0000u32 as i32 as i64 }), cx.i32(if high { 16 } else { 0 }));
    let kept = cx.b.bin(BinOp::And, old, keep);
    let h = cx.b.bin(BinOp::Shl, h, k);
    let r = cx.b.bin(BinOp::Or, kept, h);
    cx.vdst(v.vdst, r);
    Ok(())
}

/// `a * b + c` of fp32 values rounded to odd in fp32, so a directed rounding to a half rounds it as it would the exact
/// value: the product is exact in fp64, the fp64 sum's error is found exactly (Knuth's two-sum, every term far above
/// fp64's denormals) and an inexact sum with an even last bit steps one unit toward it; then fp32's nearest value is
/// stepped toward zero where it is past the sum, and its last bit set where it isn't the sum.
fn odd(cx: &mut Ctx<'_, '_>, a: Value, b: Value, c: Value) -> Value {
    let (f64_ty, i64_ty) = (cx.f64_ty(), cx.i64_ty());
    let [a, b, c] = [a, b, c].map(|x| cx.b.cast(CastOp::FPExt, x, f64_ty));
    let p = cx.b.bin(BinOp::Mul, a, b);
    let s = cx.b.bin(BinOp::Add, p, c);
    let bb = cx.b.bin(BinOp::Sub, s, p);
    let back = cx.b.bin(BinOp::Sub, s, bb);
    let ep = cx.b.bin(BinOp::Sub, p, back);
    let ec = cx.b.bin(BinOp::Sub, c, bb);
    let err = cx.b.bin(BinOp::Add, ep, ec);
    let bits = cx.bitcast(s, i64_ty);
    let (one, zero) = (cx.i64(1), cx.i64(0));
    let last = cx.b.bin(BinOp::And, bits, one);
    let even = cx.b.cmp(Pred::IEq, last, zero);
    let fz = cx.f64(0.0);
    let inexact = cx.b.cmp(Pred::FOne, err, fz);
    let m = cx.i64(0x7FF0_0000_0000_0000);
    let e = cx.b.bin(BinOp::And, bits, m);
    let finite = cx.b.cmp(Pred::INe, e, m);
    let step = cx.b.bin(BinOp::And, even, inexact);
    let step = cx.b.bin(BinOp::And, step, finite);
    let s_neg = cx.b.cmp(Pred::FOlt, s, fz);
    let e_neg = cx.b.cmp(Pred::FOlt, err, fz);
    let away = cx.b.cmp(Pred::IEq, s_neg, e_neg);
    let minus = cx.i64(-1);
    let delta = cx.b.select(away, one, minus);
    let delta = cx.b.select(step, delta, zero);
    let bits = cx.b.bin(BinOp::Add, bits, delta);
    let s = cx.bitcast(bits, f64_ty);
    let t = cx.b.cast(CastOp::FPTrunc, s, cx.t.f32);
    let wide = cx.b.cast(CastOp::FPExt, t, f64_ty);
    let positive = cx.b.cmp(Pred::FOgt, s, fz);
    let above = cx.b.cmp(Pred::FOgt, wide, s);
    let below = cx.b.cmp(Pred::FOlt, wide, s);
    let past = cx.b.select(positive, above, below);
    let past = cx.zext(past, cx.t.i32);
    let missed = cx.b.cmp(Pred::FOne, wide, s);
    let missed = cx.zext(missed, cx.t.i32);
    let tb = cx.bitcast(t, cx.t.i32);
    let tb = cx.b.bin(BinOp::Sub, tb, past);
    let tb = cx.b.bin(BinOp::Or, tb, missed);
    cx.bitcast(tb, cx.t.f32)
}
