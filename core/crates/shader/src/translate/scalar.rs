//! Scalar ALU instructions (SOP1, SOP2, SOPK, SOPC). They run once per wave on the console and in every host lane
//! here, on the same values, so they need no EXEC mask.

use super::{Ctx, EXEC, Refusal, Result, SCC};
use crate::dxil::{BinOp, CastOp, Pred, Value};
use crate::isa::{Fields, Inst, Operand};

pub(super) fn lower(cx: &mut Ctx<'_, '_>, inst: &Inst) -> Result<()> {
    let name = inst.op.name();
    match inst.fields {
        Fields::Sop2 { sdst, src0, src1 } => sop2(cx, name, sdst, src0, src1),
        Fields::Sop1 { sdst, src0 } => sop1(cx, name, sdst, src0),
        Fields::Sopk { sdst, simm16, .. } => sopk(cx, name, sdst, simm16),
        Fields::Sopc { src0, src1 } => sopc(cx, name, src0, src1),
        _ => Err(Refusal::Op(inst.op)),
    }
}

fn ne0(cx: &mut Ctx<'_, '_>, v: Value) -> Value {
    let zero = if cx.b.type_of(v) == cx.t.i32 { cx.i32(0) } else { cx.i64(0) };
    cx.b.cmp(Pred::INe, v, zero)
}

fn not(cx: &mut Ctx<'_, '_>, v: Value) -> Value {
    let ones = if cx.b.type_of(v) == cx.t.i32 { cx.i32(-1) } else { cx.i64(-1) };
    cx.b.bin(BinOp::Xor, v, ones)
}

/// A bitwise operation by name stem: `and`, `or`, `xor`, `andn2`, `orn2`, `nand`, `nor`, `xnor`, `andn1`, `orn1`.
fn logic(cx: &mut Ctx<'_, '_>, stem: &str, a: Value, b: Value) -> Option<Value> {
    Some(match stem {
        "and" => cx.b.bin(BinOp::And, a, b),
        "or" => cx.b.bin(BinOp::Or, a, b),
        "xor" => cx.b.bin(BinOp::Xor, a, b),
        "andn2" => {
            let nb = not(cx, b);
            cx.b.bin(BinOp::And, a, nb)
        }
        "orn2" => {
            let nb = not(cx, b);
            cx.b.bin(BinOp::Or, a, nb)
        }
        "andn1" => {
            let na = not(cx, a);
            cx.b.bin(BinOp::And, na, b)
        }
        "orn1" => {
            let na = not(cx, a);
            cx.b.bin(BinOp::Or, na, b)
        }
        "nand" => {
            let r = cx.b.bin(BinOp::And, a, b);
            not(cx, r)
        }
        "nor" => {
            let r = cx.b.bin(BinOp::Or, a, b);
            not(cx, r)
        }
        "xnor" => {
            let r = cx.b.bin(BinOp::Xor, a, b);
            not(cx, r)
        }
        _ => return None,
    })
}

/// `(x >> offset) & ((1 << width) - 1)`, sign-extended from the field's top bit when `signed` (width 0 gives 0), at the
/// width of `x`. A signed field that reaches past the register's top is `x >> offset`, arithmetic.
pub(super) fn bfe(cx: &mut Ctx<'_, '_>, x: Value, offset: Value, width: Value, signed: bool) -> Value {
    let wide = cx.b.type_of(x) != cx.t.i32;
    let k = |cx: &mut Ctx<'_, '_>, v: i64| if wide { cx.i64(v) } else { cx.i32(v) };
    let bits = if wide { 64 } else { 32 };
    let zero = k(cx, 0);
    let is_zero = cx.b.cmp(Pred::IEq, width, zero);
    if signed {
        let total = k(cx, bits);
        let mask = k(cx, bits - 1);
        let end = cx.b.bin(BinOp::Add, offset, width);
        let past = cx.b.cmp(Pred::IUge, end, total);
        let up = cx.b.bin(BinOp::Sub, total, end);
        let up = cx.b.bin(BinOp::And, up, mask);
        let down = cx.b.bin(BinOp::Sub, total, width);
        let down = cx.b.bin(BinOp::And, down, mask);
        let l = cx.b.bin(BinOp::Shl, x, up);
        let inside = cx.b.bin(BinOp::AShr, l, down);
        let beyond = cx.b.bin(BinOp::AShr, x, offset);
        let r = cx.b.select(past, beyond, inside);
        cx.b.select(is_zero, zero, r)
    } else {
        let shifted = cx.b.bin(BinOp::LShr, x, offset);
        let one = k(cx, 1);
        let m = cx.b.bin(BinOp::Shl, one, width);
        let m = cx.b.bin(BinOp::Sub, m, one);
        let full = k(cx, bits);
        let is_full = cx.b.cmp(Pred::IUge, width, full);
        let ones = k(cx, -1);
        let m = cx.b.select(is_full, ones, m);
        cx.b.bin(BinOp::And, shifted, m)
    }
}

