//! The DS lane operations, which move a VGPR between lanes without touching LDS: `ds_swizzle_b32` within each 32 lanes
//! by its offset's mode (FFT, rotate, quads, bitmasks), `ds_bpermute_b32` reading from the lane an address names and
//! `ds_permute_b32` writing to it, as the RDNA2 ISA gives them. A source lane off in EXEC reads 0, as does a lane no
//! `ds_permute_b32` writes to.
//!
//! A 64-lane program with a permute runs as pairs (it reaches across halves), where the other half's lanes are the
//! thread's other pass. Reads from any lane of 32 are four `WaveReadLaneAt`s in which each block of 8 lanes reads one
//! block, as WARP's shuffle needs on hosts where it runs a wave in blocks of 8 (`dpp::blocks`).

use super::{Ctx, EXEC, Layout, Refusal, Result};
use crate::dxil::{BinOp, Pred, Value};
use crate::isa::{Ds, Op};

pub(super) fn lower(cx: &mut Ctx<'_, '_>, op: Op, d: &Ds) -> Result<()> {
    if d.gds {
        return Err(Refusal::Form(op, "GDS"));
    }
    let offset = u32::from(d.offset1) << 8 | u32::from(d.offset0);
    let x = match op {
        Op::DsSwizzleB32 => {
            let h = cx.lane();
            let from = swizzled(cx, h, offset);
            let data = cx.get(cx.vgpr(d.data0));
            let v = any_lane(cx, data, from);
            let exec = cx.own_mask(EXEC);
            on_or_zero(cx, v, exec, from)
        }
        Op::DsBpermuteB32 | Op::DsPermuteB32 => {
            if cx.layout() == Layout::Lower {
                return Err(Refusal::Form(op, "a lane permutation in a 64-lane pixel program"));
            }
            if op == Op::DsBpermuteB32 { backward(cx, d, offset) } else { forward(cx, d, offset) }
        }
        _ => return Err(Refusal::Op(op)),
    };
    cx.vdst(d.vdst, x);
    Ok(())
}

/// The lanes of the console wave, and this lane's index in it.
fn wave(cx: &mut Ctx<'_, '_>) -> (u8, Value) {
    let h = cx.lane();
    if cx.layout() != Layout::Pairs {
        return (32, h);
    }
    let k = cx.i32(32 * i64::from(cx.sub()));
    (64, cx.b.bin(BinOp::Or, h, k))
}

/// `ds_bpermute_b32`: the data of lane `(address + offset) / 4`, modulo the wave's lanes.
fn backward(cx: &mut Ctx<'_, '_>, d: &Ds, offset: u32) -> Value {
    let (lanes, _) = wave(cx);
    let a = cx.get(cx.vgpr(d.addr));
    let k = cx.i32(offset.into());
    let a = cx.b.bin(BinOp::Add, a, k);
    let two = cx.i32(2);
    let s = cx.b.bin(BinOp::LShr, a, two);
    let from = and(cx, s, 31);
    let pick = |cx: &mut Ctx<'_, '_>, sub: u8| {
        cx.with_sub(sub, |cx| {
            let data = cx.get(cx.vgpr(d.data0));
            let v = any_lane(cx, data, from);
            let exec = cx.own_mask(EXEC);
            on_or_zero(cx, v, exec, from)
        })
    };
    if lanes == 32 {
        let sub = cx.sub();
        return pick(cx, sub);
    }
    let (low, high) = (pick(cx, 0), pick(cx, 1));
    let half = and(cx, s, 32);
    let zero = cx.i32(0);
    let upper = cx.b.cmp(Pred::INe, half, zero);
    cx.b.select(upper, high, low)
}

/// `ds_permute_b32`: the data of the last lane in EXEC whose `(address + offset) / 4`, modulo the wave's lanes, is this
/// lane, or 0. Every source lane is read in turn.
fn forward(cx: &mut Ctx<'_, '_>, d: &Ds, offset: u32) -> Value {
    let (lanes, me) = wave(cx);
    let mut x = cx.i32(0);
    for source in 0..lanes {
        let sub = if lanes == 64 { source / 32 } else { cx.sub() };
        let (a, data, exec) = cx.with_sub(sub, |cx| {
            let (a, data) = (cx.get(cx.vgpr(d.addr)), cx.get(cx.vgpr(d.data0)));
            (a, data, cx.own_mask(EXEC))
        });
        let at = cx.i32(i64::from(source % 32));
        let (a, data) = (super::vector::read_lane(cx, a, at), super::vector::read_lane(cx, data, at));
        let k = cx.i32(offset.into());
        let a = cx.b.bin(BinOp::Add, a, k);
        let two = cx.i32(2);
        let to = cx.b.bin(BinOp::LShr, a, two);
        let to = and(cx, to, i64::from(lanes) - 1);
        let here = cx.b.cmp(Pred::IEq, to, me);
        let on = and(cx, exec, 1 << (source % 32));
        let zero = cx.i32(0);
        let on = cx.b.cmp(Pred::INe, on, zero);
        let take = cx.b.bin(BinOp::And, here, on);
        x = cx.b.select(take, data, x);
    }
    x
}

