//! LDS: the DS instructions that read and write a workgroup's local data share, as one groupshared array of dwords
//! sized from the program's LDS allocation (at most the host's 32 KiB). Lanes off in EXEC and addresses past the
//! allocation read 0 and write nothing, as the console's bounds check does: their reads take dword 0 and drop it, their
//! writes and atomics are branched around.
//!
//! Addresses are bytes: a dword access ignores the address's low two bits and a 16-bit one its low bit, as the console
//! does outside unaligned mode. A byte or 16-bit write is an atomic AND and OR into its dword, so lanes writing the
//! other bytes of a dword at once keep theirs. The 32-bit atomics HLSL has are `atomicrmw` (`sub` as `add` of the negated data: WARP's device fails on an `atomicrmw sub`, which DXC never writes); `cmpst` is one `cmpxchg`;
//! the rest (`rsub`, `inc`, `dec`, `mskor`, `wrap` and the float ones) are a `cmpxchg` loop.

use super::{Ctx, EXEC, Layout, NU, Refusal, Result, Slot};
use crate::dxil::module::Global;
use crate::dxil::{BinOp, CastOp, Const, Pred, RmwOp, Type, Value};
use crate::isa::{Ds, Op};

/// The most groupshared memory a D3D12 compute shader can declare.
pub const HOST_BYTES: u32 = 32 * 1024;

/// What a DS instruction does to LDS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    /// `n` dwords at one address.
    Read(u32),
    Write(u32),
    /// `dwords` dwords at each of two addresses, their offsets in units of `stride` bytes.
    Read2 {
        dwords: u32,
        stride: u32,
    },
    Write2 {
        dwords: u32,
        stride: u32,
    },
    /// A byte or 16-bit read, zero- or sign-extended, into the whole destination or, for the `d16` forms, into its
    /// low or high (`Some(true)`) 16 bits with the other half kept.
    ReadPart {
        bits: u32,
        signed: bool,
        d16: Option<bool>,
    },
    /// A byte or 16-bit write of the data's low bits, or of its high 16 bits (`d16_hi`).
    WritePart {
        bits: u32,
        high: bool,
    },
    Atomic(Atomic),
    /// `wrxchg2`: an exchange at each of two addresses, their offsets in units of `stride` bytes.
    Exchange2 {
        stride: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Atomic {
    Rmw(RmwOp),
    CmpSt,
    Loop(Update),
}

/// The atomics done as a `cmpxchg` loop: the new value from the old and the data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Update {
    Rsub,
    Inc,
    Dec,
    Mskor,
    Wrap,
    CmpStF32,
    MinF32,
    MaxF32,
    AddF32,
}

