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
//! low or high half, keeping the other. Under a directed rounding the exact sum is rounded once: when all three
//! sources are halves, by `f16.rs`'s fused multiply-add (its fp32 sum rounded to odd, then narrowed); else in 32- and
//! 64-bit integer arithmetic ([`exact`]), with no fp64.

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
            let x = super::vector::flushed(cx, x);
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
    let h = if round != Round::NearestEven && v.opsel_hi & 0b111 != 0b111 {
        exact(cx, [s[0], s[1], s[2]], round, v.clamp)
    } else {
        let r = match round {
            Round::NearestEven => cx.op_call("dx.op.tertiary.f32", 46, cx.t.f32, &[cx.t.f32; 3], RN, &[s[0], s[1], s[2]]),
            _ => fma(cx, s[0], s[1], s[2], round),
        };
        let r = zero_sign(cx, r, [s[0], s[1], s[2]], round);
        let r = if v.clamp { cx.op_call("dx.op.unary.f32", 7, cx.t.f32, &[cx.t.f32], RN, &[r]) } else { r };
        if op == Op::VFmaMixF32 {
            let bits = cx.bitcast(r, cx.t.i32);
            cx.vdst(v.vdst, bits);
            return Ok(());
        }
        narrow(cx, r, round)
    };
    let old = cx.get(cx.vgpr(v.vdst));
    let high = op == Op::VFmaMixhiF16;
    let (keep, k) = (cx.i32(if high { 0xFFFF } else { 0xFFFF_0000u32 as i32 as i64 }), cx.i32(if high { 16 } else { 0 }));
    let kept = cx.b.bin(BinOp::And, old, keep);
    let h = cx.b.bin(BinOp::Shl, h, k);
    let r = cx.b.bin(BinOp::Or, kept, h);
    cx.vdst(v.vdst, r);
    Ok(())
}

