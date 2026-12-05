//! Vector ALU instructions (VOP1, VOP2, VOPC, VOP3, and VOP3P's integer dot products). Each host lane computes its own console lane and writes it only
//! where EXEC enables it; lane masks are ballots of a per-lane bit and EXEC. SDWA reads a byte or word of each source,
//! zero- or sign-extended, before the source modifiers, and writes the result's low byte or word into a part of the
//! destination, the rest zeroed, sign-extended from it or kept. The 16-bit integer operations are `half.rs`'s and the
//! f16 ones `f16.rs`'s, and the 16-bit compares read their halves there; `opsel` elsewhere and the packed operations
//! are refused for now. The relative moves (`v_movrel*`) read and write the VGPR their index in M0 names, an index past
//! the program's VGPR allocation reading v0 and writing nothing.
//!
//! Where the host has no exact equivalent the nearest is used: `v_fma_f32` is DXIL's `FMad` (the driver may fuse it).

use super::scalar::{bfe, compare};
use super::{Ctx, EXEC, Layout, RN, Refusal, Result};
use crate::dxil::{Attr, BinOp, CastOp, Pred, Value};
use crate::isa::{Op, Operand, Valu, ValuEnc};

pub(super) fn lower(cx: &mut Ctx<'_, '_>, op: Op, v: &Valu) -> Result<()> {
    if matches!(op, Op::VNop | Op::VPipeflush | Op::VClrexcp) {
        // The console's compiler stores a hash in their fields; they do nothing.
        return Ok(());
    }
    if let Some(dpp) = &v.dpp {
        let name = op.name();
        let masked = name.contains("_co_") || name.starts_with("v_mbcnt") || once(op);
        let wide = name.contains("f64") || name.ends_with("_i64") || name.ends_with("_u64");
        if !matches!(v.enc, Some(ValuEnc::Vop1 | ValuEnc::Vop2 | ValuEnc::Vopc)) || masked || wide {
            return Err(Refusal::Form(op, "DPP on a carry, a lane mask or a 64-bit operand"));
        }
        let (x, write) = super::dpp::source(cx, source(cx, v, 0)?, dpp)?;
        if let Some(w) = write {
            let a = cx.active();
            cx.active = Some(cx.b.bin(BinOp::And, a, w));
        }
        cx.dpp = Some(x);
        let r = plain(cx, op, v);
        cx.dpp = None;
        return r;
    }
    if let Some(s) = v.sdwa {
        let name = op.name();
        if name.contains("f64") || once(op) {
            return Err(Refusal::Form(op, "SDWA on a double or a once-per-wave operation"));
        }
        if name.starts_with("v_cmpx") && v.sdst.is_some_and(|d| d != Operand::ExecLo) {
            return Err(Refusal::Form(op, "SDWA v_cmpx with a scalar destination"));
        }
        if [s.dst_sel, s.src0_sel, s.src1_sel].iter().any(|&sel| sel > 6) || s.dst_unused > 2 {
            return Err(Refusal::Form(op, "an SDWA selection past the dword"));
        }
        cx.sdwa = Some(s);
        let r = plain(cx, op, v);
        cx.sdwa = None;
        return r;
    }
    plain(cx, op, v)
}

/// A byte or word selection's bit offset and width.
fn part(sel: u8) -> (i64, i64) {
    match sel {
        0..=3 => (8 * i64::from(sel), 8),
        4 | 5 => (16 * i64::from(sel - 4), 16),
        _ => (0, 32),
    }
}

/// The source part an SDWA selection reads, zero- or sign-extended.
fn sdwa_src(cx: &mut Ctx<'_, '_>, x: Value, sel: u8, sext: bool) -> Value {
    let (offset, width) = part(sel);
    if width == 32 {
        return x;
    }
    let (up, down) = (cx.i32(32 - offset - width), cx.i32(32 - width));
    let x = cx.b.bin(BinOp::Shl, x, up);
    cx.b.bin(if sext { BinOp::AShr } else { BinOp::LShr }, x, down)
}

/// `x`'s low byte or word in the part of the destination SDWA selects, the rest zeroed (`UNUSED_PAD`), sign-extended
/// above it with zeros below (`UNUSED_SEXT`) or kept from `old` (`UNUSED_PRESERVE`).
pub(super) fn sdwa_dst(cx: &mut Ctx<'_, '_>, s: crate::isa::Sdwa, x: Value, old: Value) -> Value {
    let (offset, width) = part(s.dst_sel);
    if width == 32 {
        return x;
    }
    let (up, down) = (cx.i32(32 - width), cx.i32(32 - width - offset));
    let top = cx.b.bin(BinOp::Shl, x, up);
    let shift = if s.dst_unused == 1 { BinOp::AShr } else { BinOp::LShr };
    let placed = cx.b.bin(shift, top, down);
    if s.dst_unused != 2 {
        return placed;
    }
    let keep = cx.i32(i64::from(!((u32::MAX >> (32 - width)) << offset)));
    let kept = cx.b.bin(BinOp::And, old, keep);
    cx.b.bin(BinOp::Or, placed, kept)
}

/// An operation with its sources as their registers hold them (or source 0 as DPP read it).
fn plain(cx: &mut Ctx<'_, '_>, op: Op, v: &Valu) -> Result<()> {
    if matches!(op, Op::VPermlane16B32 | Op::VPermlanex16B32) {
        return super::dpp::permlane(cx, v, op == Op::VPermlanex16B32);
    }
    let name = op.name();
    if let Some(&(_, width, signed)) = DOTS.iter().find(|d| d.0 == name) {
        return dot(cx, v, width, signed);
    }
    if super::half::takes(op) {
        return super::half::lower(cx, op, v);
    }
    if matches!(op, Op::VInterpP1llF16 | Op::VInterpP2F16) && cx.pixel.is_some() {
        return cx.interp16(op, v);
    }
    if super::f16::takes(op) {
        return super::f16::lower(cx, op, v);
    }
    if super::packed::takes(op) {
        return super::packed::lower(cx, op, v);
    }
    let compare16 = name.starts_with("v_cmp") && (name.ends_with("_u16") || name.ends_with("_i16") || name.ends_with("_f16"));
    if v.opsel != 0 && !compare16 {
        return Err(Refusal::Form(op, "16-bit halves"));
    }
    let half = name.contains("f16") || name.contains("16_") || name.ends_with("16");
    let packs = matches!(
        name,
        "v_cvt_pkrtz_f16_f32" | "v_cvt_pknorm_i16_f32" | "v_cvt_pknorm_u16_f32" | "v_cvt_pk_i16_i32" | "v_cvt_pk_u16_u32" | "v_sad_u16"
    );
    if half && !compare16 && !packs {
        return Err(Refusal::Op(op));
    }
    if let Some(rest) = name.strip_prefix("v_cmpx_").or_else(|| name.strip_prefix("v_cmp_")) {
        return cmp(cx, v, rest);
    }
    if name.ends_with("_f64") || name.starts_with("v_cvt_f64") {
        return double(cx, v, name);
    }
    if matches!(name, "v_lshlrev_b64" | "v_lshrrev_b64" | "v_ashrrev_i64") {
        return shift64(cx, v, name);
    }
    if matches!(name, "v_movrels_b32" | "v_movreld_b32" | "v_movrelsd_b32" | "v_movrelsd_2_b32") {
        return relative(cx, v, name);
    }
    if !float(cx, v, name)? && !integer(cx, v, name)? && !lanes(cx, v, name)? {
        return Err(Refusal::Op(op));
    }
    Ok(())
}

/// The integer dot products: name, element width in bits and whether the elements are signed.
const DOTS: [(&str, u32, bool); 7] = [
    ("v_dot4c_i32_i8", 8, true),
    ("v_dot4_i32_i8", 8, true),
    ("v_dot4_u32_u8", 8, false),
    ("v_dot2_i32_i16", 16, true),
    ("v_dot2_u32_u16", 16, false),
    ("v_dot8_i32_i4", 4, true),
    ("v_dot8_u32_u4", 4, false),
];

/// An integer dot product: the sum of the products of the packed elements of sources 0 and 1, added to source 2 (or to
/// the destination for `v_dot4c`), wrapping. In VOP3P each source's low and high 16 bits are taken from the halves
/// `opsel` and `opsel_hi` pick. Bytes go through DXIL's packed 8-bit dot products, other widths element by element.
fn dot(cx: &mut Ctx<'_, '_>, v: &Valu, width: u32, signed: bool) -> Result<()> {
    if (v.neg | v.neg_hi) != 0 {
        return Err(Refusal::Form(cx.op, "negated dot product sources"));
    }
    if v.clamp {
        return Err(Refusal::Form(cx.op, "a saturating dot product"));
    }
    let halves = |cx: &mut Ctx<'_, '_>, i: usize| -> Result<Value> {
        let x = int(cx, v, i)?;
        if v.enc != Some(ValuEnc::Vop3p) {
            return Ok(x);
        }
        let (lo_high, hi_high) = ((v.opsel >> i) & 1 != 0, (v.opsel_hi >> i) & 1 != 0);
        if !lo_high && hi_high {
            return Ok(x);
        }
        let k16 = cx.i32(16);
        let lo = if lo_high { cx.b.bin(BinOp::LShr, x, k16) } else { x };
        let hi = if hi_high { x } else { cx.b.bin(BinOp::Shl, x, k16) };
        let (lo_mask, hi_mask) = (cx.i32(0xFFFF), cx.i32(0xFFFF_0000u32 as i32 as i64));
        let lo = cx.b.bin(BinOp::And, lo, lo_mask);
        let hi = cx.b.bin(BinOp::And, hi, hi_mask);
        Ok(cx.b.bin(BinOp::Or, lo, hi))
    };
    let (a, b) = (halves(cx, 0)?, halves(cx, 1)?);
    let acc = if cx.op == Op::VDot4cI32I8 {
        let d = cx.vgpr(v.vdst);
        cx.get(d)
    } else {
        halves(cx, 2)?
    };
    let r = if width == 8 {
        let code = if signed { 163 } else { 164 };
        cx.op_call("dx.op.dot4AddPacked.i32", code, cx.t.i32, &[cx.t.i32; 3], RN, &[acc, a, b])
    } else {
        let mut sum = acc;
        for k in 0..32 / width {
            let element = |cx: &mut Ctx<'_, '_>, x: Value| {
                let up = cx.i32(i64::from(32 - width * (k + 1)));
                let down = cx.i32(i64::from(32 - width));
                let x = cx.b.bin(BinOp::Shl, x, up);
                cx.b.bin(if signed { BinOp::AShr } else { BinOp::LShr }, x, down)
            };
            let (x, y) = (element(cx, a), element(cx, b));
            let p = cx.b.bin(BinOp::Mul, x, y);
            sum = cx.b.bin(BinOp::Add, sum, p);
        }
        sum
    };
    iout(cx, v, r)
}