fn access(op: Op) -> Option<Access> {
    let name = op.name().strip_prefix("ds_")?;
    let pair = |name: &str| {
        let dwords = if name.ends_with("b64") { 2 } else { 1 };
        (dwords, 4 * dwords * if name.contains("st64") { 64 } else { 1 })
    };
    Some(match name {
        "read_b32" => Access::Read(1),
        "read_b64" => Access::Read(2),
        "read_b96" => Access::Read(3),
        "read_b128" => Access::Read(4),
        "write_b32" => Access::Write(1),
        "write_b64" => Access::Write(2),
        "write_b96" => Access::Write(3),
        "write_b128" => Access::Write(4),
        "read2_b32" | "read2st64_b32" | "read2_b64" | "read2st64_b64" => {
            let (dwords, stride) = pair(name);
            Access::Read2 { dwords, stride }
        }
        "write2_b32" | "write2st64_b32" | "write2_b64" | "write2st64_b64" => {
            let (dwords, stride) = pair(name);
            Access::Write2 { dwords, stride }
        }
        "read_u8" | "read_i8" | "read_u16" | "read_i16" | "read_u8_d16" | "read_i8_d16" | "read_u16_d16" | "read_u8_d16_hi"
        | "read_i8_d16_hi" | "read_u16_d16_hi" => Access::ReadPart {
            bits: if name.contains('8') { 8 } else { 16 },
            signed: name.starts_with("read_i"),
            d16: name.contains("d16").then(|| name.ends_with("_hi")),
        },
        "write_b8" | "write_b16" | "write_b8_d16_hi" | "write_b16_d16_hi" => {
            Access::WritePart { bits: if name.contains("b8") { 8 } else { 16 }, high: name.ends_with("_hi") }
        }
        "wrxchg2_rtn_b32" => Access::Exchange2 { stride: 4 },
        "wrxchg2st64_rtn_b32" => Access::Exchange2 { stride: 256 },
        _ => Access::Atomic(match name.replace("_rtn", "").as_str() {
            "add_u32" => Atomic::Rmw(RmwOp::Add),
            "sub_u32" => Atomic::Rmw(RmwOp::Sub),
            "min_i32" => Atomic::Rmw(RmwOp::Min),
            "max_i32" => Atomic::Rmw(RmwOp::Max),
            "min_u32" => Atomic::Rmw(RmwOp::UMin),
            "max_u32" => Atomic::Rmw(RmwOp::UMax),
            "and_b32" => Atomic::Rmw(RmwOp::And),
            "or_b32" => Atomic::Rmw(RmwOp::Or),
            "xor_b32" => Atomic::Rmw(RmwOp::Xor),
            "wrxchg_b32" => Atomic::Rmw(RmwOp::Xchg),
            "cmpst_b32" => Atomic::CmpSt,
            "rsub_u32" => Atomic::Loop(Update::Rsub),
            "inc_u32" => Atomic::Loop(Update::Inc),
            "dec_u32" => Atomic::Loop(Update::Dec),
            "mskor_b32" => Atomic::Loop(Update::Mskor),
            "wrap_b32" => Atomic::Loop(Update::Wrap),
            "cmpst_f32" => Atomic::Loop(Update::CmpStF32),
            "min_f32" => Atomic::Loop(Update::MinF32),
            "max_f32" => Atomic::Loop(Update::MaxF32),
            "add_f32" => Atomic::Loop(Update::AddF32),
            _ => return None,
        }),
    })
}