fn sop2(cx: &mut Ctx<'_, '_>, name: &str, sdst: Operand, src0: Operand, src1: Operand) -> Result<()> {
    let wide = name.ends_with("_b64") || name.ends_with("_u64") || name.ends_with("_i64");
    if wide {
        return sop2_64(cx, name, sdst, src0, src1);
    }
    let a = cx.src(src0)?;
    let b = cx.src(src1)?;
    let (r, scc): (Value, Option<Value>) = match name {
        "s_add_u32" | "s_sub_u32" => {
            let add = name == "s_add_u32";
            let r = cx.b.bin(if add { BinOp::Add } else { BinOp::Sub }, a, b);
            let carry = if add { cx.b.cmp(Pred::IUlt, r, a) } else { cx.b.cmp(Pred::IUgt, b, a) };
            (r, Some(carry))
        }
        "s_addc_u32" | "s_subb_u32" => {
            let scc = cx.get(SCC);
            let c = cx.zext(scc, cx.t.i32);
            let i64_ty = cx.i64_ty();
            let (wa, wb, wc) = (cx.zext(a, i64_ty), cx.zext(b, i64_ty), cx.zext(c, i64_ty));
            let add = name == "s_addc_u32";
            let op = if add { BinOp::Add } else { BinOp::Sub };
            let t = cx.b.bin(op, wa, wb);
            let t = cx.b.bin(op, t, wc);
            let (r, hi) = cx.split(t);
            let carry = ne0(cx, hi);
            (r, Some(carry))
        }
        "s_add_i32" | "s_sub_i32" => {
            let add = name == "s_add_i32";
            let r = cx.b.bin(if add { BinOp::Add } else { BinOp::Sub }, a, b);
            // Signed overflow: the operands' signs agree (add) or differ (sub), and the result's differs from a's.
            let x = cx.b.bin(BinOp::Xor, a, r);
            let y = if add {
                let t = cx.b.bin(BinOp::Xor, a, b);
                not(cx, t)
            } else {
                cx.b.bin(BinOp::Xor, a, b)
            };
            let o = cx.b.bin(BinOp::And, x, y);
            let zero = cx.i32(0);
            let over = cx.b.cmp(Pred::ISlt, o, zero);
            (r, Some(over))
        }
        "s_min_i32" | "s_min_u32" | "s_max_i32" | "s_max_u32" => {
            let pred = match name {
                "s_min_i32" => Pred::ISlt,
                "s_min_u32" => Pred::IUlt,
                "s_max_i32" => Pred::ISgt,
                _ => Pred::IUgt,
            };
            let pick = cx.b.cmp(pred, a, b);
            (cx.b.select(pick, a, b), Some(pick))
        }
        "s_cselect_b32" => {
            let scc = cx.get(SCC);
            (cx.b.select(scc, a, b), None)
        }
        "s_lshl_b32" | "s_lshr_b32" | "s_ashr_i32" => {
            let mask = cx.i32(31);
            let sh = cx.b.bin(BinOp::And, b, mask);
            let op = match name {
                "s_lshl_b32" => BinOp::Shl,
                "s_lshr_b32" => BinOp::LShr,
                _ => BinOp::AShr,
            };
            let r = cx.b.bin(op, a, sh);
            let scc = ne0(cx, r);
            (r, Some(scc))
        }
        "s_lshl1_add_u32" | "s_lshl2_add_u32" | "s_lshl3_add_u32" | "s_lshl4_add_u32" => {
            let n = i64::from(name.as_bytes()[6] - b'0');
            let k = cx.i32(n);
            let s = cx.b.bin(BinOp::Shl, a, k);
            let r = cx.b.bin(BinOp::Add, s, b);
            // Carry out of the shift or the add.
            let back = cx.b.bin(BinOp::LShr, s, k);
            let lost = cx.b.cmp(Pred::INe, back, a);
            let carry = cx.b.cmp(Pred::IUlt, r, s);
            (r, Some(cx.b.bin(BinOp::Or, lost, carry)))
        }
        "s_bfm_b32" => {
            let m31 = cx.i32(31);
            let w = cx.b.bin(BinOp::And, a, m31);
            let o = cx.b.bin(BinOp::And, b, m31);
            let one = cx.i32(1);
            let m = cx.b.bin(BinOp::Shl, one, w);
            let m = cx.b.bin(BinOp::Sub, m, one);
            (cx.b.bin(BinOp::Shl, m, o), None)
        }
        "s_mul_i32" => (cx.b.bin(BinOp::Mul, a, b), None),
        "s_mul_hi_u32" | "s_mul_hi_i32" => {
            let i64_ty = cx.i64_ty();
            let op = if name == "s_mul_hi_u32" { CastOp::ZExt } else { CastOp::SExt };
            let wa = cx.b.cast(op, a, i64_ty);
            let wb = cx.b.cast(op, b, i64_ty);
            let p = cx.b.bin(BinOp::Mul, wa, wb);
            (cx.split(p).1, None)
        }
        "s_bfe_u32" | "s_bfe_i32" => {
            let m31 = cx.i32(31);
            let o = cx.b.bin(BinOp::And, b, m31);
            let k16 = cx.i32(16);
            let w = cx.b.bin(BinOp::LShr, b, k16);
            let m127 = cx.i32(0x7f);
            let w = cx.b.bin(BinOp::And, w, m127);
            let k32 = cx.i32(32);
            let lt = cx.b.cmp(Pred::IUlt, w, k32);
            let w = cx.b.select(lt, w, k32);
            let r = bfe(cx, a, o, w, name == "s_bfe_i32");
            let scc = ne0(cx, r);
            (r, Some(scc))
        }
        "s_absdiff_i32" => {
            let d = cx.b.bin(BinOp::Sub, a, b);
            let zero = cx.i32(0);
            let neg = cx.b.cmp(Pred::ISlt, d, zero);
            let nd = cx.b.bin(BinOp::Sub, zero, d);
            let r = cx.b.select(neg, nd, d);
            let scc = ne0(cx, r);
            (r, Some(scc))
        }
        "s_pack_ll_b32_b16" | "s_pack_lh_b32_b16" | "s_pack_hh_b32_b16" => {
            let lo16 = cx.i32(0xffff);
            let k16 = cx.i32(16);
            let lo = if name == "s_pack_hh_b32_b16" { cx.b.bin(BinOp::LShr, a, k16) } else { cx.b.bin(BinOp::And, a, lo16) };
            let hi = if name == "s_pack_ll_b32_b16" {
                cx.b.bin(BinOp::Shl, b, k16)
            } else {
                let himask = cx.i32(0xffff_0000);
                cx.b.bin(BinOp::And, b, himask)
            };
            (cx.b.bin(BinOp::Or, lo, hi), None)
        }
        _ => {
            let stem = name.strip_prefix("s_").and_then(|n| n.strip_suffix("_b32")).unwrap_or("");
            let r = logic(cx, stem, a, b).ok_or(Refusal::Op(cx.op))?;
            let scc = ne0(cx, r);
            (r, Some(scc))
        }
    };
    cx.dst(sdst, r)?;
    if let Some(scc) = scc {
        cx.set(SCC, scc);
    }
    Ok(())
}