// Sources and results.

pub(super) fn source(cx: &Ctx<'_, '_>, v: &Valu, i: usize) -> Result<Operand> {
    v.src[i].ok_or(Refusal::Form(cx.op, "a missing source"))
}

/// Source `i` as raw bits; float modifiers are applied to the sign bit.
fn raw(cx: &mut Ctx<'_, '_>, v: &Valu, i: usize) -> Result<Value> {
    let x = read(cx, v, i)?;
    Ok(modified(cx, v, i, x))
}

/// `x` with source `i`'s float modifiers applied to its sign bit.
fn modified(cx: &mut Ctx<'_, '_>, v: &Valu, i: usize, mut x: Value) -> Value {
    if (v.abs >> i) & 1 != 0 {
        let m = cx.i32(0x7fff_ffff);
        x = cx.b.bin(BinOp::And, x, m);
    }
    if (v.neg >> i) & 1 != 0 {
        let m = cx.i32(i64::from(0x8000_0000u32));
        x = cx.b.bin(BinOp::Xor, x, m);
    }
    x
}

/// An fp32 operand's bits as an operation reads them: where the float mode flushes fp32 denormals, a subnormal
/// constant is the zero of its sign, as the host's compiler may fold an operation of constants without the mode.
pub(super) fn flushed(cx: &mut Ctx<'_, '_>, x: Value) -> Value {
    match cx.b.module.int_value(x) {
        Some(bits) if cx.mode.denorm() == Some(Attr::Fp32DenormFtz) && f32::from_bits(bits as u32).is_subnormal() => {
            cx.i32(i64::from(bits as u32 & 0x8000_0000))
        }
        _ => x,
    }
}

/// Source `i` as an integer: float modifiers are refused.
pub(super) fn int(cx: &mut Ctx<'_, '_>, v: &Valu, i: usize) -> Result<Value> {
    if ((v.abs | v.neg) >> i) & 1 != 0 {
        return Err(Refusal::Form(cx.op, "float modifiers on an integer source"));
    }
    read(cx, v, i)
}

/// Source `i`'s bits: DPP's read of source 0 when there is one, the part SDWA selects when it selects one.
pub(super) fn read(cx: &mut Ctx<'_, '_>, v: &Valu, i: usize) -> Result<Value> {
    if let Some(x) = cx.dpp.filter(|_| i == 0) {
        return Ok(x);
    }
    let o = source(cx, v, i)?;
    let x = cx.src(o)?;
    Ok(match (cx.sdwa, i) {
        (Some(s), 0) => sdwa_src(cx, x, s.src0_sel, s.src0_sext),
        (Some(s), 1) => sdwa_src(cx, x, s.src1_sel, s.src1_sext),
        _ => x,
    })
}

/// A lane-mask source: this host wave's 32 bits of it.
fn mask(cx: &mut Ctx<'_, '_>, v: &Valu, i: usize) -> Result<Value> {
    if ((v.abs | v.neg) >> i) & 1 != 0 {
        return Err(Refusal::Form(cx.op, "float modifiers on a lane mask"));
    }
    let o = source(cx, v, i)?;
    cx.mask_src(o)
}

/// Source `i` as an fp32 operand. Read unflushed: `v_div_fmas_f32`'s, whose inputs the ISA says aren't flushed, and the
/// class compare's value and `v_div_scale_f32`'s and `v_div_fixup_f32`'s, which are worked out from their bits, as a
/// value known only when the shader runs is too.
pub(super) fn f(cx: &mut Ctx<'_, '_>, v: &Valu, i: usize) -> Result<Value> {
    if cx.sdwa.is_some_and(|s| [s.src0_sext, s.src1_sext].get(i) == Some(&true)) {
        return Err(Refusal::Form(cx.op, "SDWA sign extension of a float source"));
    }
    let unflushed = matches!(cx.op, Op::VDivScaleF32 | Op::VDivFmasF32 | Op::VDivFixupF32)
        || (i == 0 && matches!(cx.op, Op::VCmpClassF32 | Op::VCmpxClassF32));
    let x = if unflushed { raw(cx, v, i)? } else { float_bits(cx, v, i)? };
    Ok(cx.bitcast(x, cx.t.f32))
}

/// Source `i`'s bits as an fp32 operand: flushed where the mode says, then its float modifiers.
fn float_bits(cx: &mut Ctx<'_, '_>, v: &Valu, i: usize) -> Result<Value> {
    let x = read(cx, v, i)?;
    let x = flushed(cx, x);
    Ok(modified(cx, v, i, x))
}

fn fk(cx: &mut Ctx<'_, '_>, v: &Valu) -> Result<Value> {
    let k = v.k.ok_or(Refusal::Form(cx.op, "a missing constant"))?;
    let k = cx.i32(k.into());
    let k = flushed(cx, k);
    Ok(cx.bitcast(k, cx.t.f32))
}

/// The old value of the destination VGPR, for accumulating operations.
fn acc(cx: &mut Ctx<'_, '_>, v: &Valu) -> Value {
    let x = acc_bits(cx, v);
    let x = flushed(cx, x);
    cx.bitcast(x, cx.t.f32)
}

/// The destination VGPR's bits before the operation.
pub(super) fn acc_bits(cx: &mut Ctx<'_, '_>, v: &Valu) -> Value {
    cx.get(cx.vgpr(v.vdst))
}

/// Writes a float result: output modifier, then clamp to [0, 1].
pub(super) fn fout(cx: &mut Ctx<'_, '_>, v: &Valu, mut x: Value) -> Result<()> {
    let scale = match v.omod {
        1 => Some(2.0),
        2 => Some(4.0),
        3 => Some(0.5),
        _ => None,
    };
    if let Some(s) = scale {
        let k = cx.f32(s);
        x = cx.b.bin(BinOp::Mul, x, k);
    }
    if v.clamp {
        x = cx.op_call("dx.op.unary.f32", 7, cx.t.f32, &[cx.t.f32], RN, &[x]);
    }
    let bits = cx.bitcast(x, cx.t.i32);
    cx.vdst(v.vdst, bits);
    Ok(())
}

/// `r`, the wrapped `a + b` (`add`) or `a - b`, clamped to the range of its type as VOP3's clamp bit has an integer
/// add or subtract do: unsigned, to 0 and 2^32 - 1; `signed`, to -2^31 and 2^31 - 1.
fn saturated(cx: &mut Ctx<'_, '_>, a: Value, b: Value, r: Value, add: bool, signed: bool) -> Value {
    if signed {
        let x = cx.b.bin(BinOp::Xor, a, r);
        let y = if add { cx.b.bin(BinOp::Xor, b, r) } else { cx.b.bin(BinOp::Xor, a, b) };
        let o = cx.b.bin(BinOp::And, x, y);
        let zero = cx.i32(0);
        let overflow = cx.b.cmp(Pred::ISlt, o, zero);
        let negative = cx.b.cmp(Pred::ISlt, a, zero);
        let (min, max) = (cx.i32(i64::from(i32::MIN)), cx.i32(i64::from(i32::MAX)));
        let bound = cx.b.select(negative, min, max);
        return cx.b.select(overflow, bound, r);
    }
    let (out, bound) = if add { (cx.b.cmp(Pred::IUlt, r, a), cx.i32(-1)) } else { (cx.b.cmp(Pred::IUlt, a, b), cx.i32(0)) };
    cx.b.select(out, bound, r)
}

fn iout(cx: &mut Ctx<'_, '_>, v: &Valu, x: Value) -> Result<()> {
    if v.clamp || v.omod != 0 {
        return Err(Refusal::Form(cx.op, "an integer clamp or output modifier"));
    }
    cx.vdst(v.vdst, x);
    Ok(())
}

/// Writes a lane mask: the ballot of `bit` in the lanes EXEC enables.
fn mask_out(cx: &mut Ctx<'_, '_>, dst: Option<Operand>, bit: Value) -> Result<()> {
    let active = cx.active();
    let bit = cx.b.bin(BinOp::And, bit, active);
    let m = cx.ballot(bit);
    match dst {
        Some(d) => cx.mask_dst(d, m),
        None => Err(Refusal::Form(cx.op, "a missing mask destination")),
    }
}

/// This lane's bit of a lane mask.
fn lane_of(cx: &mut Ctx<'_, '_>, mask: Value) -> Value {
    let bit = cx.lane_bit();
    let x = cx.b.bin(BinOp::And, mask, bit);
    let zero = cx.i32(0);
    cx.b.cmp(Pred::INe, x, zero)
}

fn unary_f(cx: &mut Ctx<'_, '_>, code: i64, x: Value) -> Value {
    cx.op_call("dx.op.unary.f32", code, cx.t.f32, &[cx.t.f32], RN, &[x])
}

fn binary_f(cx: &mut Ctx<'_, '_>, code: i64, a: Value, b: Value) -> Value {
    cx.op_call("dx.op.binary.f32", code, cx.t.f32, &[cx.t.f32, cx.t.f32], RN, &[a, b])
}

fn binary_i(cx: &mut Ctx<'_, '_>, code: i64, a: Value, b: Value) -> Value {
    cx.op_call("dx.op.binary.i32", code, cx.t.i32, &[cx.t.i32, cx.t.i32], RN, &[a, b])
}

fn bits_op(cx: &mut Ctx<'_, '_>, code: i64, a: Value) -> Value {
    cx.op_call("dx.op.unaryBits.i32", code, cx.t.i32, &[cx.t.i32], RN, &[a])
}

fn fmad(cx: &mut Ctx<'_, '_>, a: Value, b: Value, c: Value) -> Value {
    cx.op_call("dx.op.tertiary.f32", 46, cx.t.f32, &[cx.t.f32; 3], RN, &[a, b, c])
}

/// The legacy multiply: zero when either factor is zero, whatever the other is.
fn mul_legacy(cx: &mut Ctx<'_, '_>, a: Value, b: Value) -> Value {
    let zero = cx.f32(0.0);
    let p = cx.b.bin(BinOp::Mul, a, b);
    let za = cx.b.cmp(Pred::FOeq, a, zero);
    let zb = cx.b.cmp(Pred::FOeq, b, zero);
    let z = cx.b.bin(BinOp::Or, za, zb);
    cx.b.select(z, zero, p)
}

fn ibits(cx: &mut Ctx<'_, '_>, x: Value) -> Value {
    cx.bitcast(x, cx.t.i32)
}

// Float operations.