/// The lane of this one's 32 that `ds_swizzle_b32` with `offset` reads, from the RDNA2 ISA's pseudocode: FFT from
/// 0xE000, rotate from 0xC000 (right with bit 10), groups of 4 lanes by 2-bit selectors with bit 15, else
/// `((lane & and) | or) ^ xor` with the masks in bits 0-4, 5-9 and 10-14.
fn swizzled(cx: &mut Ctx<'_, '_>, h: Value, offset: u32) -> Value {
    let mask = i64::from(offset & 31);
    if offset >= 0xE000 {
        let mut reversed = cx.i32(0);
        for bit in 0..5 {
            let b = and(cx, h, 1 << bit);
            let b = if bit < 2 {
                let k = cx.i32(4 - 2 * bit);
                cx.b.bin(BinOp::Shl, b, k)
            } else {
                let k = cx.i32(2 * bit - 4);
                cx.b.bin(BinOp::LShr, b, k)
            };
            reversed = cx.b.bin(BinOp::Or, reversed, b);
        }
        let k = cx.i32(i64::from((offset & 31).count_ones()));
        let j = cx.b.bin(BinOp::LShr, reversed, k);
        let kept = and(cx, h, mask);
        return cx.b.bin(BinOp::Or, j, kept);
    }
    if offset >= 0xC000 {
        let rotate = i64::from(offset >> 5 & 31);
        let rotate = if offset & 0x400 != 0 { -rotate } else { rotate };
        let k = cx.i32(rotate);
        let moved = cx.b.bin(BinOp::Add, h, k);
        let moved = and(cx, moved, !mask & 31);
        let kept = and(cx, h, mask);
        return cx.b.bin(BinOp::Or, moved, kept);
    }
    if offset & 0x8000 != 0 {
        let at = and(cx, h, 3);
        let one = cx.i32(1);
        let shift = cx.b.bin(BinOp::Shl, at, one);
        let sel = cx.i32(i64::from(offset & 0xFF));
        let sel = cx.b.bin(BinOp::LShr, sel, shift);
        let sel = and(cx, sel, 3);
        let base = and(cx, h, !3);
        return cx.b.bin(BinOp::Or, base, sel);
    }
    let (or, xor) = (cx.i32(i64::from(offset >> 5 & 31)), cx.i32(i64::from(offset >> 10 & 31)));
    let j = and(cx, h, mask);
    let j = cx.b.bin(BinOp::Or, j, or);
    cx.b.bin(BinOp::Xor, j, xor)
}

/// `x` at lane `from` (0-31) of this host wave: four reads, the `k`th reading in each block of 8 lanes from the block
/// `k` away, and the one from `from`'s block.
fn any_lane(cx: &mut Ctx<'_, '_>, x: Value, from: Value) -> Value {
    let h = cx.lane();
    let own = and(cx, h, 24);
    let low = and(cx, from, 7);
    let apart = cx.b.bin(BinOp::Xor, from, own);
    let apart = and(cx, apart, 24);
    let mut v = cx.i32(0);
    for k in 0..4 {
        let block = cx.i32(8 * k);
        let at = cx.b.bin(BinOp::Xor, own, block);
        let at = cx.b.bin(BinOp::Or, at, low);
        let r = super::vector::read_lane(cx, x, at);
        let this = cx.b.cmp(Pred::IEq, apart, block);
        v = cx.b.select(this, r, v);
    }
    v
}

/// `v` where lane `from` is on in `exec`, else 0.
fn on_or_zero(cx: &mut Ctx<'_, '_>, v: Value, exec: Value, from: Value) -> Value {
    let bit = cx.b.bin(BinOp::LShr, exec, from);
    let bit = and(cx, bit, 1);
    let zero = cx.i32(0);
    let on = cx.b.cmp(Pred::INe, bit, zero);
    cx.b.select(on, v, zero)
}

fn and(cx: &mut Ctx<'_, '_>, x: Value, k: i64) -> Value {
    let k = cx.i32(k);
    cx.b.bin(BinOp::And, x, k)
}