fn sop2_64(cx: &mut Ctx<'_, '_>, name: &str, sdst: Operand, src0: Operand, src1: Operand) -> Result<()> {
    let signed = name.ends_with("_i64");
    let a = cx.src64(src0, signed)?;
    let (r, scc) = match name {
        "s_lshl_b64" | "s_lshr_b64" | "s_ashr_i64" => {
            let b = cx.src(src1)?;
            let m = cx.i32(63);
            let sh = cx.b.bin(BinOp::And, b, m);
            let i64_ty = cx.i64_ty();
            let sh = cx.zext(sh, i64_ty);
            let op = match name {
                "s_lshl_b64" => BinOp::Shl,
                "s_lshr_b64" => BinOp::LShr,
                _ => BinOp::AShr,
            };
            let r = cx.b.bin(op, a, sh);
            let scc = ne0(cx, r);
            (r, Some(scc))
        }
        "s_bfe_u64" | "s_bfe_i64" => {
            let b = cx.src(src1)?;
            let i64_ty = cx.i64_ty();
            let m63 = cx.i32(63);
            let o = cx.b.bin(BinOp::And, b, m63);
            let k16 = cx.i32(16);
            let w = cx.b.bin(BinOp::LShr, b, k16);
            let m127 = cx.i32(0x7f);
            let w = cx.b.bin(BinOp::And, w, m127);
            let k64 = cx.i32(64);
            let lt = cx.b.cmp(Pred::IUlt, w, k64);
            let w = cx.b.select(lt, w, k64);
            let (o, w) = (cx.zext(o, i64_ty), cx.zext(w, i64_ty));
            let r = bfe(cx, a, o, w, signed);
            let scc = ne0(cx, r);
            (r, Some(scc))
        }
        "s_bfm_b64" => {
            let b = cx.src(src1)?;
            let i64_ty = cx.i64_ty();
            let m63 = cx.i32(63);
            let (lo, _) = cx.split(a);
            let w = cx.b.bin(BinOp::And, lo, m63);
            let o = cx.b.bin(BinOp::And, b, m63);
            let (w, o) = (cx.zext(w, i64_ty), cx.zext(o, i64_ty));
            let one = cx.i64(1);
            let m = cx.b.bin(BinOp::Shl, one, w);
            let m = cx.b.bin(BinOp::Sub, m, one);
            (cx.b.bin(BinOp::Shl, m, o), None)
        }
        "s_cselect_b64" => {
            let b = cx.src64(src1, false)?;
            let scc = cx.get(SCC);
            (cx.b.select(scc, a, b), None)
        }
        _ => {
            let b = cx.src64(src1, signed)?;
            let stem = name.strip_prefix("s_").and_then(|n| n.strip_suffix("_b64")).unwrap_or("");
            let r = logic(cx, stem, a, b).ok_or(Refusal::Op(cx.op))?;
            let scc = ne0(cx, r);
            (r, Some(scc))
        }
    };
    cx.dst64(sdst, r)?;
    if let Some(scc) = scc {
        cx.set(SCC, scc);
    }
    Ok(())
}