/// A DS instruction on LDS, in the lanes EXEC enables.
pub(super) fn lower(cx: &mut Ctx<'_, '_>, op: Op, d: &Ds) -> Result<()> {
    if matches!(op, Op::DsSwizzleB32 | Op::DsPermuteB32 | Op::DsBpermuteB32) {
        return super::swizzle::lower(cx, op, d);
    }
    if op == Op::DsNop {
        return Ok(());
    }
    let access = access(op).ok_or(Refusal::Op(op))?;
    if d.gds {
        return Err(Refusal::Form(op, "GDS"));
    }
    if cx.lds_bytes > HOST_BYTES {
        return Err(Refusal::Form(op, "more LDS than a host workgroup's 32 KiB"));
    }
    let rtn = op.name().contains("_rtn_");
    let results = match access {
        Access::Read(n) => n,
        Access::Read2 { dwords, .. } => 2 * dwords,
        Access::ReadPart { .. } => 1,
        Access::Atomic(_) if rtn => 1,
        Access::Exchange2 { .. } => 2,
        _ => 0,
    };
    let (data0, data1) = match access {
        Access::Write(n) => (n, 0),
        Access::Write2 { dwords, .. } => (dwords, dwords),
        Access::Exchange2 { .. } | Access::Atomic(_) => (1, 1),
        Access::WritePart { .. } => (1, 0),
        _ => (0, 0),
    };
    let past = |first: u8, n: u32| u32::from(first) + n > 256;
    if past(d.vdst, results) || past(d.data0, data0) || past(d.data1, data1) {
        return Err(Refusal::Form(op, "VGPRs past v255"));
    }
    let base = cx.get(cx.vgpr(d.addr));
    let offset = u32::from(d.offset1) << 8 | u32::from(d.offset0);
    let at = |cx: &mut Ctx<'_, '_>, bytes: u32| {
        let k = cx.i32(i64::from(bytes));
        cx.b.bin(BinOp::Add, base, k)
    };
    let data = |cx: &mut Ctx<'_, '_>, first: u8, n: u32| -> Vec<Value> { (0..n as u8).map(|i| cx.get(cx.vgpr(first + i))).collect() };
    match access {
        Access::Read(n) => {
            let a = at(cx, offset);
            let values = read(cx, a, n);
            write_back(cx, d.vdst, values);
        }
        Access::Write(n) => {
            let values = data(cx, d.data0, n);
            let a = at(cx, offset);
            write(cx, a, &values);
        }
        Access::Read2 { dwords, stride } => {
            let (a0, a1) = (at(cx, u32::from(d.offset0) * stride), at(cx, u32::from(d.offset1) * stride));
            let mut values = read(cx, a0, dwords);
            values.extend(read(cx, a1, dwords));
            write_back(cx, d.vdst, values);
        }
        Access::Write2 { dwords, stride } => {
            let (v0, v1) = (data(cx, d.data0, dwords), data(cx, d.data1, dwords));
            let (a0, a1) = (at(cx, u32::from(d.offset0) * stride), at(cx, u32::from(d.offset1) * stride));
            write(cx, a0, &v0);
            write(cx, a1, &v1);
        }
        Access::ReadPart { bits, signed, d16 } => {
            let old = cx.get(cx.vgpr(d.vdst));
            let a = at(cx, offset);
            let (word, shift) = part(cx, a, bits);
            let word = read(cx, word, 1)[0];
            let x = cx.b.bin(BinOp::LShr, word, shift);
            let x = extend(cx, x, bits, signed, if d16.is_some() { 16 } else { 32 });
            let v = match d16 {
                Some(high) => {
                    let k16 = cx.i32(16);
                    let (x, keep) = if high { (cx.b.bin(BinOp::Shl, x, k16), 0xFFFF) } else { (x, 0xFFFF_0000u32 as i32 as i64) };
                    let keep = cx.i32(keep);
                    let kept = cx.b.bin(BinOp::And, old, keep);
                    cx.b.bin(BinOp::Or, x, kept)
                }
                None => x,
            };
            cx.vdst(d.vdst, v);
        }
        Access::WritePart { bits, high } => {
            let mut v = data(cx, d.data0, 1)[0];
            if high {
                let k16 = cx.i32(16);
                v = cx.b.bin(BinOp::LShr, v, k16);
            }
            let a = at(cx, offset);
            let (word, shift) = part(cx, a, bits);
            let (ptr, ok) = slot(cx, word);
            let ones = cx.i32((1i64 << bits) - 1);
            let mask = cx.b.bin(BinOp::Shl, ones, shift);
            let all = cx.i32(-1);
            let clear = cx.b.bin(BinOp::Xor, mask, all);
            let v = cx.b.bin(BinOp::And, v, ones);
            let v = cx.b.bin(BinOp::Shl, v, shift);
            cx.guarded(ok, |cx| {
                cx.b.atomic_rmw(RmwOp::And, ptr, clear);
                cx.b.atomic_rmw(RmwOp::Or, ptr, v);
                None
            });
        }
        Access::Exchange2 { stride } => {
            let (v0, v1) = (data(cx, d.data0, 1)[0], data(cx, d.data1, 1)[0]);
            let (a0, a1) = (at(cx, u32::from(d.offset0) * stride), at(cx, u32::from(d.offset1) * stride));
            let (p0, ok0) = slot(cx, a0);
            let (p1, ok1) = slot(cx, a1);
            let r0 = cx.guarded(ok0, |cx| Some(cx.b.atomic_rmw(RmwOp::Xchg, p0, v0)));
            let r1 = cx.guarded(ok1, |cx| Some(cx.b.atomic_rmw(RmwOp::Xchg, p1, v1)));
            let (r0, r1) = (r0.expect("an exchange gives the value before it"), r1.expect("an exchange gives the value before it"));
            write_back(cx, d.vdst, vec![r0, r1]);
        }
        Access::Atomic(atomic) => {
            let two = matches!(atomic, Atomic::CmpSt | Atomic::Loop(Update::Mskor | Update::Wrap | Update::CmpStF32));
            let d0 = data(cx, d.data0, 1)[0];
            let d1 = if two { data(cx, d.data1, 1)[0] } else { d0 };
            let a = at(cx, offset);
            let (ptr, ok) = slot(cx, a);
            let old = cx.guarded(ok, |cx| {
                Some(match atomic {
                    Atomic::Rmw(RmwOp::Sub) => {
                        let zero = cx.i32(0);
                        let minus = cx.b.bin(BinOp::Sub, zero, d0);
                        cx.b.atomic_rmw(RmwOp::Add, ptr, minus)
                    }
                    Atomic::Rmw(rmw) => cx.b.atomic_rmw(rmw, ptr, d0),
                    Atomic::CmpSt => {
                        let pair = cx.b.cmpxchg(ptr, d0, d1);
                        cx.b.extract_value(pair, 0)
                    }
                    Atomic::Loop(update) => exchange_loop(cx, ptr, |cx, old| new_value(cx, update, old, d0, d1)),
                })
            });
            if rtn {
                cx.vdst(d.vdst, old.expect("an atomic gives the value before it"));
            }
        }
    }
    Ok(())
}

