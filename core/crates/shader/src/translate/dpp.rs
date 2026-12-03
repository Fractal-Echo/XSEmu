//! DPP: a VOP1 or VOP2 operation's first source read from another lane of its row of 16 (DPP16) or its group of 8
//! (DPP8), as RDNA2 does it. DPP16's control picks the source lane (`quad_perm`, `row_shl`, `row_shr`, `row_ror`,
//! `row_mirror`, `row_half_mirror`, `row_share`, `row_xmask`). A source past the row's ends, or one off in EXEC without
//! `fetch_inactive`, is invalid: with `bound_ctrl` it reads 0, else the lane isn't written. A lane whose row is off in
//! `row_mask`, or whose bank of four lanes is off in `bank_mask`, isn't written. DPP8 picks each lane of 8 by a 3-bit
//! selector and writes every lane in EXEC, an inactive source reading 0 without `fetch_inactive`. Neither leaves its 16
//! lanes, so every layout finds the source in its own host wave, at the host lane it reads with `WaveReadLaneAt`; an
//! invalid source's lane is kept within the row too (a lane past the wave removes WARP's device).

use super::{Ctx, EXEC, Layout, Refusal, Result};
use crate::dxil::{BinOp, Pred, Value};
use crate::isa::{Dpp, Operand};

/// Source 0 as `dpp` reads it, and, where some lanes in EXEC aren't written, whether this one is.
pub(super) fn source(cx: &mut Ctx<'_, '_>, src0: Operand, dpp: &Dpp) -> Result<(Value, Option<Value>)> {
    if !matches!(src0, Operand::Vgpr(_)) {
        return Err(Refusal::Form(cx.op, "DPP of a source that isn't a VGPR"));
    }
    let h = cx.lane();
    let (from, valid, fetch_inactive, zero_invalid, masks) = match *dpp {
        Dpp::Lanes { selectors, fetch_inactive } => {
            let sel = selector(cx, h, 8, selectors);
            (within(cx, h, 8, sel), None, fetch_inactive, true, None)
        }
        Dpp::Row { ctrl, fetch_inactive, bound_ctrl, bank_mask, row_mask } => {
            let n = i64::from(ctrl & 15);
            let at = and(cx, h, 15);
            let (from, valid) = match ctrl {
                0..=0xFF => {
                    let sel = selector(cx, h, 4, ctrl.into());
                    (within(cx, h, 4, sel), None)
                }
                0x101..=0x10F => {
                    let k = cx.i32(n);
                    let s = cx.b.bin(BinOp::Add, at, k);
                    let sixteen = cx.i32(16);
                    let valid = cx.b.cmp(Pred::IUlt, s, sixteen);
                    let s = and(cx, s, 15);
                    (within(cx, h, 16, s), Some(valid))
                }
                0x111..=0x11F => {
                    let k = cx.i32(n);
                    let valid = cx.b.cmp(Pred::IUge, at, k);
                    let s = cx.b.bin(BinOp::Sub, at, k);
                    let s = and(cx, s, 15);
                    (within(cx, h, 16, s), Some(valid))
                }
                0x121..=0x12F => {
                    let k = cx.i32(n);
                    let s = cx.b.bin(BinOp::Sub, at, k);
                    let s = and(cx, s, 15);
                    (within(cx, h, 16, s), None)
                }
                0x140 => {
                    let k = cx.i32(15);
                    let s = cx.b.bin(BinOp::Xor, at, k);
                    (within(cx, h, 16, s), None)
                }
                0x141 => {
                    let k = cx.i32(7);
                    let s = cx.b.bin(BinOp::Xor, h, k);
                    (s, None)
                }
                0x150..=0x15F => {
                    let k = cx.i32(n);
                    (within(cx, h, 16, k), None)
                }
                0x160..=0x16F => {
                    let k = cx.i32(n);
                    let s = cx.b.bin(BinOp::Xor, at, k);
                    (within(cx, h, 16, s), None)
                }
                _ => return Err(Refusal::Form(cx.op, "a DPP control RDNA2 doesn't have")),
            };
            (from, valid, fetch_inactive, bound_ctrl, Some((row_mask, bank_mask)))
        }
    };
    let x = cx.src(src0)?;
    let x = match dpp {
        Dpp::Row { ctrl: 0x101..=0x12F, .. } => blocks(cx, x, h, from),
        _ => super::vector::read_lane(cx, x, from),
    };
    let valid = if fetch_inactive {
        valid
    } else {
        let exec = cx.own_mask(EXEC);
        let bit = cx.b.bin(BinOp::LShr, exec, from);
        let bit = and(cx, bit, 1);
        let zero = cx.i32(0);
        let on = cx.b.cmp(Pred::INe, bit, zero);
        Some(match valid {
            Some(v) => cx.b.bin(BinOp::And, v, on),
            None => on,
        })
    };
    let (x, mut write) = match valid {
        None => (x, None),
        Some(v) if zero_invalid => {
            let zero = cx.i32(0);
            (cx.b.select(v, x, zero), None)
        }
        Some(v) => (x, Some(v)),
    };
    if let Some((row_mask, bank_mask)) = masks {
        let row = if row_mask & 0xF == 0xF { None } else { Some(row_on(cx, h, row_mask)) };
        let bank = if bank_mask & 0xF == 0xF {
            None
        } else {
            let b = cx.i32(2);
            let b = cx.b.bin(BinOp::LShr, h, b);
            let b = and(cx, b, 3);
            Some(bit_of(cx, bank_mask.into(), b))
        };
        for on in [row, bank].into_iter().flatten() {
            write = Some(match write {
                Some(w) => cx.b.bin(BinOp::And, w, on),
                None => on,
            });
        }
    }
    Ok((x, write))
}