fn sop1(cx: &mut Ctx<'_, '_>, name: &str, sdst: Operand, src0: Operand) -> Result<()> {
    let stem = name.strip_prefix("s_").unwrap_or(name);
    if let Some(op) = stem.strip_suffix("_saveexec_b32").or_else(|| stem.strip_suffix("_wrexec_b32")) {
        // EXEC = op(src, EXEC) (andn1/orn1 complement the source); saveexec writes the old EXEC, wrexec the new.
        let s = cx.src(src0)?;
        let exec = cx.get(EXEC);
        let new = logic(cx, op, s, exec).ok_or(Refusal::Op(cx.op))?;
        cx.set(EXEC, new);
        let scc = ne0(cx, new);
        cx.set(SCC, scc);
        let written = if stem.ends_with("_saveexec_b32") { exec } else { new };
        return cx.dst(sdst, written);
    }
    if let Some(op) = stem.strip_suffix("_saveexec_b64").or_else(|| stem.strip_suffix("_wrexec_b64")) {
        let s = cx.src64(src0, false)?;
        let (lo, hi) = (cx.get(EXEC), cx.get(EXEC + 1));
        let exec = cx.join(lo, hi);
        let new = logic(cx, op, s, exec).ok_or(Refusal::Op(cx.op))?;
        let (lo, hi) = cx.split(new);
        cx.set(EXEC, lo);
        cx.set(EXEC + 1, hi);
        let scc = ne0(cx, new);
        cx.set(SCC, scc);
        let written = if stem.ends_with("_saveexec_b64") { exec } else { new };
        return cx.dst64(sdst, written);
    }
    if stem == "getpc_b64" || stem == "swappc_b64" {
        let base = cx.code_address.expect("the prologue reads the code's address in a program that reads it");
        let k = cx.i64(4 * i64::from(cx.next));
        let pc = cx.b.bin(BinOp::Add, base, k);
        return cx.dst64(sdst, pc);
    }
    if matches!(stem, "ff0_i32_b64" | "ff1_i32_b64" | "flbit_i32_b64" | "flbit_i32_i64") {
        return scan64(cx, stem, sdst, src0);
    }
    if stem == "bitreplicate_b64_b32" {
        let a = cx.src(src0)?;
        let k16 = cx.i32(16);
        let high = cx.b.bin(BinOp::LShr, a, k16);
        let (lo, hi) = (spread(cx, a), spread(cx, high));
        let r = cx.join(lo, hi);
        return cx.dst64(sdst, r);
    }
    if stem.ends_with("_b64") && !stem.starts_with("bcnt") {
        return sop1_64(cx, stem, sdst, src0);
    }
    let a = cx.src(src0)?;
    let (r, scc) = match stem {
        "mov_b32" => (a, None),
        "cmov_b32" => {
            let scc = cx.get(SCC);
            let old = cx.src(sdst)?;
            (cx.b.select(scc, a, old), None)
        }
        "not_b32" => {
            let r = not(cx, a);
            let scc = ne0(cx, r);
            (r, Some(scc))
        }
        "wqm_b32" => {
            let r = wqm(cx, a);
            let scc = ne0(cx, r);
            (r, Some(scc))
        }
        "brev_b32" => (cx.op_call("dx.op.unary.i32", 30, cx.t.i32, &[cx.t.i32], super::RN, &[a]), None),
        "bcnt0_i32_b32" | "bcnt1_i32_b32" | "bcnt0_i32_b64" | "bcnt1_i32_b64" => {
            let count = |cx: &mut Ctx<'_, '_>, v: Value| cx.op_call("dx.op.unaryBits.i32", 31, cx.t.i32, &[cx.t.i32], super::RN, &[v]);
            let wide = stem.ends_with("_b64");
            let mut n = count(cx, a);
            let mut bits = 32;
            if wide {
                let hi = cx.src(next(src0).ok_or(Refusal::Form(cx.op, "a constant 64-bit source"))?)?;
                let h = count(cx, hi);
                n = cx.b.bin(BinOp::Add, n, h);
                bits = 64;
            }
            if stem.starts_with("bcnt0") {
                let total = cx.i32(bits);
                n = cx.b.bin(BinOp::Sub, total, n);
            }
            let scc = ne0(cx, n);
            (n, Some(scc))
        }
        "ff1_i32_b32" | "ff0_i32_b32" => {
            let v = if stem == "ff0_i32_b32" { not(cx, a) } else { a };
            (cx.op_call("dx.op.unaryBits.i32", 32, cx.t.i32, &[cx.t.i32], super::RN, &[v]), None)
        }
        "flbit_i32_b32" | "flbit_i32" => {
            // The count of leading zeros (or of leading sign bits for flbit_i32); -1 when there's no such bit.
            let (code, v) = if stem == "flbit_i32" { (34, a) } else { (33, a) };
            // DXIL's FirstbitHi and FirstbitSHi count from the top, and give -1 for no such bit, as the console does.
            (cx.op_call("dx.op.unaryBits.i32", code, cx.t.i32, &[cx.t.i32], super::RN, &[v]), None)
        }
        "sext_i32_i8" | "sext_i32_i16" => {
            let k = cx.i32(if stem == "sext_i32_i8" { 24 } else { 16 });
            let l = cx.b.bin(BinOp::Shl, a, k);
            (cx.b.bin(BinOp::AShr, l, k), None)
        }
        "bitset0_b32" | "bitset1_b32" => {
            let old = cx.src(sdst)?;
            let m31 = cx.i32(31);
            let i = cx.b.bin(BinOp::And, a, m31);
            let one = cx.i32(1);
            let bit = cx.b.bin(BinOp::Shl, one, i);
            let r = if stem == "bitset1_b32" {
                cx.b.bin(BinOp::Or, old, bit)
            } else {
                let nb = not(cx, bit);
                cx.b.bin(BinOp::And, old, nb)
            };
            (r, None)
        }
        "abs_i32" => {
            let zero = cx.i32(0);
            let neg = cx.b.cmp(Pred::ISlt, a, zero);
            let n = cx.b.bin(BinOp::Sub, zero, a);
            let r = cx.b.select(neg, n, a);
            let scc = ne0(cx, r);
            (r, Some(scc))
        }
        _ => return Err(Refusal::Op(cx.op)),
    };
    cx.dst(sdst, r)?;
    if let Some(scc) = scc {
        cx.set(SCC, scc);
    }
    Ok(())
}