fn float(cx: &mut Ctx<'_, '_>, v: &Valu, name: &str) -> Result<bool> {
    let r = match name {
        "v_add_f32" | "v_sub_f32" | "v_subrev_f32" | "v_mul_f32" => {
            let (a, b) = (f(cx, v, 0)?, f(cx, v, 1)?);
            match name {
                "v_add_f32" => cx.b.bin(BinOp::Add, a, b),
                "v_sub_f32" => cx.b.bin(BinOp::Sub, a, b),
                "v_subrev_f32" => cx.b.bin(BinOp::Sub, b, a),
                _ => cx.b.bin(BinOp::Mul, a, b),
            }
        }
        "v_mul_legacy_f32" => {
            let (a, b) = (f(cx, v, 0)?, f(cx, v, 1)?);
            mul_legacy(cx, a, b)
        }
        "v_min_f32" | "v_max_f32" => {
            let (a, b) = (f(cx, v, 0)?, f(cx, v, 1)?);
            binary_f(cx, if name == "v_min_f32" { 36 } else { 35 }, a, b)
        }
        "v_mac_f32" | "v_fmac_f32" | "v_mac_legacy_f32" | "v_fmac_legacy_f32" => {
            let (a, b) = (f(cx, v, 0)?, f(cx, v, 1)?);
            let c = acc(cx, v);
            if name.contains("legacy") {
                let p = mul_legacy(cx, a, b);
                cx.b.bin(BinOp::Add, p, c)
            } else if name == "v_fmac_f32" {
                fmad(cx, a, b, c)
            } else {
                let p = cx.b.bin(BinOp::Mul, a, b);
                cx.b.bin(BinOp::Add, p, c)
            }
        }
        "v_madmk_f32" | "v_fmamk_f32" => {
            let (a, b, k) = (f(cx, v, 0)?, f(cx, v, 1)?, fk(cx, v)?);
            if name == "v_fmamk_f32" {
                fmad(cx, a, k, b)
            } else {
                let p = cx.b.bin(BinOp::Mul, a, k);
                cx.b.bin(BinOp::Add, p, b)
            }
        }
        "v_madak_f32" | "v_fmaak_f32" => {
            let (a, b, k) = (f(cx, v, 0)?, f(cx, v, 1)?, fk(cx, v)?);
            if name == "v_fmaak_f32" {
                fmad(cx, a, b, k)
            } else {
                let p = cx.b.bin(BinOp::Mul, a, b);
                cx.b.bin(BinOp::Add, p, k)
            }
        }
        "v_fma_f32" | "v_mad_f32" | "v_fma_legacy_f32" | "v_mad_legacy_f32" => {
            let (a, b, c) = (f(cx, v, 0)?, f(cx, v, 1)?, f(cx, v, 2)?);
            match name {
                "v_fma_f32" => fmad(cx, a, b, c),
                "v_mad_f32" => {
                    let p = cx.b.bin(BinOp::Mul, a, b);
                    cx.b.bin(BinOp::Add, p, c)
                }
                _ => {
                    let p = mul_legacy(cx, a, b);
                    cx.b.bin(BinOp::Add, p, c)
                }
            }
        }
        "v_min3_f32" | "v_max3_f32" | "v_med3_f32" => {
            let (a, b, c) = (f(cx, v, 0)?, f(cx, v, 1)?, f(cx, v, 2)?);
            match name {
                "v_min3_f32" => {
                    let t = binary_f(cx, 36, a, b);
                    binary_f(cx, 36, t, c)
                }
                "v_max3_f32" => {
                    let t = binary_f(cx, 35, a, b);
                    binary_f(cx, 35, t, c)
                }
                _ => {
                    let lo = binary_f(cx, 36, a, b);
                    let hi = binary_f(cx, 35, a, b);
                    let t = binary_f(cx, 36, hi, c);
                    binary_f(cx, 35, lo, t)
                }
            }
        }
        "v_rcp_f32" | "v_rcp_iflag_f32" => {
            let a = f(cx, v, 0)?;
            let one = cx.f32(1.0);
            // Bitcode numbers fdiv as sdiv.
            cx.b.bin(BinOp::SDiv, one, a)
        }
        "v_rsq_f32" | "v_sqrt_f32" | "v_exp_f32" | "v_log_f32" | "v_floor_f32" | "v_ceil_f32" | "v_trunc_f32" | "v_rndne_f32"
        | "v_fract_f32" => {
            let a = f(cx, v, 0)?;
            let code = match name {
                "v_rsq_f32" => 25,
                "v_sqrt_f32" => 24,
                "v_exp_f32" => 21,
                "v_log_f32" => 23,
                "v_floor_f32" => 27,
                "v_ceil_f32" => 28,
                "v_trunc_f32" => 29,
                "v_rndne_f32" => 26,
                _ => 22,
            };
            unary_f(cx, code, a)
        }
        "v_sin_f32" | "v_cos_f32" => {
            // The console's sine and cosine take the angle in turns.
            let a = f(cx, v, 0)?;
            let k = cx.f32(std::f32::consts::TAU);
            let rad = cx.b.bin(BinOp::Mul, a, k);
            unary_f(cx, if name == "v_sin_f32" { 13 } else { 12 }, rad)
        }
        "v_ldexp_f32" => {
            // a * 2^n in two steps of at most 2^127 each, so results that are representable stay exact.
            let a = f(cx, v, 0)?;
            let n = int(cx, v, 1)?;
            let (lo, hi) = (cx.i32(-252), cx.i32(254));
            let n = binary_i(cx, 37, n, lo);
            let n = binary_i(cx, 38, n, hi);
            let one = cx.i32(1);
            let h1 = cx.b.bin(BinOp::AShr, n, one);
            let h2 = cx.b.bin(BinOp::Sub, n, h1);
            let mut r = a;
            for h in [h1, h2] {
                let bias = cx.i32(127);
                let e = cx.b.bin(BinOp::Add, h, bias);
                let k23 = cx.i32(23);
                let e = cx.b.bin(BinOp::Shl, e, k23);
                let p = cx.bitcast(e, cx.t.f32);
                r = cx.b.bin(BinOp::Mul, r, p);
            }
            r
        }
        "v_cvt_f32_i32" | "v_cvt_f32_u32" => {
            let a = int(cx, v, 0)?;
            cx.b.cast(if name == "v_cvt_f32_i32" { CastOp::SIToFP } else { CastOp::UIToFP }, a, cx.t.f32)
        }
        "v_cvt_f32_ubyte0" | "v_cvt_f32_ubyte1" | "v_cvt_f32_ubyte2" | "v_cvt_f32_ubyte3" => {
            let a = int(cx, v, 0)?;
            let shift = cx.i32(i64::from(name.as_bytes()[name.len() - 1] - b'0') * 8);
            let s = cx.b.bin(BinOp::LShr, a, shift);
            let m = cx.i32(255);
            let s = cx.b.bin(BinOp::And, s, m);
            cx.b.cast(CastOp::UIToFP, s, cx.t.f32)
        }
        "v_cvt_off_f32_i4" => {
            let a = int(cx, v, 0)?;
            let k28 = cx.i32(28);
            let s = cx.b.bin(BinOp::Shl, a, k28);
            let s = cx.b.bin(BinOp::AShr, s, k28);
            let x = cx.b.cast(CastOp::SIToFP, s, cx.t.f32);
            let k = cx.f32(1.0 / 16.0);
            cx.b.bin(BinOp::Mul, x, k)
        }
        "v_cvt_i32_f32" | "v_cvt_u32_f32" | "v_cvt_flr_i32_f32" | "v_cvt_rpi_i32_f32" => {
            let mut a = f(cx, v, 0)?;
            if name == "v_cvt_rpi_i32_f32" {
                let h = cx.f32(0.5);
                a = cx.b.bin(BinOp::Add, a, h);
            }
            if name != "v_cvt_i32_f32" && name != "v_cvt_u32_f32" {
                a = unary_f(cx, 27, a);
            }
            let r = to_int(cx, a, name == "v_cvt_u32_f32");
            iout(cx, v, r)?;
            return Ok(true);
        }
        "v_cvt_pkrtz_f16_f32" => {
            let (a, b) = (f(cx, v, 0)?, f(cx, v, 1)?);
            let lo = half_rtz(cx, a);
            let hi = half_rtz(cx, b);
            let k16 = cx.i32(16);
            let hi = cx.b.bin(BinOp::Shl, hi, k16);
            let r = cx.b.bin(BinOp::Or, lo, hi);
            cx.vdst(v.vdst, r);
            return Ok(true);
        }
        "v_cvt_pknorm_i16_f32" | "v_cvt_pknorm_u16_f32" => {
            let signed = name == "v_cvt_pknorm_i16_f32";
            let mut halves = [cx.i32(0); 2];
            for (i, h) in halves.iter_mut().enumerate() {
                let x = f(cx, v, i)?;
                let (lo, hi, scale) = if signed { (-1.0, 1.0, 32767.0) } else { (0.0, 1.0, 65535.0) };
                let (lo, hi, scale) = (cx.f32(lo), cx.f32(hi), cx.f32(scale));
                let x = binary_f(cx, 35, x, lo);
                let x = binary_f(cx, 36, x, hi);
                let x = cx.b.bin(BinOp::Mul, x, scale);
                let x = unary_f(cx, 26, x);
                let x = cx.b.cast(CastOp::FPToSI, x, cx.t.i32);
                let m = cx.i32(0xffff);
                *h = cx.b.bin(BinOp::And, x, m);
            }
            let k16 = cx.i32(16);
            let hi = cx.b.bin(BinOp::Shl, halves[1], k16);
            let r = cx.b.bin(BinOp::Or, halves[0], hi);
            cx.vdst(v.vdst, r);
            return Ok(true);
        }
        "v_cvt_pk_u8_f32" => {
            let a = f(cx, v, 0)?;
            let byte = int(cx, v, 1)?;
            let old = int(cx, v, 2)?;
            let a = unary_f(cx, 26, a);
            let q = to_int(cx, a, true);
            let k255 = cx.i32(255);
            let q = binary_i(cx, 40, q, k255);
            let k3 = cx.i32(3);
            let byte = cx.b.bin(BinOp::And, byte, k3);
            let k8 = cx.i32(8);
            let shift = cx.b.bin(BinOp::Mul, byte, k8);
            let m = cx.b.bin(BinOp::Shl, k255, shift);
            let ones = cx.i32(-1);
            let keep = cx.b.bin(BinOp::Xor, m, ones);
            let old = cx.b.bin(BinOp::And, old, keep);
            let q = cx.b.bin(BinOp::Shl, q, shift);
            let r = cx.b.bin(BinOp::Or, old, q);
            iout(cx, v, r)?;
            return Ok(true);
        }
        "v_div_scale_f32" => {
            div_scale(cx, v)?;
            return Ok(true);
        }
        "v_div_fmas_f32" => {
            let (a, b, c) = (f(cx, v, 0)?, f(cx, v, 1)?, f(cx, v, 2)?);
            // VCC set in this lane: the quotient was scaled; undo it by c's exponent.
            let vcc = cx.own_mask(super::VCC);
            let flag = lane_of(cx, vcc);
            let t = fmad(cx, a, b, c);
            let ci = ibits(cx, c);
            let k23 = cx.i32(23);
            let e = cx.b.bin(BinOp::LShr, ci, k23);
            let k255 = cx.i32(255);
            let e = cx.b.bin(BinOp::And, e, k255);
            let k128 = cx.i32(128);
            let big = cx.b.cmp(Pred::IUge, e, k128);
            let (up, down) = (cx.f32(f32::from_bits(0x5F80_0000)), cx.f32(f32::from_bits(0x1F80_0000)));
            let scale = cx.b.select(big, up, down);
            let scaled = cx.b.bin(BinOp::Mul, t, scale);
            cx.b.select(flag, scaled, t)
        }
        "v_div_fixup_f32" => {
            let (q, d, n) = (f(cx, v, 0)?, f(cx, v, 1)?, f(cx, v, 2)?);
            div_fixup(cx, q, d, n)
        }
        "v_cubeid_f32" | "v_cubesc_f32" | "v_cubetc_f32" | "v_cubema_f32" => cube(cx, v, name)?,
        _ => return Ok(false),
    };
    fout(cx, v, r)?;
    Ok(true)
}