/// `ds_append` and `ds_consume` on LDS: the dword at M0 plus the offset (bytes) gains, or loses, the number of the
/// console wave's lanes EXEC enables, and each of those lanes gets the value before. The console reads and writes it
/// once a wave, so the host does too: from the wave's first host lane, the value then read by every lane. An address
/// past the allocation changes nothing and gives 0. Lowered once, not per pass: in pairs it counts both halves' lanes
/// and gives both passes the value. On GDS it is refused by name, as is a wave split into halves (the halves would
/// count apart; reading LDS keeps a program out of halves).
pub(super) fn counter(cx: &mut Ctx<'_, '_>, op: Op, d: &Ds) -> Result<()> {
    if d.gds {
        return Err(Refusal::Form(op, "GDS"));
    }
    if cx.lds_bytes > HOST_BYTES {
        return Err(Refusal::Form(op, "more LDS than a host workgroup's 32 KiB"));
    }
    let layout = cx.layout();
    if layout == Layout::Halves {
        return Err(Refusal::Form(op, "a wave split into halves"));
    }
    let count = |cx: &mut Ctx<'_, '_>, mask: Value| cx.op_call("dx.op.unaryBits.i32", 31, cx.t.i32, &[cx.t.i32], super::RN, &[mask]);
    let exec = cx.get(EXEC);
    let mut n = count(cx, exec);
    if matches!(layout, Layout::Pairs | Layout::Lower) {
        let high = cx.get(EXEC + 1);
        let high = count(cx, high);
        n = cx.b.bin(BinOp::Add, n, high);
    }
    let m0 = cx.get(Slot::from(crate::ir::effects::M0));
    let offset = cx.i32(i64::from(u32::from(d.offset1) << 8 | u32::from(d.offset0)));
    let a = cx.b.bin(BinOp::Add, m0, offset);
    let lds = array(cx);
    let size = cx.i32(i64::from(cx.lds_bytes.div_ceil(4)) * 4);
    let inside = cx.b.cmp(Pred::IUlt, a, size);
    let leader = cx.op_call("dx.op.waveIsFirstLane", 110, cx.t.i1, &[], NU, &[]);
    let zero = cx.i32(0);
    let some = cx.b.cmp(Pred::INe, n, zero);
    let ok = cx.b.bin(BinOp::And, inside, leader);
    let ok = cx.b.bin(BinOp::And, ok, some);
    let two = cx.i32(2);
    let index = cx.b.bin(BinOp::LShr, a, two);
    let index = cx.b.select(ok, index, zero);
    let ptr = cx.b.gep(lds, vec![zero, index]);
    let delta = if op == Op::DsConsume { cx.b.bin(BinOp::Sub, zero, n) } else { n };
    let old = cx.guarded(ok, |cx| Some(cx.b.atomic_rmw(RmwOp::Add, ptr, delta))).expect("an add gives the value before it");
    let old = cx.op_call("dx.op.waveReadLaneFirst.i32", 118, cx.t.i32, &[cx.t.i32], NU, &[old]);
    match layout {
        Layout::Pairs => {
            for sub in 0..2 {
                cx.with_sub(sub, |cx| cx.vdst(d.vdst, old));
            }
        }
        _ => cx.vdst(d.vdst, old),
    }
    Ok(())
}