/// The next register of a pair.
fn next(o: Operand) -> Option<Operand> {
    Some(match o {
        Operand::Sgpr(n) => Operand::Sgpr(n + 1),
        Operand::VccLo => Operand::VccHi,
        Operand::ExecLo => Operand::ExecHi,
        Operand::Ttmp(n) => Operand::Ttmp(n + 1),
        _ => return None,
    })
}

/// A 64-bit scalar source as its low and high dwords: a register pair as its two registers, a constant extended as
/// [`Ctx::src64`] extends it.
fn dwords(cx: &mut Ctx<'_, '_>, o: Operand, signed: bool) -> Result<(Value, Value)> {
    if let Some(h) = next(o) {
        return Ok((cx.src(o)?, cx.src(h)?));
    }
    let v = cx.src64(o, signed)?;
    Ok(cx.split(v))
}

/// The 64-bit bit scans on the two dwords: `s_ff0_i32_b64` and `s_ff1_i32_b64` count from the low bit, `s_flbit_i32_b64`
/// from the high bit, and `s_flbit_i32_i64` from the high bit for the first bit unlike the sign bit. The dword scanned
/// first answers where it has such a bit, else the other dword answers 32 more, else the result is -1.
fn scan64(cx: &mut Ctx<'_, '_>, stem: &str, sdst: Operand, src0: Operand) -> Result<()> {
    let (mut lo, mut hi) = dwords(cx, src0, stem.ends_with("_i64"))?;
    if stem == "ff0_i32_b64" {
        lo = not(cx, lo);
        hi = not(cx, hi);
    } else if stem == "flbit_i32_i64" {
        let k31 = cx.i32(31);
        let sign = cx.b.bin(BinOp::AShr, hi, k31);
        lo = cx.b.bin(BinOp::Xor, lo, sign);
        hi = cx.b.bin(BinOp::Xor, hi, sign);
    }
    let (first, second, code) = if stem.starts_with("ff") { (lo, hi, 32) } else { (hi, lo, 33) };
    let a = cx.op_call("dx.op.unaryBits.i32", code, cx.t.i32, &[cx.t.i32], super::RN, &[first]);
    let b = cx.op_call("dx.op.unaryBits.i32", code, cx.t.i32, &[cx.t.i32], super::RN, &[second]);
    let (zero, k32, none) = (cx.i32(0), cx.i32(32), cx.i32(-1));
    let b = cx.b.bin(BinOp::Add, b, k32);
    let in_second = cx.b.cmp(Pred::INe, second, zero);
    let b = cx.b.select(in_second, b, none);
    let in_first = cx.b.cmp(Pred::INe, first, zero);
    let r = cx.b.select(in_first, a, b);
    cx.dst(sdst, r)
}