/// `a * b + c` of fp32 values rounded once by the directed `round` to a half, as half bits in an i32, in integer
/// arithmetic: the product's 48-bit significand and `c`'s are each put with their top bit at bit 62 of an i64, the
/// smaller shifted to the larger's exponent with the bits it loses kept as a sticky bit below the rest (which lie at
/// bit 1 up, so a sum or difference is never exact where the exact one isn't), and the sum's bits at and past the
/// half's unit there (2^-24 at least) rounded up or down by the rounding and the sign. Denormal inputs count as 0
/// where the float mode flushes them. An exact zero takes `zero_sign`'s sign; an infinity or NaN source takes the
/// host's `FMad`, narrowed. `clamp` saturates the result to [0, 1].
fn exact(cx: &mut Ctx<'_, '_>, [a, b, c]: [Value; 3], round: Round, clamp: bool) -> Value {
    let flush = cx.mode.denorm() == Some(crate::dxil::Attr::Fp32DenormFtz);
    let i64_ty = cx.i64_ty();
    let decode = |cx: &mut Ctx<'_, '_>, x: Value| {
        let bits = cx.bitcast(x, cx.t.i32);
        let k31 = cx.i32(31);
        let sign = cx.b.bin(BinOp::LShr, bits, k31);
        let k23 = cx.i32(23);
        let e = cx.b.bin(BinOp::LShr, bits, k23);
        let m = cx.i32(0xFF);
        let e = cx.b.bin(BinOp::And, e, m);
        let m = cx.i32(0x7F_FFFF);
        let mant = cx.b.bin(BinOp::And, bits, m);
        let zero = cx.i32(0);
        let denormal = cx.b.cmp(Pred::IEq, e, zero);
        let implicit = cx.i32(0x80_0000);
        let normal = cx.b.bin(BinOp::Or, mant, implicit);
        let mant = cx.b.select(denormal, if flush { zero } else { mant }, normal);
        let bias = cx.i32(150);
        let ex = cx.b.bin(BinOp::Sub, e, bias);
        let low = cx.i32(-149);
        let ex = cx.b.select(denormal, low, ex);
        let all = cx.i32(0xFF);
        let special = cx.b.cmp(Pred::IEq, e, all);
        (sign, ex, mant, special)
    };
    let (sa, ea, ma, xa) = decode(cx, a);
    let (sb, eb, mb, xb) = decode(cx, b);
    let (sc, ec, mc, xc) = decode(cx, c);
    let sp = cx.b.bin(BinOp::Xor, sa, sb);
    let (wa, wb) = (cx.zext(ma, i64_ty), cx.zext(mb, i64_ty));
    let product = cx.b.bin(BinOp::Mul, wa, wb);
    let ep = cx.b.bin(BinOp::Add, ea, eb);
    let wc = cx.zext(mc, i64_ty);
    let (pv, pe, pz) = top_at_62(cx, product, ep);
    let (cv, ce, cz) = top_at_62(cx, wc, ec);
    let higher = cx.b.cmp(Pred::ISgt, pe, ce);
    let level = cx.b.cmp(Pred::IEq, pe, ce);
    let more = cx.b.cmp(Pred::IUge, pv, cv);
    let level = cx.b.bin(BinOp::And, level, more);
    let larger = cx.b.bin(BinOp::Or, higher, level);
    let larger = cx.b.bin(BinOp::Or, larger, cz);
    let t = cx.b.module.i1(true);
    let nonzero = cx.b.bin(BinOp::Xor, pz, t);
    let p_big = cx.b.bin(BinOp::And, larger, nonzero);
    let (l, le, ls) = (cx.b.select(p_big, pv, cv), cx.b.select(p_big, pe, ce), cx.b.select(p_big, sp, sc));
    let (tv, te, ts) = (cx.b.select(p_big, cv, pv), cx.b.select(p_big, ce, pe), cx.b.select(p_big, sc, sp));
    let d = cx.b.bin(BinOp::Sub, le, te);
    let (zero, k63) = (cx.i32(0), cx.i32(63));
    let d = cx.op_call("dx.op.binary.i32", 37, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[d, zero]);
    let d = cx.op_call("dx.op.binary.i32", 38, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[d, k63]);
    let (q, lost) = shift_right(cx, tv, d);
    let (one, zero64) = (cx.i64(1), cx.i64(0));
    let low = cx.b.bin(BinOp::And, q, one);
    let low = cx.b.cmp(Pred::INe, low, zero64);
    let sticky = cx.b.bin(BinOp::Or, lost, low);
    let even = cx.i64(-2);
    let q = cx.b.bin(BinOp::And, q, even);
    let sticky = cx.zext(sticky, i64_ty);
    let q = cx.b.bin(BinOp::Or, q, sticky);
    let same = cx.b.cmp(Pred::IEq, ls, ts);
    let sum = cx.b.bin(BinOp::Add, l, q);
    let difference = cx.b.bin(BinOp::Sub, l, q);
    let s = cx.b.select(same, sum, difference);
    let lead = clz64(cx, s);
    let top = cx.b.bin(BinOp::Sub, k63, lead);
    let top = cx.b.bin(BinOp::Add, le, top);
    let k10 = cx.i32(10);
    let lsb = cx.b.bin(BinOp::Sub, top, k10);
    let floor = cx.i32(-24);
    let lsb = cx.op_call("dx.op.binary.i32", 37, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[lsb, floor]);
    let k = cx.b.bin(BinOp::Sub, lsb, le);
    let below = cx.b.cmp(Pred::ISlt, k, zero);
    let up = cx.b.bin(BinOp::Sub, zero, k);
    let up = cx.op_call("dx.op.binary.i32", 38, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[up, k63]);
    let up = cx.zext(up, i64_ty);
    let raised = cx.b.bin(BinOp::Shl, s, up);
    let kc = cx.op_call("dx.op.binary.i32", 37, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[k, zero]);
    let kc = cx.op_call("dx.op.binary.i32", 38, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[kc, k63]);
    let (cut, rest) = shift_right(cx, s, kc);
    let past = cx.b.cmp(Pred::ISgt, k, k63);
    let any = cx.b.cmp(Pred::INe, s, zero64);
    let cut = cx.b.select(past, zero64, cut);
    let rest = cx.b.select(past, any, rest);
    let q = cx.b.select(below, raised, cut);
    let f = cx.b.module.i1(false);
    let inexact = cx.b.select(below, f, rest);
    let q = cx.b.cast(CastOp::Trunc, q, cx.t.i32);
    let away = match round {
        Round::Up => Some(cx.b.cmp(Pred::IEq, ls, zero)),
        Round::Down => Some(cx.b.cmp(Pred::INe, ls, zero)),
        _ => None,
    };
    let q = match away {
        Some(away) => {
            let step = cx.b.bin(BinOp::And, away, inexact);
            let step = cx.zext(step, cx.t.i32);
            cx.b.bin(BinOp::Add, q, step)
        }
        None => q,
    };
    let k25 = cx.i32(25);
    let exponent = cx.b.bin(BinOp::Add, lsb, k25);
    let exponent = cx.b.bin(BinOp::Shl, exponent, k10);
    let normal = cx.b.bin(BinOp::Add, exponent, q);
    let implicit = cx.i32(1024);
    let normal = cx.b.bin(BinOp::Sub, normal, implicit);
    let denormal = cx.b.cmp(Pred::IEq, lsb, floor);
    let h = cx.b.select(denormal, q, normal);
    let (inf, largest) = (cx.i32(0x7C00), cx.i32(0x7BFF));
    let big = cx.b.cmp(Pred::IUge, h, inf);
    let limit = match away {
        Some(away) => cx.b.select(away, inf, largest),
        None => largest,
    };
    let h = cx.b.select(big, limit, h);
    let k15 = cx.i32(15);
    let sign = cx.b.bin(BinOp::Shl, ls, k15);
    let h = cx.b.bin(BinOp::Or, h, sign);
    let zero_sum = cx.b.cmp(Pred::IEq, s, zero64);
    let both = cx.b.bin(if round == Round::Down { BinOp::Or } else { BinOp::And }, sp, sc);
    let signed_zero = cx.b.bin(BinOp::Shl, both, k15);
    let h = cx.b.select(zero_sum, signed_zero, h);
    let h = if clamp {
        let sign_bit = cx.i32(0x8000);
        let negative = cx.b.cmp(Pred::IUge, h, sign_bit);
        let one = cx.i32(0x3C00);
        let over = cx.b.cmp(Pred::IUgt, h, one);
        let h = cx.b.select(over, one, h);
        cx.b.select(negative, zero, h)
    } else {
        h
    };
    let special = cx.b.bin(BinOp::Or, xa, xb);
    let special = cx.b.bin(BinOp::Or, special, xc);
    let host = cx.op_call("dx.op.tertiary.f32", 46, cx.t.f32, &[cx.t.f32; 3], RN, &[a, b, c]);
    let host = if clamp { cx.op_call("dx.op.unary.f32", 7, cx.t.f32, &[cx.t.f32], RN, &[host]) } else { host };
    let host = narrow(cx, host, round);
    cx.b.select(special, host, h)
}