/// The cube-map operations on the direction (x, y, z) in sources 0-2. The major axis is the one of largest magnitude,
/// z over y over x on a tie (and x where a NaN leaves no comparison true); a coordinate is negative by its sign bit.
/// `v_cubeid_f32` is the face, 0-5 for +x, -x, +y, -y, +z, -z; `v_cubesc_f32` and `v_cubetc_f32` the face's s and t
/// before division (s: -z, z, x, x, x, -x; t: -y, -y, z, -z, -y, -y); `v_cubema_f32` twice the major coordinate.
fn cube(cx: &mut Ctx<'_, '_>, v: &Valu, name: &str) -> Result<Value> {
    let bits = [float_bits(cx, v, 0)?, float_bits(cx, v, 1)?, float_bits(cx, v, 2)?];
    let (magnitude, sign, zero) = (cx.i32(0x7fff_ffff), cx.i32(i64::from(0x8000_0000u32)), cx.i32(0));
    let mut abs = [zero; 3];
    let mut neg = [zero; 3];
    let mut flip = [zero; 3];
    for i in 0..3 {
        let a = cx.b.bin(BinOp::And, bits[i], magnitude);
        abs[i] = cx.bitcast(a, cx.t.f32);
        neg[i] = cx.b.cmp(Pred::ISlt, bits[i], zero);
        flip[i] = cx.b.bin(BinOp::Xor, bits[i], sign);
    }
    let [x, y, z] = bits;
    let zx = cx.b.cmp(Pred::FOge, abs[2], abs[0]);
    let zy = cx.b.cmp(Pred::FOge, abs[2], abs[1]);
    let z_major = cx.b.bin(BinOp::And, zx, zy);
    let y_major = cx.b.cmp(Pred::FOge, abs[1], abs[0]);
    let pick = |cx: &mut Ctx<'_, '_>, on_z: Value, on_y: Value, on_x: Value| {
        let rest = cx.b.select(y_major, on_y, on_x);
        cx.b.select(z_major, on_z, rest)
    };
    if name == "v_cubeid_f32" {
        let mut face = [zero; 3];
        for (i, f) in face.iter_mut().enumerate() {
            let (negative, positive) = (cx.f32(2.0 * i as f32 + 1.0), cx.f32(2.0 * i as f32));
            *f = cx.b.select(neg[i], negative, positive);
        }
        return Ok(pick(cx, face[2], face[1], face[0]));
    }
    let r = match name {
        "v_cubesc_f32" => {
            let on_z = cx.b.select(neg[2], flip[0], x);
            let on_x = cx.b.select(neg[0], z, flip[2]);
            pick(cx, on_z, x, on_x)
        }
        "v_cubetc_f32" => {
            let on_y = cx.b.select(neg[1], flip[2], z);
            pick(cx, flip[1], on_y, flip[1])
        }
        _ => pick(cx, z, y, x),
    };
    let r = cx.bitcast(r, cx.t.f32);
    if name == "v_cubema_f32" {
        let two = cx.f32(2.0);
        return Ok(cx.b.bin(BinOp::Mul, r, two));
    }
    Ok(r)
}

/// Float or double to integer as the console converts: NaN to 0, out of range to the nearest end.
fn to_int(cx: &mut Ctx<'_, '_>, a: Value, unsigned: bool) -> Value {
    let (lo, hi, lo_v, hi_v) = if unsigned {
        (0.0f64, 4_294_967_296.0f64, 0i64, -1i64)
    } else {
        (-2_147_483_648.0, 2_147_483_648.0, i64::from(i32::MIN), i64::from(i32::MAX))
    };
    let (flo, fhi) = if cx.b.type_of(a) == cx.t.f32 { (cx.f32(lo as f32), cx.f32(hi as f32)) } else { (cx.f64(lo), cx.f64(hi)) };
    let r = cx.b.cast(if unsigned { CastOp::FPToUI } else { CastOp::FPToSI }, a, cx.t.i32);
    let below = cx.b.cmp(Pred::FUlt, a, flo);
    let above = cx.b.cmp(Pred::FOge, a, fhi);
    let nan = cx.b.cmp(Pred::FUno, a, a);
    let (vlo, vhi, zero) = (cx.i32(lo_v), cx.i32(hi_v), cx.i32(0));
    let r = cx.b.select(below, vlo, r);
    let r = cx.b.select(above, vhi, r);
    cx.b.select(nan, zero, r)
}

/// A float to half bits, rounded toward zero: the host rounds to nearest even, and a result that came out larger in
/// magnitude than the float steps one half-ulp back toward zero (to the largest finite half for a finite float past it).
fn half_rtz(cx: &mut Ctx<'_, '_>, a: Value) -> Value {
    let h = cx.op_call("dx.op.legacyF32ToF16", 130, cx.t.i32, &[cx.t.f32], RN, &[a]);
    let back = cx.op_call("dx.op.legacyF16ToF32", 131, cx.t.f32, &[cx.t.i32], RN, &[h]);
    let abs_back = cx.op_call("dx.op.unary.f32", 6, cx.t.f32, &[cx.t.f32], RN, &[back]);
    let abs_a = cx.op_call("dx.op.unary.f32", 6, cx.t.f32, &[cx.t.f32], RN, &[a]);
    let away = cx.b.cmp(Pred::FOgt, abs_back, abs_a);
    let one = cx.i32(1);
    let toward = cx.b.bin(BinOp::Sub, h, one);
    cx.b.select(away, toward, h)
}

/// `v_div_scale_f32 d, vcc, s0, s1 (denominator), s2 (numerator)`: scales `s0` by 2^64 or 2^-64 when the quotient
/// would lose precision, and sets the lane's VCC bit when the quotient must be scaled back (after the RDNA2 ISA).
fn div_scale(cx: &mut Ctx<'_, '_>, v: &Valu) -> Result<()> {
    let (a, den, num) = (f(cx, v, 0)?, f(cx, v, 1)?, f(cx, v, 2)?);
    let (ai, di, ni) = (ibits(cx, a), ibits(cx, den), ibits(cx, num));
    let k = |cx: &mut Ctx<'_, '_>, x: i64| cx.i32(x);
    let (k23, k255, kabs, zero) = (k(cx, 23), k(cx, 255), k(cx, 0x7fff_ffff), k(cx, 0));
    let exp = |cx: &mut Ctx<'_, '_>, x| {
        let s = cx.b.bin(BinOp::LShr, x, k23);
        cx.b.bin(BinOp::And, s, k255)
    };
    let (e1, e2) = (exp(cx, ni), exp(cx, di));
    let n_abs = cx.b.bin(BinOp::And, ni, kabs);
    let d_abs = cx.b.bin(BinOp::And, di, kabs);
    let z1 = cx.b.cmp(Pred::IEq, n_abs, zero);
    let z2 = cx.b.cmp(Pred::IEq, d_abs, zero);
    let any_zero = cx.b.bin(BinOp::Or, z1, z2);
    let s1 = cx.b.cmp(Pred::IEq, e1, k255);
    let s2 = cx.b.cmp(Pred::IEq, e2, k255);
    let special = cx.b.bin(BinOp::Or, s1, s2);
    let special = cx.b.bin(BinOp::Or, special, any_zero);
    let is_den = cx.b.cmp(Pred::IEq, ai, di);
    let diff = cx.b.bin(BinOp::Sub, e2, e1);
    let (k232, k96) = (k(cx, 232), k(cx, 96));
    let den_tiny = cx.b.cmp(Pred::IUle, e2, k23);
    let den_huge = cx.b.cmp(Pred::IUge, e2, k232);
    let num_tiny_exp = cx.b.cmp(Pred::IUle, e1, k23);
    let num_huge = cx.b.cmp(Pred::IUge, e1, k232);
    let gap = cx.b.cmp(Pred::ISge, diff, k96);
    let t = cx.b.module.i1(true);
    let not_den_huge = cx.b.bin(BinOp::Xor, den_huge, t);
    let gap = cx.b.bin(BinOp::And, gap, not_den_huge);
    let num_tiny = cx.b.bin(BinOp::Or, num_tiny_exp, gap);
    let up_raw = cx.b.select(is_den, den_tiny, num_tiny);
    let dn_raw = cx.b.select(is_den, den_huge, num_huge);
    let not_special = cx.b.bin(BinOp::Xor, special, t);
    let up = cx.b.bin(BinOp::And, up_raw, not_special);
    let dn = cx.b.bin(BinOp::And, dn_raw, not_special);
    let x_tiny = cx.b.bin(BinOp::Xor, den_tiny, num_tiny);
    let x_huge = cx.b.bin(BinOp::Xor, den_huge, num_huge);
    let uncancelled = cx.b.bin(BinOp::Or, x_tiny, x_huge);
    let flag = cx.b.select(is_den, uncancelled, up_raw);
    let flag = cx.b.bin(BinOp::And, flag, not_special);
    let (k_up, k_dn) = (cx.f32(f32::from_bits(0x5F80_0000)), cx.f32(f32::from_bits(0x1F80_0000)));
    let a_up = cx.b.bin(BinOp::Mul, a, k_up);
    let a_dn = cx.b.bin(BinOp::Mul, a, k_dn);
    let r = cx.b.select(dn, a_dn, a);
    let r = cx.b.select(up, a_up, r);
    let qnan = cx.f32(f32::from_bits(0x7FC0_0000));
    let r = cx.b.select(any_zero, qnan, r);
    fout(cx, v, r)?;
    mask_out(cx, v.sdst, flag)
}