/// The low 16 bits of `x` spread to the even bits and copied to the odd ones: bit `i` to bits `2i` and `2i + 1`.
fn spread(cx: &mut Ctx<'_, '_>, x: Value) -> Value {
    let mask = cx.i32(0xFFFF);
    let mut x = cx.b.bin(BinOp::And, x, mask);
    for (shift, mask) in [(8, 0x00FF_00FF), (4, 0x0F0F_0F0F), (2, 0x3333_3333), (1, 0x5555_5555)] {
        let k = cx.i32(shift);
        let up = cx.b.bin(BinOp::Shl, x, k);
        let both = cx.b.bin(BinOp::Or, x, up);
        let m = cx.i32(mask);
        x = cx.b.bin(BinOp::And, both, m);
    }
    let one = cx.i32(1);
    let odd = cx.b.bin(BinOp::Shl, x, one);
    cx.b.bin(BinOp::Or, x, odd)
}

fn sop1_64(cx: &mut Ctx<'_, '_>, stem: &str, sdst: Operand, src0: Operand) -> Result<()> {
    let a = cx.src64(src0, false)?;
    let (r, scc) = match stem {
        "mov_b64" => (a, None),
        "cmov_b64" => {
            let scc = cx.get(SCC);
            let old = cx.src64(sdst, false)?;
            (cx.b.select(scc, a, old), None)
        }
        "not_b64" => {
            let r = not(cx, a);
            let scc = ne0(cx, r);
            (r, Some(scc))
        }
        "wqm_b64" => {
            let r = wqm(cx, a);
            let scc = ne0(cx, r);
            (r, Some(scc))
        }
        _ => return Err(Refusal::Op(cx.op)),
    };
    cx.dst64(sdst, r)?;
    if let Some(scc) = scc {
        cx.set(SCC, scc);
    }
    Ok(())
}