/// `v` (an i64) shifted left so its top set bit is bit 62, the exponent of its bit 0 then, and whether it is 0.
fn top_at_62(cx: &mut Ctx<'_, '_>, v: Value, e: Value) -> (Value, Value, Value) {
    let lead = clz64(cx, v);
    let one = cx.i32(1);
    let shift = cx.b.bin(BinOp::Sub, lead, one);
    let zero = cx.i32(0);
    let shift = cx.op_call("dx.op.binary.i32", 37, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[shift, zero]);
    let i64_ty = cx.i64_ty();
    let wide = cx.zext(shift, i64_ty);
    let placed = cx.b.bin(BinOp::Shl, v, wide);
    let e = cx.b.bin(BinOp::Sub, e, shift);
    let zero64 = cx.i64(0);
    let is_zero = cx.b.cmp(Pred::IEq, v, zero64);
    (placed, e, is_zero)
}

/// The leading zeros of an i64 (an i32; 64 for 0), from DXIL's `FirstbitHi`, which counts from the top and gives -1
/// for no bit.
fn clz64(cx: &mut Ctx<'_, '_>, v: Value) -> Value {
    let (lo, hi) = cx.split(v);
    let first = |cx: &mut Ctx<'_, '_>, x: Value| cx.op_call("dx.op.unaryBits.i32", 33, cx.t.i32, &[cx.t.i32], RN, &[x]);
    let (h, l) = (first(cx, hi), first(cx, lo));
    let zero = cx.i32(0);
    let upper = cx.b.cmp(Pred::INe, hi, zero);
    let k32 = cx.i32(32);
    let l = cx.b.bin(BinOp::Add, l, k32);
    let none = cx.b.cmp(Pred::IEq, lo, zero);
    let k64 = cx.i32(64);
    let l = cx.b.select(none, k64, l);
    cx.b.select(upper, h, l)
}

/// `v` (an i64) shifted right by `n` (0-63, an i32), and whether a set bit fell off.
fn shift_right(cx: &mut Ctx<'_, '_>, v: Value, n: Value) -> (Value, Value) {
    let i64_ty = cx.i64_ty();
    let n = cx.zext(n, i64_ty);
    let q = cx.b.bin(BinOp::LShr, v, n);
    let one = cx.i64(1);
    let unit = cx.b.bin(BinOp::Shl, one, n);
    let mask = cx.b.bin(BinOp::Sub, unit, one);
    let rest = cx.b.bin(BinOp::And, v, mask);
    let zero = cx.i64(0);
    (q, cx.b.cmp(Pred::INe, rest, zero))
}