/// `v_div_fixup_f32 d, quotient, denominator, numerator`: the special cases of a division.
fn div_fixup(cx: &mut Ctx<'_, '_>, q: Value, d: Value, n: Value) -> Value {
    let (qi, di, ni) = (ibits(cx, q), ibits(cx, d), ibits(cx, n));
    let k = |cx: &mut Ctx<'_, '_>, x: u32| cx.i32(i64::from(x));
    let (ksign, kabs, kinf, kq, kneg_qnan, zero) =
        (k(cx, 0x8000_0000), k(cx, 0x7fff_ffff), k(cx, 0x7f80_0000), k(cx, 0x40_0000), k(cx, 0xffc0_0000), k(cx, 0));
    let x = cx.b.bin(BinOp::Xor, ni, di);
    let sign = cx.b.bin(BinOp::And, x, ksign);
    let q_abs = cx.b.bin(BinOp::And, qi, kabs);
    let d_abs = cx.b.bin(BinOp::And, di, kabs);
    let n_abs = cx.b.bin(BinOp::And, ni, kabs);
    let q_nan = cx.b.cmp(Pred::IUgt, q_abs, kinf);
    let d_nan = cx.b.cmp(Pred::IUgt, d_abs, kinf);
    let n_nan = cx.b.cmp(Pred::IUgt, n_abs, kinf);
    let d_inf = cx.b.cmp(Pred::IEq, d_abs, kinf);
    let n_inf = cx.b.cmp(Pred::IEq, n_abs, kinf);
    let d_zero = cx.b.cmp(Pred::IEq, d_abs, zero);
    let n_zero = cx.b.cmp(Pred::IEq, n_abs, zero);
    let both_inf = cx.b.bin(BinOp::And, n_inf, d_inf);
    let both_zero = cx.b.bin(BinOp::And, n_zero, d_zero);
    let invalid = cx.b.bin(BinOp::Or, both_inf, both_zero);
    let make_inf = cx.b.bin(BinOp::Or, n_inf, d_zero);
    let make_zero = cx.b.bin(BinOp::Or, d_inf, n_zero);
    let signed_q = cx.b.bin(BinOp::Or, sign, q_abs);
    let signed_inf = cx.b.bin(BinOp::Or, sign, kinf);
    let n_qnan = cx.b.bin(BinOp::Or, ni, kq);
    let d_qnan = cx.b.bin(BinOp::Or, di, kq);
    let r = cx.b.select(q_nan, signed_inf, signed_q);
    let r = cx.b.select(make_zero, sign, r);
    let r = cx.b.select(make_inf, signed_inf, r);
    let r = cx.b.select(invalid, kneg_qnan, r);
    let r = cx.b.select(d_nan, d_qnan, r);
    let r = cx.b.select(n_nan, n_qnan, r);
    cx.bitcast(r, cx.t.f32)
}

// Integer operations.

fn integer(cx: &mut Ctx<'_, '_>, v: &Valu, name: &str) -> Result<bool> {
    let two = |cx: &mut Ctx<'_, '_>| -> Result<(Value, Value)> { Ok((int(cx, v, 0)?, int(cx, v, 1)?)) };
    let three = |cx: &mut Ctx<'_, '_>| -> Result<(Value, Value, Value)> { Ok((int(cx, v, 0)?, int(cx, v, 1)?, int(cx, v, 2)?)) };
    let r = match name {
        "v_mov_b32" => raw(cx, v, 0)?,
        "v_add_nc_u32" | "v_add_nc_i32" | "v_sub_nc_u32" | "v_sub_nc_i32" | "v_subrev_nc_u32" => {
            let (a, b) = two(cx)?;
            let (a, b) = if name == "v_subrev_nc_u32" { (b, a) } else { (a, b) };
            let add = name.starts_with("v_add");
            let r = cx.b.bin(if add { BinOp::Add } else { BinOp::Sub }, a, b);
            if v.omod != 0 {
                return Err(Refusal::Form(cx.op, "an integer output modifier"));
            }
            let r = if v.clamp { saturated(cx, a, b, r, add, name.ends_with("_i32")) } else { r };
            cx.vdst(v.vdst, r);
            return Ok(true);
        }
        "v_mul_lo_u32" | "v_mul_lo_i32" => {
            let (a, b) = two(cx)?;
            cx.b.bin(BinOp::Mul, a, b)
        }
        "v_mul_hi_u32" | "v_mul_hi_i32" => {
            let (a, b) = two(cx)?;
            let ext = if name == "v_mul_hi_u32" { CastOp::ZExt } else { CastOp::SExt };
            mul_hi(cx, a, b, ext)
        }
        "v_mul_u32_u24" | "v_mul_i32_i24" | "v_mul_hi_u32_u24" | "v_mul_hi_i32_i24" | "v_mad_u32_u24" | "v_mad_i32_i24" => {
            let (a, b) = two(cx)?;
            let signed = name.contains("i24");
            let (a, b) = (to24(cx, a, signed), to24(cx, b, signed));
            if name.starts_with("v_mul_hi") {
                mul_hi(cx, a, b, if signed { CastOp::SExt } else { CastOp::ZExt })
            } else {
                let p = cx.b.bin(BinOp::Mul, a, b);
                if name.starts_with("v_mad") {
                    let c = int(cx, v, 2)?;
                    cx.b.bin(BinOp::Add, p, c)
                } else {
                    p
                }
            }
        }
        "v_and_b32" | "v_or_b32" | "v_xor_b32" | "v_xnor_b32" => {
            let (a, b) = two(cx)?;
            match name {
                "v_and_b32" => cx.b.bin(BinOp::And, a, b),
                "v_or_b32" => cx.b.bin(BinOp::Or, a, b),
                "v_xor_b32" => cx.b.bin(BinOp::Xor, a, b),
                _ => {
                    let x = cx.b.bin(BinOp::Xor, a, b);
                    let ones = cx.i32(-1);
                    cx.b.bin(BinOp::Xor, x, ones)
                }
            }
        }
        "v_not_b32" => {
            let a = int(cx, v, 0)?;
            let ones = cx.i32(-1);
            cx.b.bin(BinOp::Xor, a, ones)
        }
        "v_bfrev_b32" => {
            let a = int(cx, v, 0)?;
            cx.op_call("dx.op.unary.i32", 30, cx.t.i32, &[cx.t.i32], RN, &[a])
        }
        "v_lshlrev_b32" | "v_lshrrev_b32" | "v_ashrrev_i32" => {
            let (s, a) = two(cx)?;
            let m = cx.i32(31);
            let s = cx.b.bin(BinOp::And, s, m);
            let op = match name {
                "v_lshlrev_b32" => BinOp::Shl,
                "v_lshrrev_b32" => BinOp::LShr,
                _ => BinOp::AShr,
            };
            cx.b.bin(op, a, s)
        }
        "v_bfe_u32" | "v_bfe_i32" => {
            let (a, o, w) = three(cx)?;
            let m = cx.i32(31);
            let o = cx.b.bin(BinOp::And, o, m);
            let w = cx.b.bin(BinOp::And, w, m);
            bfe(cx, a, o, w, name == "v_bfe_i32")
        }
        "v_bfi_b32" => {
            let (m, a, b) = three(cx)?;
            let x = cx.b.bin(BinOp::And, m, a);
            let ones = cx.i32(-1);
            let nm = cx.b.bin(BinOp::Xor, m, ones);
            let y = cx.b.bin(BinOp::And, nm, b);
            cx.b.bin(BinOp::Or, x, y)
        }
        "v_bfm_b32" => {
            let (w, o) = two(cx)?;
            let m31 = cx.i32(31);
            let w = cx.b.bin(BinOp::And, w, m31);
            let o = cx.b.bin(BinOp::And, o, m31);
            let one = cx.i32(1);
            let m = cx.b.bin(BinOp::Shl, one, w);
            let m = cx.b.bin(BinOp::Sub, m, one);
            cx.b.bin(BinOp::Shl, m, o)
        }
        "v_alignbit_b32" | "v_alignbyte_b32" => {
            // ({a, b} >> shift) & 0xffffffff.
            let (a, b, s) = three(cx)?;
            let s = if name == "v_alignbyte_b32" {
                let m = cx.i32(3);
                let s = cx.b.bin(BinOp::And, s, m);
                let k8 = cx.i32(8);
                cx.b.bin(BinOp::Mul, s, k8)
            } else {
                let m = cx.i32(31);
                cx.b.bin(BinOp::And, s, m)
            };
            let lo = cx.b.bin(BinOp::LShr, b, s);
            let k32 = cx.i32(32);
            let up = cx.b.bin(BinOp::Sub, k32, s);
            let k31 = cx.i32(31);
            let up = cx.b.bin(BinOp::And, up, k31);
            let hi = cx.b.bin(BinOp::Shl, a, up);
            let zero = cx.i32(0);
            let none = cx.b.cmp(Pred::IEq, s, zero);
            let hi = cx.b.select(none, zero, hi);
            cx.b.bin(BinOp::Or, lo, hi)
        }
        "v_bcnt_u32_b32" => {
            let (a, b) = two(cx)?;
            let n = bits_op(cx, 31, a);
            cx.b.bin(BinOp::Add, n, b)
        }
        "v_ffbl_b32" => {
            let a = int(cx, v, 0)?;
            bits_op(cx, 32, a)
        }
        "v_ffbh_u32" | "v_ffbh_i32" => {
            let a = int(cx, v, 0)?;
            // DXIL's FirstbitHi and FirstbitSHi count from the top, and give -1 for no such bit, as the console does.
            bits_op(cx, if name == "v_ffbh_u32" { 33 } else { 34 }, a)
        }
        "v_min_i32" | "v_max_i32" | "v_min_u32" | "v_max_u32" => {
            let (a, b) = two(cx)?;
            binary_i(cx, minmax(name), a, b)
        }
        "v_min3_i32" | "v_max3_i32" | "v_min3_u32" | "v_max3_u32" => {
            let (a, b, c) = three(cx)?;
            let code = minmax(&name.replacen('3', "", 1));
            let t = binary_i(cx, code, a, b);
            binary_i(cx, code, t, c)
        }
        "v_med3_i32" | "v_med3_u32" => {
            let (a, b, c) = three(cx)?;
            let (min, max) = if name == "v_med3_i32" { (38, 37) } else { (40, 39) };
            let lo = binary_i(cx, min, a, b);
            let hi = binary_i(cx, max, a, b);
            let t = binary_i(cx, min, hi, c);
            binary_i(cx, max, lo, t)
        }
        "v_lshl_add_u32" | "v_add_lshl_u32" | "v_lshl_or_b32" | "v_and_or_b32" | "v_or3_b32" | "v_xor3_b32" | "v_add3_u32"
        | "v_xad_u32" => {
            let (a, b, c) = three(cx)?;
            let m31 = cx.i32(31);
            match name {
                "v_lshl_add_u32" | "v_lshl_or_b32" => {
                    let s = cx.b.bin(BinOp::And, b, m31);
                    let t = cx.b.bin(BinOp::Shl, a, s);
                    cx.b.bin(if name == "v_lshl_add_u32" { BinOp::Add } else { BinOp::Or }, t, c)
                }
                "v_add_lshl_u32" => {
                    let t = cx.b.bin(BinOp::Add, a, b);
                    let s = cx.b.bin(BinOp::And, c, m31);
                    cx.b.bin(BinOp::Shl, t, s)
                }
                "v_and_or_b32" => {
                    let t = cx.b.bin(BinOp::And, a, b);
                    cx.b.bin(BinOp::Or, t, c)
                }
                "v_or3_b32" => {
                    let t = cx.b.bin(BinOp::Or, a, b);
                    cx.b.bin(BinOp::Or, t, c)
                }
                "v_xor3_b32" => {
                    let t = cx.b.bin(BinOp::Xor, a, b);
                    cx.b.bin(BinOp::Xor, t, c)
                }
                "v_xad_u32" => {
                    let t = cx.b.bin(BinOp::Xor, a, b);
                    cx.b.bin(BinOp::Add, t, c)
                }
                _ => {
                    let t = cx.b.bin(BinOp::Add, a, b);
                    cx.b.bin(BinOp::Add, t, c)
                }
            }
        }
        "v_sad_u8" | "v_sad_hi_u8" | "v_sad_u16" => {
            let (a, b, c) = three(cx)?;
            let width = if name == "v_sad_u16" { 16 } else { 8 };
            let mut sum = cx.i32(0);
            for k in 0..32 / width {
                let (shift, mask) = (cx.i32(i64::from(width * k)), cx.i32((1 << width) - 1));
                let x = cx.b.bin(BinOp::LShr, a, shift);
                let x = cx.b.bin(BinOp::And, x, mask);
                let y = cx.b.bin(BinOp::LShr, b, shift);
                let y = cx.b.bin(BinOp::And, y, mask);
                let hi = binary_i(cx, 39, x, y);
                let lo = binary_i(cx, 40, x, y);
                let d = cx.b.bin(BinOp::Sub, hi, lo);
                sum = cx.b.bin(BinOp::Add, sum, d);
            }
            if name == "v_sad_hi_u8" {
                let k = cx.i32(16);
                sum = cx.b.bin(BinOp::Shl, sum, k);
            }
            cx.b.bin(BinOp::Add, sum, c)
        }
        "v_sad_u32" => {
            let (a, b, c) = three(cx)?;
            let hi = binary_i(cx, 39, a, b);
            let lo = binary_i(cx, 40, a, b);
            let d = cx.b.bin(BinOp::Sub, hi, lo);
            cx.b.bin(BinOp::Add, d, c)
        }
        "v_perm_b32" => perm(cx, v)?,
        "v_cvt_pk_u16_u32" | "v_cvt_pk_i16_i32" => {
            let (a, b) = two(cx)?;
            let signed = name == "v_cvt_pk_i16_i32";
            let mut out = [a, b];
            for x in &mut out {
                *x = if signed {
                    let (lo, hi) = (cx.i32(-32768), cx.i32(32767));
                    let t = binary_i(cx, 37, *x, lo);
                    binary_i(cx, 38, t, hi)
                } else {
                    let hi = cx.i32(65535);
                    binary_i(cx, 40, *x, hi)
                };
                let m = cx.i32(0xffff);
                *x = cx.b.bin(BinOp::And, *x, m);
            }
            let k16 = cx.i32(16);
            let hi = cx.b.bin(BinOp::Shl, out[1], k16);
            cx.b.bin(BinOp::Or, out[0], hi)
        }
        _ => return Ok(false),
    };
    iout(cx, v, r)?;
    Ok(true)
}