/// Whole quad mode: every lane of a quad (four bits) with any lane of it set.
fn wqm(cx: &mut Ctx<'_, '_>, v: Value) -> Value {
    let wide = cx.b.type_of(v) != cx.t.i32;
    let k = |cx: &mut Ctx<'_, '_>, n: i64| if wide { cx.i64(n) } else { cx.i32(n) };
    let (one, two) = (k(cx, 1), k(cx, 2));
    let s = cx.b.bin(BinOp::LShr, v, one);
    let t = cx.b.bin(BinOp::Or, v, s);
    let s = cx.b.bin(BinOp::LShr, t, two);
    let t = cx.b.bin(BinOp::Or, t, s);
    let low = if wide { cx.i64(0x1111_1111_1111_1111) } else { cx.i32(0x1111_1111) };
    let t = cx.b.bin(BinOp::And, t, low);
    let fifteen = k(cx, 15);
    cx.b.bin(BinOp::Mul, t, fifteen)
}

fn sopk(cx: &mut Ctx<'_, '_>, name: &str, sdst: Operand, simm16: u16) -> Result<()> {
    let signed = i64::from(simm16 as i16);
    let stem = name.strip_prefix("s_").unwrap_or(name);
    if let Some(cmp) = stem.strip_prefix("cmpk_") {
        let a = cx.src(sdst)?;
        let unsigned = cmp.ends_with("_u32");
        let k = cx.i32(if unsigned { i64::from(simm16) } else { signed });
        let scc = compare(cx, &cmp[..2], unsigned, a, k).ok_or(Refusal::Op(cx.op))?;
        cx.set(SCC, scc);
        return Ok(());
    }
    match stem {
        "movk_i32" => {
            let k = cx.i32(signed);
            cx.dst(sdst, k)
        }
        "cmovk_i32" => {
            let k = cx.i32(signed);
            let old = cx.src(sdst)?;
            let scc = cx.get(SCC);
            let r = cx.b.select(scc, k, old);
            cx.dst(sdst, r)
        }
        "addk_i32" => {
            let a = cx.src(sdst)?;
            let k = cx.i32(signed);
            let r = cx.b.bin(BinOp::Add, a, k);
            let x = cx.b.bin(BinOp::Xor, a, r);
            let y = cx.b.bin(BinOp::Xor, k, r);
            let o = cx.b.bin(BinOp::And, x, y);
            let zero = cx.i32(0);
            let over = cx.b.cmp(Pred::ISlt, o, zero);
            cx.set(SCC, over);
            cx.dst(sdst, r)
        }
        "mulk_i32" => {
            let a = cx.src(sdst)?;
            let k = cx.i32(signed);
            let r = cx.b.bin(BinOp::Mul, a, k);
            cx.dst(sdst, r)
        }
        "waitcnt_vscnt" | "waitcnt_vmcnt" | "waitcnt_expcnt" | "waitcnt_lgkmcnt" | "version" => Ok(()),
        _ => Err(Refusal::Op(cx.op)),
    }
}