/// The groupshared array, declared at its first use: the allocation's dwords, at least one.
pub(super) fn array(cx: &mut Ctx<'_, '_>) -> Value {
    if let Some(a) = cx.lds {
        return a;
    }
    let dwords = cx.lds_bytes.div_ceil(4).max(1);
    let m = &mut *cx.b.module;
    let ty = m.ty(Type::Array(u64::from(dwords), cx.t.i32));
    let init = m.constant(Const::Undef(ty));
    let g = m.global(Global { name: "lds".into(), ty, addrspace: 3, constant: false, init: Some(init), align: 4, internal: true });
    let a = Value::Global(g);
    cx.lds = Some(a);
    a
}

/// The dword holding byte address `a` (its low two bits ignored) for this lane, and whether the address is inside the
/// allocation and the lane on; otherwise the pointer is dword 0, which the caller mustn't write.
fn slot(cx: &mut Ctx<'_, '_>, a: Value) -> (Value, Value) {
    let lds = array(cx);
    let dwords = cx.lds_bytes.div_ceil(4);
    let size = cx.i32(i64::from(dwords) * 4);
    let inside = cx.b.cmp(Pred::IUlt, a, size);
    let active = cx.active();
    let ok = cx.b.bin(BinOp::And, inside, active);
    let two = cx.i32(2);
    let index = cx.b.bin(BinOp::LShr, a, two);
    let zero = cx.i32(0);
    let index = cx.b.select(ok, index, zero);
    (cx.b.gep(lds, vec![zero, index]), ok)
}

/// `n` dwords from byte address `a` on, 0 for each outside the allocation.
fn read(cx: &mut Ctx<'_, '_>, a: Value, n: u32) -> Vec<Value> {
    (0..n)
        .map(|i| {
            let k = cx.i32(4 * i64::from(i));
            let a = cx.b.bin(BinOp::Add, a, k);
            let (ptr, ok) = slot(cx, a);
            let v = cx.b.load(ptr, 4);
            let zero = cx.i32(0);
            cx.b.select(ok, v, zero)
        })
        .collect()
}

fn write(cx: &mut Ctx<'_, '_>, a: Value, values: &[Value]) {
    for (i, &v) in values.iter().enumerate() {
        let k = cx.i32(4 * i as i64);
        let a = cx.b.bin(BinOp::Add, a, k);
        let (ptr, ok) = slot(cx, a);
        cx.guarded(ok, |cx| {
            cx.b.store(ptr, v, 4);
            None
        });
    }
}

fn write_back(cx: &mut Ctx<'_, '_>, vdst: u8, values: Vec<Value>) {
    for (i, v) in values.into_iter().enumerate() {
        cx.vdst(vdst + i as u8, v);
    }
}

/// The byte address of the dword holding a `bits`-wide part at byte address `a`, and the part's shift in it.
fn part(cx: &mut Ctx<'_, '_>, a: Value, bits: u32) -> (Value, Value) {
    let low = cx.i32(if bits == 8 { 3 } else { 2 });
    let byte = cx.b.bin(BinOp::And, a, low);
    let three = cx.i32(3);
    let shift = cx.b.bin(BinOp::Shl, byte, three);
    let k = cx.i32(!3);
    (cx.b.bin(BinOp::And, a, k), shift)
}