fn minmax(name: &str) -> i64 {
    match name {
        "v_max_i32" => 37,
        "v_min_i32" => 38,
        "v_max_u32" => 39,
        _ => 40,
    }
}

fn mul_hi(cx: &mut Ctx<'_, '_>, a: Value, b: Value, ext: CastOp) -> Value {
    let i64_ty = cx.i64_ty();
    let wa = cx.b.cast(ext, a, i64_ty);
    let wb = cx.b.cast(ext, b, i64_ty);
    let p = cx.b.bin(BinOp::Mul, wa, wb);
    cx.split(p).1
}

/// The low 24 bits, sign-extended when `signed`.
fn to24(cx: &mut Ctx<'_, '_>, x: Value, signed: bool) -> Value {
    let k8 = cx.i32(8);
    let t = cx.b.bin(BinOp::Shl, x, k8);
    cx.b.bin(if signed { BinOp::AShr } else { BinOp::LShr }, t, k8)
}

/// `v_perm_b32 d, a, b, selector`: each result byte picks a byte of `{a, b}` (b is bytes 0-3) by its selector byte:
/// 0-7 that byte, 8-11 the sign of byte 1, 3, 5 or 7 replicated, 12 zero and 13-255 0xff.
fn perm(cx: &mut Ctx<'_, '_>, v: &Valu) -> Result<Value> {
    let sel = match source(cx, v, 2)? {
        Operand::Literal(x) => x,
        Operand::Int(n) => n as u32,
        _ => {
            let (a, b, sel) = (int(cx, v, 0)?, int(cx, v, 1)?, int(cx, v, 2)?);
            let both = cx.join(b, a);
            return Ok(perm_by(cx, both, sel));
        }
    };
    let (a, b) = (int(cx, v, 0)?, int(cx, v, 1)?);
    let both = cx.join(b, a);
    let mut r = cx.i32(0);
    for i in 0..4 {
        let s = (sel >> (8 * i)) & 0xff;
        let byte = match s {
            0..=7 => {
                let k = cx.i64(i64::from(s) * 8);
                let t = cx.b.bin(BinOp::LShr, both, k);
                let t = cx.b.cast(CastOp::Trunc, t, cx.t.i32);
                let m = cx.i32(0xff);
                cx.b.bin(BinOp::And, t, m)
            }
            8..=11 => {
                // The sign of byte 1, 3, 5 or 7, replicated.
                let bit = [15, 31, 47, 63][(s - 8) as usize];
                let k = cx.i64(bit);
                let t = cx.b.bin(BinOp::LShr, both, k);
                let t = cx.b.cast(CastOp::Trunc, t, cx.t.i32);
                let one = cx.i32(1);
                let t = cx.b.bin(BinOp::And, t, one);
                let m = cx.i32(0xff);
                cx.b.bin(BinOp::Mul, t, m)
            }
            12 => cx.i32(0),
            _ => cx.i32(0xff),
        };
        let k = cx.i32(8 * i);
        let byte = cx.b.bin(BinOp::Shl, byte, k);
        r = cx.b.bin(BinOp::Or, r, byte);
    }
    Ok(r)
}

/// [`perm`] of the 64 bits `both` by a selector known only as the shader runs: each byte's four outcomes worked out
/// and the one its selector byte names picked.
fn perm_by(cx: &mut Ctx<'_, '_>, both: Value, sel: Value) -> Value {
    let i64_ty = cx.i64_ty();
    let mut r = cx.i32(0);
    for i in 0..4 {
        let k = cx.i32(8 * i);
        let s = cx.b.bin(BinOp::LShr, sel, k);
        let ff = cx.i32(0xff);
        let s = cx.b.bin(BinOp::And, s, ff);
        let seven = cx.i32(7);
        let at = cx.b.bin(BinOp::And, s, seven);
        let three = cx.i32(3);
        let at = cx.b.bin(BinOp::Shl, at, three);
        let at = cx.zext(at, i64_ty);
        let t = cx.b.bin(BinOp::LShr, both, at);
        let t = cx.b.cast(CastOp::Trunc, t, cx.t.i32);
        let byte = cx.b.bin(BinOp::And, t, ff);
        let low = cx.b.bin(BinOp::And, s, three);
        let four = cx.i32(4);
        let bit = cx.b.bin(BinOp::Shl, low, four);
        let fifteen = cx.i32(15);
        let bit = cx.b.bin(BinOp::Add, bit, fifteen);
        let bit = cx.zext(bit, i64_ty);
        let t = cx.b.bin(BinOp::LShr, both, bit);
        let t = cx.b.cast(CastOp::Trunc, t, cx.t.i32);
        let one = cx.i32(1);
        let t = cx.b.bin(BinOp::And, t, one);
        let sign = cx.b.bin(BinOp::Mul, t, ff);
        let (eight, twelve) = (cx.i32(8), cx.i32(12));
        let zero = cx.i32(0);
        let is_twelve = cx.b.cmp(Pred::IEq, s, twelve);
        let constant = cx.b.select(is_twelve, zero, ff);
        let below_twelve = cx.b.cmp(Pred::IUlt, s, twelve);
        let x = cx.b.select(below_twelve, sign, constant);
        let below_eight = cx.b.cmp(Pred::IUlt, s, eight);
        let x = cx.b.select(below_eight, byte, x);
        let x = cx.b.bin(BinOp::Shl, x, k);
        r = cx.b.bin(BinOp::Or, r, x);
    }
    r
}

// Relative moves.

/// `v_movrels_b32` (`v[d] = v[s + M0]`), `v_movreld_b32` (`v[d + M0] = s`), `v_movrelsd_b32` (both by M0) and
/// `v_movrelsd_2_b32` (the source by M0's bits 0-9, the destination by bits 16-25, as the ISA's pseudocode has them;
/// its summary table says bits 0-7 for the source). An index past the program's VGPR
/// allocation is out of range, as RDNA2 defines it: a source there reads v0, and a destination there isn't written.
/// A relative source must be a VGPR.
fn relative(cx: &mut Ctx<'_, '_>, v: &Valu, name: &str) -> Result<()> {
    if cx.dpp.is_some() || cx.sdwa.is_some() {
        return Err(Refusal::Form(cx.op, "DPP or SDWA on a relative move"));
    }
    let m0 = cx.src(Operand::M0)?;
    let field = |cx: &mut Ctx<'_, '_>, shift: i64, mask: i64| {
        let k = cx.i32(shift);
        let x = cx.b.bin(BinOp::LShr, m0, k);
        let mask = cx.i32(mask);
        cx.b.bin(BinOp::And, x, mask)
    };
    let (from, to) = match name {
        "v_movrels_b32" => (Some(m0), None),
        "v_movreld_b32" => (None, Some(m0)),
        "v_movrelsd_b32" => (Some(m0), Some(m0)),
        _ => (Some(field(cx, 0, 0x3FF)), Some(field(cx, 16, 0x3FF))),
    };
    let x = match from {
        Some(index) => {
            let Operand::Vgpr(base) = source(cx, v, 0)? else {
                return Err(Refusal::Form(cx.op, "a relative source that isn't a VGPR"));
            };
            if ((v.abs | v.neg) & 1) != 0 {
                return Err(Refusal::Form(cx.op, "float modifiers on an integer source"));
            }
            relative_read(cx, base, index)
        }
        None => int(cx, v, 0)?,
    };
    match to {
        None => iout(cx, v, x),
        Some(index) => {
            if v.clamp || v.omod != 0 {
                return Err(Refusal::Form(cx.op, "an integer clamp or output modifier"));
            }
            relative_write(cx, v.vdst, index, x);
            Ok(())
        }
    }
}