/// An integer comparison by its two-letter condition.
pub(super) fn compare(cx: &mut Ctx<'_, '_>, cond: &str, unsigned: bool, a: Value, b: Value) -> Option<Value> {
    let pred = match (cond, unsigned) {
        ("eq", _) => Pred::IEq,
        ("lg" | "ne", _) => Pred::INe,
        ("gt", false) => Pred::ISgt,
        ("ge", false) => Pred::ISge,
        ("lt", false) => Pred::ISlt,
        ("le", false) => Pred::ISle,
        ("gt", true) => Pred::IUgt,
        ("ge", true) => Pred::IUge,
        ("lt", true) => Pred::IUlt,
        ("le", true) => Pred::IUle,
        _ => return None,
    };
    Some(cx.b.cmp(pred, a, b))
}

fn sopc(cx: &mut Ctx<'_, '_>, name: &str, src0: Operand, src1: Operand) -> Result<()> {
    let stem = name.strip_prefix("s_").unwrap_or(name);
    let scc = if let Some(rest) = stem.strip_prefix("cmp_") {
        let (cond, ty) = rest.split_at(2);
        let (a, b) = if ty == "_u64" { (cx.src64(src0, false)?, cx.src64(src1, false)?) } else { (cx.src(src0)?, cx.src(src1)?) };
        compare(cx, cond, ty != "_i32", a, b).ok_or(Refusal::Op(cx.op))?
    } else if let Some(rest) = stem.strip_prefix("bitcmp") {
        let want = rest.starts_with('1');
        let (a, bit) = if rest.ends_with("_b64") {
            let a = cx.src64(src0, false)?;
            let b = cx.src(src1)?;
            let m = cx.i32(63);
            let b = cx.b.bin(BinOp::And, b, m);
            let i64_ty = cx.i64_ty();
            (a, cx.zext(b, i64_ty))
        } else {
            let a = cx.src(src0)?;
            let b = cx.src(src1)?;
            let m = cx.i32(31);
            (a, cx.b.bin(BinOp::And, b, m))
        };
        let s = cx.b.bin(BinOp::LShr, a, bit);
        let one = if cx.b.type_of(s) == cx.t.i32 { cx.i32(1) } else { cx.i64(1) };
        let s = cx.b.bin(BinOp::And, s, one);
        let set = ne0(cx, s);
        if want {
            set
        } else {
            let t = cx.b.module.i1(true);
            cx.b.bin(BinOp::Xor, set, t)
        }
    } else {
        return Err(Refusal::Op(cx.op));
    };
    cx.set(SCC, scc);
    Ok(())
}