/// The low `bits` of `x`, zero- or sign-extended to `width` bits, the bits above `width` zero.
fn extend(cx: &mut Ctx<'_, '_>, x: Value, bits: u32, signed: bool, width: u32) -> Value {
    let up = cx.i32(i64::from(32 - bits));
    let x = cx.b.bin(BinOp::Shl, x, up);
    let x = cx.b.bin(if signed { BinOp::AShr } else { BinOp::LShr }, x, up);
    if width == 32 {
        return x;
    }
    let mask = cx.i32((1i64 << width) - 1);
    cx.b.bin(BinOp::And, x, mask)
}

/// Replaces the dword at `ptr` with `update(old)` atomically, again while another lane changed it first; the value before
/// the exchange that took.
fn exchange_loop(cx: &mut Ctx<'_, '_>, ptr: Value, update: impl Fn(&mut Ctx<'_, '_>, Value) -> Value) -> Value {
    let first = cx.b.load(ptr, 4);
    let entry = cx.b.current();
    let (body, done) = (cx.b.new_block(), cx.b.new_block());
    cx.b.br(body);
    cx.b.at(body);
    let old = cx.b.phi(cx.t.i32, vec![(first, entry)]);
    let new = update(cx, old);
    let pair = cx.b.cmpxchg(ptr, old, new);
    let (seen, took) = (cx.b.extract_value(pair, 0), cx.b.extract_value(pair, 1));
    let end = cx.b.current();
    cx.b.add_incoming(old, seen, end);
    cx.b.cond_br(took, done, body);
    cx.b.at(done);
    old
}

/// What the RDNA2 ISA stores for `update` over the dword's `old` value and the instruction's data. The float minimum and
/// maximum compare the data with the dword and store it where it is below (above) it, so a NaN on either side keeps
/// the dword.
fn new_value(cx: &mut Ctx<'_, '_>, update: Update, old: Value, d0: Value, d1: Value) -> Value {
    let float = |cx: &mut Ctx<'_, '_>, x: Value| cx.b.cast(CastOp::BitCast, x, cx.t.f32);
    match update {
        Update::Rsub => cx.b.bin(BinOp::Sub, d0, old),
        Update::Inc => {
            let wrap = cx.b.cmp(Pred::IUge, old, d0);
            let one = cx.i32(1);
            let next = cx.b.bin(BinOp::Add, old, one);
            let zero = cx.i32(0);
            cx.b.select(wrap, zero, next)
        }
        Update::Dec => {
            let zero = cx.i32(0);
            let is_zero = cx.b.cmp(Pred::IEq, old, zero);
            let above = cx.b.cmp(Pred::IUgt, old, d0);
            let reset = cx.b.bin(BinOp::Or, is_zero, above);
            let one = cx.i32(1);
            let next = cx.b.bin(BinOp::Sub, old, one);
            cx.b.select(reset, d0, next)
        }
        Update::Mskor => {
            let all = cx.i32(-1);
            let keep = cx.b.bin(BinOp::Xor, d0, all);
            let kept = cx.b.bin(BinOp::And, old, keep);
            cx.b.bin(BinOp::Or, kept, d1)
        }
        Update::Wrap => {
            let down = cx.b.cmp(Pred::IUge, old, d0);
            let (less, more) = (cx.b.bin(BinOp::Sub, old, d0), cx.b.bin(BinOp::Add, old, d1));
            cx.b.select(down, less, more)
        }
        Update::CmpStF32 => {
            let (o, c) = (float(cx, old), float(cx, d0));
            let equal = cx.b.cmp(Pred::FOeq, o, c);
            cx.b.select(equal, d1, old)
        }
        Update::MinF32 | Update::MaxF32 => {
            let (o, s) = (float(cx, old), float(cx, d0));
            let pred = if update == Update::MinF32 { Pred::FOlt } else { Pred::FOgt };
            let take = cx.b.cmp(pred, s, o);
            cx.b.select(take, d0, old)
        }
        Update::AddF32 => {
            let (o, s) = (float(cx, old), float(cx, d0));
            let sum = cx.b.bin(BinOp::Add, o, s);
            cx.b.cast(CastOp::BitCast, sum, cx.t.i32)
        }
    }
}