/// `x` at lane `from` of this lane's row, read as two reads in which each block of 8 lanes reads one block: its own
/// and the other of its row. A row shift or rotation's sources span both blocks of a row, and WARP's shuffle, on hosts
/// where it runs a wave in blocks of 8 lanes, reads such a block's sources from one block only (measured in CI: lane 2
/// of `row_shl:3` read lane 13).
fn blocks(cx: &mut Ctx<'_, '_>, x: Value, h: Value, from: Value) -> Value {
    let low = and(cx, from, 7);
    let own = and(cx, h, !7);
    let own = cx.b.bin(BinOp::Or, own, low);
    let eight = cx.i32(8);
    let other = cx.b.bin(BinOp::Xor, own, eight);
    let a = super::vector::read_lane(cx, x, own);
    let b = super::vector::read_lane(cx, x, other);
    let apart = cx.b.bin(BinOp::Xor, from, h);
    let apart = and(cx, apart, 8);
    let zero = cx.i32(0);
    let same = cx.b.cmp(Pred::IEq, apart, zero);
    cx.b.select(same, a, b)
}

/// Whether this lane's console row of 16 is on in `row_mask`.
fn row_on(cx: &mut Ctx<'_, '_>, h: Value, row_mask: u8) -> Value {
    let four = cx.i32(4);
    let row = cx.b.bin(BinOp::LShr, h, four);
    let row = match (cx.layout, cx.half) {
        (Layout::Halves, Some(half)) => {
            let (two, zero) = (cx.i32(2), cx.i32(0));
            let up = cx.b.select(half, two, zero);
            cx.b.bin(BinOp::Add, row, up)
        }
        (Layout::Pairs, _) => {
            let up = cx.i32(2 * i64::from(cx.sub));
            cx.b.bin(BinOp::Add, row, up)
        }
        _ => row,
    };
    bit_of(cx, row_mask.into(), row)
}

/// Whether bit `at` of the constant `mask` is set.
fn bit_of(cx: &mut Ctx<'_, '_>, mask: i64, at: Value) -> Value {
    let m = cx.i32(mask);
    let bit = cx.b.bin(BinOp::LShr, m, at);
    let bit = and(cx, bit, 1);
    let zero = cx.i32(0);
    cx.b.cmp(Pred::INe, bit, zero)
}

/// This lane's selector of a group of `n` (4 or 8) lanes: `log2(n)` bits of `selectors` from bit `log2(n) * (h % n)`.
fn selector(cx: &mut Ctx<'_, '_>, h: Value, n: i64, selectors: u32) -> Value {
    let bits = n.trailing_zeros() as i64;
    let at = and(cx, h, n - 1);
    let k = cx.i32(bits);
    let shift = cx.b.bin(BinOp::Mul, at, k);
    let s = cx.i32(selectors.into());
    let s = cx.b.bin(BinOp::LShr, s, shift);
    and(cx, s, n - 1)
}

/// Lane `at` of this lane's group of `n`.
fn within(cx: &mut Ctx<'_, '_>, h: Value, n: i64, at: Value) -> Value {
    let base = and(cx, h, !(n - 1));
    cx.b.bin(BinOp::Or, base, at)
}

fn and(cx: &mut Ctx<'_, '_>, x: Value, k: i64) -> Value {
    let k = cx.i32(k);
    cx.b.bin(BinOp::And, x, k)
}