/// `v[base + index]`, or v0 where that is past the VGPR allocation.
fn relative_read(cx: &mut Ctx<'_, '_>, base: u8, index: Value) -> Value {
    let k = cx.i32(base.into());
    let at = cx.b.bin(BinOp::Add, k, index);
    let mut x = cx.get(cx.vgpr(0));
    for n in u16::from(base)..cx.vgprs.min(256) {
        let k = cx.i32(n.into());
        let hit = cx.b.cmp(Pred::IEq, at, k);
        let r = cx.get(cx.vgpr(n as u8));
        x = cx.b.select(hit, r, x);
    }
    x
}

/// Writes `x` to `v[base + index]` in the lanes EXEC enables, and nowhere where that is past the VGPR allocation. A
/// sum that wraps past 2^32 is below `base`, so it writes nothing either.
fn relative_write(cx: &mut Ctx<'_, '_>, base: u8, index: Value, x: Value) {
    let k = cx.i32(base.into());
    let at = cx.b.bin(BinOp::Add, k, index);
    for n in u16::from(base)..cx.vgprs.min(256) {
        let k = cx.i32(n.into());
        let hit = cx.b.cmp(Pred::IEq, at, k);
        let old = cx.get(cx.vgpr(n as u8));
        let r = cx.b.select(hit, x, old);
        cx.vdst(n as u8, r);
    }
}

// Lane masks and cross-lane operations.

fn lanes(cx: &mut Ctx<'_, '_>, v: &Valu, name: &str) -> Result<bool> {
    match name {
        "v_nop" | "v_pipeflush" | "v_clrexcp" => {}
        "v_cndmask_b32" => {
            let (a, b) = (raw(cx, v, 0)?, raw(cx, v, 1)?);
            let m = mask(cx, v, 2)?;
            let bit = lane_of(cx, m);
            let r = cx.b.select(bit, b, a);
            iout(cx, v, r)?;
        }
        "v_add_co_u32" | "v_sub_co_u32" | "v_subrev_co_u32" | "v_add_co_ci_u32" | "v_sub_co_ci_u32" | "v_subrev_co_ci_u32" => {
            let (mut a, mut b) = (int(cx, v, 0)?, int(cx, v, 1)?);
            if name.starts_with("v_subrev") {
                std::mem::swap(&mut a, &mut b);
            }
            let i64_ty = cx.i64_ty();
            let (wa, wb) = (cx.zext(a, i64_ty), cx.zext(b, i64_ty));
            let add = name.starts_with("v_add");
            let op = if add { BinOp::Add } else { BinOp::Sub };
            let mut t = cx.b.bin(op, wa, wb);
            if name.contains("_ci_") {
                let m = mask(cx, v, 2)?;
                let bit = lane_of(cx, m);
                let c = cx.zext(bit, i64_ty);
                t = cx.b.bin(op, t, c);
            }
            let (r, hi) = cx.split(t);
            let zero = cx.i32(0);
            let carry = cx.b.cmp(Pred::INe, hi, zero);
            if v.clamp {
                return Err(Refusal::Form(cx.op, "an integer clamp"));
            }
            cx.vdst(v.vdst, r);
            mask_out(cx, v.sdst, carry)?;
        }
        "v_mad_u64_u32" | "v_mad_i64_i32" => {
            let (a, b) = (int(cx, v, 0)?, int(cx, v, 1)?);
            let signed = name == "v_mad_i64_i32";
            let c = cx.src64(source(cx, v, 2)?, signed)?;
            let ext = if signed { CastOp::SExt } else { CastOp::ZExt };
            let i64_ty = cx.i64_ty();
            let (wa, wb) = (cx.b.cast(ext, a, i64_ty), cx.b.cast(ext, b, i64_ty));
            let p = cx.b.bin(BinOp::Mul, wa, wb);
            let r = cx.b.bin(BinOp::Add, p, c);
            let carry = if signed {
                // Signed overflow of the add: p and c agree in sign and r doesn't.
                let x = cx.b.bin(BinOp::Xor, p, r);
                let y = cx.b.bin(BinOp::Xor, c, r);
                let o = cx.b.bin(BinOp::And, x, y);
                let zero = cx.i64(0);
                cx.b.cmp(Pred::ISlt, o, zero)
            } else {
                cx.b.cmp(Pred::IUlt, r, p)
            };
            let (lo, hi) = cx.split(r);
            pair_out(cx, v.vdst, lo, hi)?;
            mask_out(cx, v.sdst, carry)?;
        }
        "v_readfirstlane_b32" => {
            let r = if cx.layout() == Layout::Pairs {
                let (x0, x1) = (cx.with_sub(0, |cx| int(cx, v, 0))?, cx.with_sub(1, |cx| int(cx, v, 0))?);
                let (e0, e1) = (cx.get(EXEC), cx.get(EXEC + 1));
                // The upper half's first lane only when the lower half has none and it has one; an empty EXEC reads
                // console lane 0, as the hardware does.
                let zero = cx.i32(0);
                let none_low = cx.b.cmp(Pred::IEq, e0, zero);
                let some_high = cx.b.cmp(Pred::INe, e1, zero);
                let high = cx.b.bin(BinOp::And, none_low, some_high);
                let (f0, f1) = (first_lane(cx, e0), first_lane(cx, e1));
                let (r0, r1) = (read_lane(cx, x0, f0), read_lane(cx, x1, f1));
                cx.b.select(high, r1, r0)
            } else {
                let x = int(cx, v, 0)?;
                let exec = cx.get(EXEC);
                let first = first_lane(cx, exec);
                read_lane(cx, x, first)
            };
            let d = Operand::scalar(v.vdst).ok_or(Refusal::Form(cx.op, "a vector destination"))?;
            cx.dst(d, r)?;
        }
        "v_readlane_b32" => {
            let lane = int(cx, v, 1)?;
            let m = cx.i32(31);
            let low = cx.b.bin(BinOp::And, lane, m);
            let r = if cx.layout() == Layout::Pairs {
                let (x0, x1) = (cx.with_sub(0, |cx| int(cx, v, 0))?, cx.with_sub(1, |cx| int(cx, v, 0))?);
                let (r0, r1) = (read_lane(cx, x0, low), read_lane(cx, x1, low));
                let k = cx.i32(32);
                let bit = cx.b.bin(BinOp::And, lane, k);
                let zero = cx.i32(0);
                let high = cx.b.cmp(Pred::INe, bit, zero);
                cx.b.select(high, r1, r0)
            } else if cx.layout() == Layout::Lower {
                // The upper half has no pixels: its registers read 0.
                let x = int(cx, v, 0)?;
                let r = read_lane(cx, x, low);
                let (k, zero) = (cx.i32(32), cx.i32(0));
                let bit = cx.b.bin(BinOp::And, lane, k);
                let high = cx.b.cmp(Pred::INe, bit, zero);
                cx.b.select(high, zero, r)
            } else {
                let x = int(cx, v, 0)?;
                read_lane(cx, x, low)
            };
            let d = Operand::scalar(v.vdst).ok_or(Refusal::Form(cx.op, "a vector destination"))?;
            cx.dst(d, r)?;
        }
        "v_writelane_b32" => {
            // Writes one lane whatever EXEC holds; in pairs, lane 32 and up is a thread's second console lane.
            let x = int(cx, v, 0)?;
            let lane = int(cx, v, 1)?;
            let m = cx.i32(31);
            let low = cx.b.bin(BinOp::And, lane, m);
            let here = cx.lane();
            let mut mine = cx.b.cmp(Pred::IEq, here, low);
            if cx.layout() == Layout::Lower {
                // A write to the upper half, which has no pixels, goes nowhere.
                let (k, zero) = (cx.i32(32), cx.i32(0));
                let bit = cx.b.bin(BinOp::And, lane, k);
                let low_half = cx.b.cmp(Pred::IEq, bit, zero);
                mine = cx.b.bin(BinOp::And, mine, low_half);
            }
            let subs: &[u8] = if cx.layout() == Layout::Pairs { &[0, 1] } else { &[0] };
            for &sub in subs {
                let mine = if cx.layout() == Layout::Pairs {
                    let k = cx.i32(32);
                    let bit = cx.b.bin(BinOp::And, lane, k);
                    let want = cx.i32(32 * i64::from(sub));
                    let half = cx.b.cmp(Pred::IEq, bit, want);
                    cx.b.bin(BinOp::And, mine, half)
                } else {
                    mine
                };
                let slot = cx.with_sub(sub, |cx| cx.vgpr(v.vdst));
                let old = cx.get(slot);
                let r = cx.b.select(mine, x, old);
                cx.set(slot, r);
            }
        }
        "v_mbcnt_lo_u32_b32" | "v_mbcnt_hi_u32_b32" => {
            // The bits of the mask's half below this console lane: all of the low half for a lane above it, none of
            // the high half for a lane below it.
            let (m, add) = (int(cx, v, 0)?, int(cx, v, 1)?);
            let upper = cx.layout() == Layout::Pairs && cx.sub() == 1;
            let lo = name == "v_mbcnt_lo_u32_b32";
            let r = if lo && upper {
                let n = bits_op(cx, 31, m);
                cx.b.bin(BinOp::Add, n, add)
            } else if lo || upper {
                let bit = cx.lane_bit();
                let one = cx.i32(1);
                let below = cx.b.bin(BinOp::Sub, bit, one);
                let x = cx.b.bin(BinOp::And, m, below);
                let n = bits_op(cx, 31, x);
                cx.b.bin(BinOp::Add, n, add)
            } else {
                add
            };
            iout(cx, v, r)?;
        }
        "v_swap_b32" => {
            let Some(Operand::Vgpr(src)) = v.src[0] else { return Err(Refusal::Form(cx.op, "a source that isn't a VGPR")) };
            let a = cx.get(cx.vgpr(v.vdst));
            let b = cx.get(cx.vgpr(src));
            cx.vdst(v.vdst, b);
            cx.vdst(src, a);
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// The lowest set bit of a mask, or 0 when it is empty.
fn first_lane(cx: &mut Ctx<'_, '_>, mask: Value) -> Value {
    let first = bits_op(cx, 32, mask);
    let zero = cx.i32(0);
    let none = cx.b.cmp(Pred::ISlt, first, zero);
    cx.b.select(none, zero, first)
}

/// Lane operations that read or write both of a thread's console lanes at once in pairs: lowered once, not per pass.
pub(super) fn once(op: Op) -> bool {
    matches!(op, Op::VReadfirstlaneB32 | Op::VReadlaneB32 | Op::VWritelaneB32)
}

pub(super) fn read_lane(cx: &mut Ctx<'_, '_>, x: Value, lane: Value) -> Value {
    cx.op_call("dx.op.waveReadLaneAt.i32", 117, cx.t.i32, &[cx.t.i32, cx.t.i32], super::NU, &[x, lane])
}

// Compares.

fn cmp(cx: &mut Ctx<'_, '_>, v: &Valu, rest: &str) -> Result<()> {
    let (cond, ty) = rest.rsplit_once('_').ok_or(Refusal::Op(cx.op))?;
    let bit = match ty {
        "f32" | "f64" => {
            let (a, b) = if ty == "f32" { (f(cx, v, 0)?, f(cx, v, 1)?) } else { (f64_src(cx, v, 0)?, f64_src(cx, v, 1)?) };
            if cond == "class" {
                if ty == "f64" {
                    return Err(Refusal::Op(cx.op));
                }
                let m = int(cx, v, 1)?;
                class(cx, a, m)
            } else {
                float_compare(cx, cond, a, b)?
            }
        }
        "f16" => {
            let (a, b) = (super::f16::src(cx, v, 0)?, super::f16::src(cx, v, 1)?);
            if cond == "class" {
                let (h, m) = (super::f16::bits(cx, v, 0, true)?, super::f16::bits(cx, v, 1, false)?);
                super::f16::class(cx, h, m)
            } else {
                float_compare(cx, cond, a, b)?
            }
        }
        "i16" | "u16" => {
            let signed = ty == "i16";
            let (a, b) = (super::half::int16(cx, v, 0, signed)?, super::half::int16(cx, v, 1, signed)?);
            compare(cx, cond, !signed, a, b).ok_or(Refusal::Op(cx.op))?
        }
        "i32" | "u32" | "i64" | "u64" => {
            let wide = ty.ends_with("64");
            let (a, b) = if wide {
                let signed = ty == "i64";
                (cx.src64(source(cx, v, 0)?, signed)?, cx.src64(source(cx, v, 1)?, signed)?)
            } else {
                (int(cx, v, 0)?, int(cx, v, 1)?)
            };
            match cond {
                "f" => cx.b.module.i1(false),
                "t" => cx.b.module.i1(true),
                _ => compare(cx, cond, ty.starts_with('u'), a, b).ok_or(Refusal::Op(cx.op))?,
            }
        }
        _ => return Err(Refusal::Op(cx.op)),
    };
    let dst = match v.enc {
        Some(ValuEnc::Vop3) => v.sdst,
        _ => v.sdst.or(Some(Operand::VccLo)),
    };
    mask_out(cx, dst, bit)
}

/// A float compare's result, by its condition.
fn float_compare(cx: &mut Ctx<'_, '_>, cond: &str, a: Value, b: Value) -> Result<Value> {
    let pred = match cond {
        "f" => Pred::FFalse,
        "lt" => Pred::FOlt,
        "eq" => Pred::FOeq,
        "le" => Pred::FOle,
        "gt" => Pred::FOgt,
        "lg" => Pred::FOne,
        "ge" => Pred::FOge,
        "o" => Pred::FOrd,
        "u" => Pred::FUno,
        "nge" => Pred::FUlt,
        "nlg" => Pred::FUeq,
        "ngt" => Pred::FUle,
        "nle" => Pred::FUgt,
        "neq" => Pred::FUne,
        "nlt" => Pred::FUge,
        "tru" => Pred::FTrue,
        _ => return Err(Refusal::Op(cx.op)),
    };
    Ok(cx.b.cmp(pred, a, b))
}

/// `v_cmp_class_f32`: whether the value's class is in the mask (bit 0 signalling NaN, 1 quiet NaN, 2 -inf, 3 -normal,
/// 4 -denormal, 5 -0, 6 +0, 7 +denormal, 8 +normal, 9 +inf).
fn class(cx: &mut Ctx<'_, '_>, a: Value, mask: Value) -> Value {
    let x = ibits(cx, a);
    let k = |cx: &mut Ctx<'_, '_>, v: i64| cx.i32(v);
    let (k23, k255, kmant, k31, zero) = (k(cx, 23), k(cx, 255), k(cx, 0x7f_ffff), k(cx, 31), k(cx, 0));
    let e = cx.b.bin(BinOp::LShr, x, k23);
    let e = cx.b.bin(BinOp::And, e, k255);
    let mant = cx.b.bin(BinOp::And, x, kmant);
    let neg = cx.b.bin(BinOp::LShr, x, k31);
    let neg = cx.b.cmp(Pred::INe, neg, zero);
    let e_max = cx.b.cmp(Pred::IEq, e, k255);
    let e_zero = cx.b.cmp(Pred::IEq, e, zero);
    let m_zero = cx.b.cmp(Pred::IEq, mant, zero);
    let k22 = cx.i32(22);
    let quiet = cx.b.bin(BinOp::LShr, mant, k22);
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
    let one = cx.i32(1);
    let bit = cx.b.bin(BinOp::Shl, one, r);
    let hit = cx.b.bin(BinOp::And, mask, bit);
    cx.b.cmp(Pred::INe, hit, zero)
}

// Doubles.

fn f64_src(cx: &mut Ctx<'_, '_>, v: &Valu, i: usize) -> Result<Value> {
    let o = source(cx, v, i)?;
    let bits = match o {
        // A 32-bit literal is a double's high half.
        Operand::Literal(x) => cx.i64(i64::from(x) << 32),
        o => cx.src64(o, false)?,
    };
    let f64_ty = cx.f64_ty();
    let mut x = cx.bitcast(bits, f64_ty);
    if (v.abs >> i) & 1 != 0 {
        x = cx.op_call("dx.op.unary.f64", 6, f64_ty, &[f64_ty], RN, &[x]);
    }
    if (v.neg >> i) & 1 != 0 {
        let z = cx.b.module.constant(crate::dxil::Const::Float(f64_ty, (-0.0f64).to_bits()));
        x = cx.b.bin(BinOp::Sub, Value::Const(z), x);
    }
    Ok(x)
}

fn f64_out(cx: &mut Ctx<'_, '_>, v: &Valu, x: Value) -> Result<()> {
    if v.clamp || v.omod != 0 {
        return Err(Refusal::Form(cx.op, "a double's clamp or output modifier"));
    }
    let i64_ty = cx.i64_ty();
    let bits = cx.bitcast(x, i64_ty);
    let (lo, hi) = cx.split(bits);
    pair_out(cx, v.vdst, lo, hi)
}

/// Writes `v[n:n+1]`; `v255` starts no pair.
fn pair_out(cx: &mut Ctx<'_, '_>, n: u8, lo: Value, hi: Value) -> Result<()> {
    let next = n.checked_add(1).ok_or(Refusal::Form(cx.op, "a register pair past v255"))?;
    cx.vdst(n, lo);
    cx.vdst(next, hi);
    Ok(())
}

/// The 64-bit shifts: a register pair (or a constant, a literal zero- or sign-extended as the shift is) by source 0's
/// low six bits.
fn shift64(cx: &mut Ctx<'_, '_>, v: &Valu, name: &str) -> Result<()> {
    if v.clamp || v.omod != 0 || (v.abs | v.neg) & 2 != 0 {
        return Err(Refusal::Form(cx.op, "modifiers on a 64-bit shift"));
    }
    let s = int(cx, v, 0)?;
    let m = cx.i32(63);
    let s = cx.b.bin(BinOp::And, s, m);
    let i64_ty = cx.i64_ty();
    let s = cx.zext(s, i64_ty);
    let a = cx.src64(source(cx, v, 1)?, name == "v_ashrrev_i64")?;
    let op = match name {
        "v_lshlrev_b64" => BinOp::Shl,
        "v_lshrrev_b64" => BinOp::LShr,
        _ => BinOp::AShr,
    };
    let r = cx.b.bin(op, a, s);
    let (lo, hi) = cx.split(r);
    pair_out(cx, v.vdst, lo, hi)
}

fn double(cx: &mut Ctx<'_, '_>, v: &Valu, name: &str) -> Result<()> {
    if matches!(name, "v_add_f64" | "v_mul_f64" | "v_fma_f64") && cx.round16()? != super::hwreg::Round::NearestEven {
        return Err(Refusal::Form(cx.op, "fp64 rounding other than to nearest even"));
    }
    let f64_ty = cx.f64_ty();
    match name {
        "v_add_f64" | "v_mul_f64" => {
            let (a, b) = (f64_src(cx, v, 0)?, f64_src(cx, v, 1)?);
            let r = cx.b.bin(if name == "v_add_f64" { BinOp::Add } else { BinOp::Mul }, a, b);
            f64_out(cx, v, r)
        }
        "v_min_f64" | "v_max_f64" => {
            let (a, b) = (f64_src(cx, v, 0)?, f64_src(cx, v, 1)?);
            let code = if name == "v_min_f64" { 36 } else { 35 };
            let r = cx.op_call("dx.op.binary.f64", code, f64_ty, &[f64_ty, f64_ty], RN, &[a, b]);
            f64_out(cx, v, r)
        }
        "v_fma_f64" => {
            let (a, b, c) = (f64_src(cx, v, 0)?, f64_src(cx, v, 1)?, f64_src(cx, v, 2)?);
            let r = cx.op_call("dx.op.tertiary.f64", 47, f64_ty, &[f64_ty; 3], RN, &[a, b, c]);
            f64_out(cx, v, r)
        }
        "v_cvt_f64_f32" => {
            let a = f(cx, v, 0)?;
            let r = cx.b.cast(CastOp::FPExt, a, f64_ty);
            f64_out(cx, v, r)
        }
        "v_cvt_f64_i32" | "v_cvt_f64_u32" => {
            let a = int(cx, v, 0)?;
            let r = cx.b.cast(if name == "v_cvt_f64_i32" { CastOp::SIToFP } else { CastOp::UIToFP }, a, f64_ty);
            f64_out(cx, v, r)
        }
        "v_cvt_f32_f64" => {
            let a = f64_src(cx, v, 0)?;
            let r = cx.b.cast(CastOp::FPTrunc, a, cx.t.f32);
            fout(cx, v, r)
        }
        "v_cvt_i32_f64" | "v_cvt_u32_f64" => {
            let a = f64_src(cx, v, 0)?;
            let r = to_int(cx, a, name == "v_cvt_u32_f64");
            iout(cx, v, r)
        }
        _ => Err(Refusal::Op(cx.op)),
    }
}
