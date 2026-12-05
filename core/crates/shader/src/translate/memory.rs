//! Title memory, memory-addressed (`crate::binding`): a 64-bit title GPU address is looked up in the two-level
//! directory, and the bytes are read from the raw view its page names. The directory's own views are bounds-checked
//! (an out-of-range read of them gives 0). An access with no view to go through (an unmapped page, a lane or dword
//! that doesn't take part, a write to a page without a write view) goes through the null views
//! (`Bindings::null_view`), which read 0 and drop writes, so no access waits behind a branch: branches in every load
//! and store made programs the host's compiler took tens of seconds over. A page with a write view is read through
//! it, never its read view: the dispatch may write it, so it stays in UNORDERED_ACCESS, where a read through an SRV
//! is invalid. A read loads through both views, the one it doesn't use being the null one, and ORs them. The dwords of
//! one access span at most two pages, and each dword takes its own page's: the first page's views are loaded four
//! dwords at a time, the last page's (where the access runs over into it) a dword at a time; a dword the access
//! doesn't read is 0.
//!
//! Scalar loads: `s_load_dword*` from an address in an SGPR pair, `s_buffer_load_dword*` from a V#'s range, each dword
//! checked against it (bytes `num_records`, times the stride when it has one); a dword out of range, unmapped, or past
//! the 47-bit address space reads 0.
//!
//! Vector loads, per lane and only in the lanes EXEC enables: `buffer_load_dword*` (MUBUF) from a V# in four SGPRs,
//! `global_load_dword*` from a 64-bit address in a VGPR pair or an SGPR pair plus a VGPR. A buffer address is the V#'s
//! base, the SGPR offset, the stride times the index (`idxen`) and the VGPR (`offen`) and immediate offsets; each dword
//! is range-checked by the V#'s OOB_SELECT: 0 the index against `num_records` and the offset against the stride, 1 the
//! index alone, 2 only `num_records` being zero, 3 (raw) the offset plus the SGPR offset against `num_records` bytes,
//! the stride times the index moving the address but not checked (RDNA2 ISA, "Range Checking", as measured on RDNA2
//! hardware; "offset" is the VGPR and immediate offsets). A dword out of range or unmapped reads 0. Addresses
//! are dword-aligned, as D3D's raw buffers are. The V#'s ADD_TID and swizzle (scratch layouts) aren't modelled yet; nor
//! are loads to LDS or with TFE, which are refused.
//!
//! Typed loads (`buffer_load_format_*` with the V#'s format, `tbuffer_load_format_*` with the instruction's): the
//! element's bytes are read raw and unpacked in the shader (`formats.rs`), its range checked all or nothing for the
//! element's bytes, its channels picked by the V#'s DST_SEL. An element only needs its components' alignment (a 16_16
//! record may start 2 bytes into a dword), so its bytes are shifted out of the dwords around them; four dwords hold
//! every element at its alignment, the 16-byte ones being dword-aligned. The D16 forms give 16 bits a channel, two to a
//! VGPR from the low half on (a float format's value narrowed to the nearest even half, an integer one's low 16 bits),
//! the other half of a VGPR they write only part of kept, and `d16_hi_x` the one channel in the high half.
//!
//! Typed stores (`buffer_store_format_*`, `tbuffer_store_format_*`, their D16 forms) take DST_SEL from the V# as the
//! loads do, data channel `k` going to the element's channel entry `k` selects so a load through the same V# reads it
//! back, and the channels none reaches written as 0; they pack the channels into the element's format (`formats.rs`)
//! and write its bytes where the element is in range, all or nothing. A dword the element fills is stored whole; one it
//! covers part of changes only its bytes, with an atomic AND and an atomic OR, as the byte and short stores do.
//! Known gaps: two lanes storing to the same bytes of such a dword leave the OR of their values, not one of them, and
//! a reader elsewhere may see those bytes 0 between the two atomics; an element off its components' alignment is read
//! and written as its bytes fall, and with the instruction's format a dword it covers only in part may be left
//! unwritten. Integer stores wrap to the channel's width.
//!
//! Vector stores and 32-bit atomics (`buffer_store_dword*`, `global_store_dword*`, `buffer_atomic_*`, `global_atomic_*`
//! with add, sub, the mins and maxes, and, or, xor, swap and cmpswap) address memory as the loads do and go through the
//! page's write view (Amendment 2: a page that is written is reached through its UAV). A dword out of range, unmapped
//! or on a page without a write view is dropped; an atomic there returns 0. With GLC an atomic returns the value
//! before it.
//!
//! Bytes and shorts (`*_load_ubyte`, `sbyte`, `ushort`, `sshort` and their `d16`/`d16_hi` forms, `*_store_byte`,
//! `short` and their `d16_hi` forms) sit at any byte, a short possibly across two dwords and two pages. A buffer's
//! range is checked for the element's bytes, all or nothing. A load reads 0 out of range; the D16 forms write the low or
//! high half of the VGPR and keep the other (RDNA2 ISA, "D16 Instructions"). A store changes only its own bytes, with an
//! atomic AND and an atomic OR on each dword it touches, since other lanes may write the rest of the dword.

use super::{Ctx, NU, RN, RO, Refusal, Result, Slot, Type, Value};
use crate::binding::{self, Bindings, directory};
use crate::dxil::entry::shape;
use crate::dxil::{BinOp, CastOp, Const, Pred, TypeId};
use crate::isa::{Buf, Fields, Flat, Op, Operand, Smem};

/// The directory's views and `b1`, made in the prologue of a program that reads title memory.
#[derive(Clone, Copy)]
pub(super) struct Memory {
    top: Value,
    blocks: Value,
    bindings: Value,
    /// The resource remap's view, in a program with images.
    remap: Option<Value>,
    /// The sampler remap's view, in a program that samples.
    samplers: Option<Value>,
    /// The null raw read and write views' indices ([`Bindings::null_view`]).
    null_srv: Value,
    null_uav: Value,
}

/// A page's entry: whether it is mapped, its raw read and write views and where the page starts in them.
struct Page {
    mapped: Value,
    srv: Value,
    uav: Value,
    offset: Value,
    /// A known run's ([`Ctx::known_run`]): every address in it is at `offset` plus its low 32 bits, whatever its page.
    whole: bool,
}

/// Whether a program reaches title memory, so its prologue binds `b1` and the directory.
pub(super) fn uses_memory(program: &crate::ir::Program) -> bool {
    program.blocks.iter().flat_map(|b| &b.insts).any(|i| {
        (matches!(i.fields, Fields::Smem(_) | Fields::Buf(_) | Fields::Flat(_)) && access(i.op).is_some())
            || has_image(i)
            || i.op == Op::SSwappcB64
    })
}

fn has_image(i: &crate::isa::Inst) -> bool {
    matches!(i.fields, Fields::Mimg(_))
}

/// What a memory operation this module takes does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    /// Loads that many dwords.
    Load(u32),
    /// Stores that many dwords.
    Store(u32),
    /// A 32-bit atomic.
    Atomic(Atomic),
    /// Loads that many channels of a typed element, unpacked from its format: 32 bits each, or with D16 16 bits each,
    /// two to a VGPR, from its low half on or (D16_HI) into its high half.
    Format(u32, Place),
    /// Stores that many channels as a typed element, packed into its format: 32 bits each, or with D16 16 bits each, two
    /// to a VGPR, from its low half on or (D16_HI) from its high half.
    StoreFormat(u32, Place),
    /// Loads a byte or a short (`bytes`), zero- or sign-extended into the VGPR or into the half of it `place` names.
    Part { bytes: u32, signed: bool, place: Place },
    /// Stores the low byte or short (`bytes`) of the VGPR, or of its high half.
    StorePart { bytes: u32, high: bool },
}

/// Where a byte or short load puts its value: the whole VGPR, or its low or high half (D16, D16_HI) with the other half
/// kept. For typed loads and stores, where their channels are: a VGPR each, or 16 bits each from the low half of the
/// first VGPR on, or the one channel in the high half.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Whole,
    Low,
    High,
}

impl Place {
    /// The VGPRs `n` channels take.
    fn vgprs(self, n: u32) -> u32 {
        if self == Place::Whole { n } else { n.div_ceil(2) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Atomic {
    /// DXIL's `AtomicBinOpCode`, with the operand negated first for a subtraction.
    Bin(i64, bool),
    CmpSwap,
    /// `fmin` or `fmax` of fp32 values, as integer atomics: a non-negative value orders as a signed integer and a
    /// negative one as an unsigned integer in reverse, so a value of each sign takes one integer minimum or maximum
    /// (-0 below +0). A NaN value leaves memory as it is. A NaN already in memory
    /// that the integer atomic kept is replaced by a compare-swap from the value it returned; when another lane changed it
    /// first, the integer atomic runs again and its value before is the one returned.
    Float {
        max: bool,
    },
}

impl Access {
    /// The VGPRs its data takes.
    fn data(self) -> u32 {
        match self {
            Access::Load(_) | Access::Format(..) | Access::Part { .. } => 0,
            Access::Store(n) => n,
            Access::StoreFormat(n, place) => place.vgprs(n),
            Access::StorePart { .. } => 1,
            Access::Atomic(Atomic::CmpSwap) => 2,
            Access::Atomic(_) => 1,
        }
    }

    /// The VGPRs its results take: an atomic returns one dword, and only with GLC.
    fn results(self, glc: bool) -> u32 {
        match self {
            Access::Load(n) => n,
            Access::Format(n, place) => place.vgprs(n),
            Access::Part { .. } => 1,
            Access::Store(_) | Access::StorePart { .. } | Access::StoreFormat(..) => 0,
            Access::Atomic(_) => u32::from(glc),
        }
    }
}

fn access(op: Op) -> Option<Access> {
    let name = op.name();
    let count = |rest: &str| match rest {
        "" => Some(1),
        _ => rest.strip_prefix('x')?.parse().ok(),
    };
    for prefix in ["s_load_dword", "s_buffer_load_dword", "buffer_load_dword", "global_load_dword"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return count(rest).map(Access::Load);
        }
    }
    let unit = name.strip_prefix("buffer_").or_else(|| name.strip_prefix("tbuffer_"));
    for (prefix, typed) in [("load_format_", Access::Format as fn(u32, Place) -> Access), ("store_format_", Access::StoreFormat)] {
        if let Some(rest) = unit.and_then(|u| u.strip_prefix(prefix)) {
            let (place, rest) = match (rest.strip_prefix("d16_hi_"), rest.strip_prefix("d16_")) {
                (Some(rest), _) => (Place::High, rest),
                (None, Some(rest)) => (Place::Low, rest),
                (None, None) => (Place::Whole, rest),
            };
            let n = ["x", "xy", "xyz", "xyzw"].iter().position(|&c| c == rest)? as u32 + 1;
            return (place != Place::High || n == 1).then_some(typed(n, place));
        }
    }
    if let Some(part) = name.strip_prefix("buffer_").or_else(|| name.strip_prefix("global_")).and_then(part) {
        return Some(part);
    }
    for prefix in ["buffer_store_dword", "global_store_dword"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return count(rest).map(Access::Store);
        }
    }
    let rest = name.strip_prefix("buffer_atomic_").or_else(|| name.strip_prefix("global_atomic_"))?;
    let bin = |code, negate| Some(Access::Atomic(Atomic::Bin(code, negate)));
    match rest {
        "add" => bin(0, false),
        "sub" => bin(0, true),
        "and" => bin(1, false),
        "or" => bin(2, false),
        "xor" => bin(3, false),
        "smin" => bin(4, false),
        "smax" => bin(5, false),
        "umin" => bin(6, false),
        "umax" => bin(7, false),
        "swap" => bin(8, false),
        "cmpswap" => Some(Access::Atomic(Atomic::CmpSwap)),
        "fmin" => Some(Access::Atomic(Atomic::Float { max: false })),
        "fmax" => Some(Access::Atomic(Atomic::Float { max: true })),
        _ => None,
    }
}

/// A byte or short load or store, by its name past the unit.
fn part(rest: &str) -> Option<Access> {
    let load = |bytes, signed, place| Some(Access::Part { bytes, signed, place });
    match rest {
        "load_ubyte" => load(1, false, Place::Whole),
        "load_sbyte" => load(1, true, Place::Whole),
        "load_ushort" => load(2, false, Place::Whole),
        "load_sshort" => load(2, true, Place::Whole),
        "load_ubyte_d16" => load(1, false, Place::Low),
        "load_ubyte_d16_hi" => load(1, false, Place::High),
        "load_sbyte_d16" => load(1, true, Place::Low),
        "load_sbyte_d16_hi" => load(1, true, Place::High),
        "load_short_d16" => load(2, false, Place::Low),
        "load_short_d16_hi" => load(2, false, Place::High),
        "store_byte" => Some(Access::StorePart { bytes: 1, high: false }),
        "store_byte_d16_hi" => Some(Access::StorePart { bytes: 1, high: true }),
        "store_short" => Some(Access::StorePart { bytes: 2, high: false }),
        "store_short_d16_hi" => Some(Access::StorePart { bytes: 2, high: true }),
        _ => None,
    }
}

/// The dwords a scalar load reads.
fn dwords(op: Op) -> Option<u32> {
    match access(op) {
        Some(Access::Load(n)) => Some(n),
        _ => None,
    }
}

impl Ctx<'_, '_> {
    fn ret_ty(&mut self) -> TypeId {
        self.b.module.ty(Type::Struct(Some("dx.types.ResRet.i32".into()), vec![self.t.i32, self.t.i32, self.t.i32, self.t.i32, self.t.i32]))
    }

    /// A view of `ResourceDescriptorHeap[index]` with the given resource properties; `word1` is a structured buffer's
    /// stride, or a typed view's component type and count above it.
    pub(super) fn heap_view(&mut self, index: Value, kind: u8, uav: bool, word1: u32, non_uniform: bool) -> Value {
        let (f, nu) = (self.b.module.i1(false), self.b.module.i1(non_uniform));
        let h = self.op_call("dx.op.createHandleFromHeap", 218, self.t.handle, &[self.t.i32, self.t.i1, self.t.i1], RN, &[index, f, nu]);
        let m = &mut *self.b.module;
        let props_ty = m.ty(Type::Struct(Some("dx.types.ResourceProperties".into()), vec![self.t.i32, self.t.i32]));
        let word0 = i64::from(kind) | if uav { 1 << 12 } else { 0 };
        let w0 = m.constant(Const::Int(self.t.i32, word0));
        let w1 = m.constant(Const::Int(self.t.i32, word1.into()));
        let props = Value::Const(m.constant(Const::Aggregate(props_ty, vec![w0, w1])));
        self.op_call("dx.op.annotateHandle", 216, self.t.handle, &[self.t.handle, props_ty], RN, &[h, props])
    }

    /// `rawBufferLoad` of the dwords in `mask` at `index` (a byte offset for a raw view, an element for a structured one,
    /// with `offset` bytes into it).
    pub(super) fn raw_load(&mut self, view: Value, index: Value, offset: Option<Value>, mask: u8) -> Value {
        let ret = self.ret_ty();
        let offset = offset.unwrap_or_else(|| self.b.module.undef(self.t.i32));
        let (m, align) = (self.b.module.i8(mask.into()), self.i32(4));
        let params = [self.t.handle, self.t.i32, self.t.i32, self.t.i8, self.t.i32];
        self.op_call("dx.op.rawBufferLoad.i32", 139, ret, &params, RO, &[view, index, offset, m, align])
    }

    /// Binds `b1` and the directory's two levels.
    pub(super) fn memory_prologue(&mut self) {
        let b1 = self.cbuffer_handle(binding::BINDINGS, Bindings::DWORDS * 4);
        let ret = self.b.module.ty(Type::Struct(Some("dx.types.CBufRet.i32".into()), vec![self.t.i32; 4]));
        let row = self.i32(0);
        let row = self.op_call("dx.op.cbufferLoadLegacy.i32", 59, ret, &[self.t.handle, self.t.i32], RO, &[b1, row]);
        let (top, blocks) = (self.b.extract_value(row, 0), self.b.extract_value(row, 1));
        let top = self.heap_view(top, shape::STRUCTURED_BUFFER, false, 4, false);
        let blocks = self.heap_view(blocks, shape::STRUCTURED_BUFFER, false, 16, false);
        let remap = self.program.blocks.iter().flat_map(|b| &b.insts).any(has_image).then(|| {
            let dword = Bindings::TABLES_DWORD - 1;
            let row = self.i32((dword / 4).into());
            let row = self.op_call("dx.op.cbufferLoadLegacy.i32", 59, ret, &[self.t.handle, self.t.i32], RO, &[b1, row]);
            let remap = self.b.extract_value(row, dword % 4);
            self.heap_view(remap, shape::STRUCTURED_BUFFER, false, 8, false)
        });
        let samplers = self.program.blocks.iter().flat_map(|b| &b.insts).any(|i| super::images::reads_sampler(i.op)).then(|| {
            let remap = self.b.extract_value(row, 2);
            self.heap_view(remap, shape::STRUCTURED_BUFFER, false, 4, false)
        });
        let null_srv = {
            let dword = Bindings::NULL_VIEW_DWORD;
            let row = self.i32((dword / 4).into());
            let row = self.op_call("dx.op.cbufferLoadLegacy.i32", 59, ret, &[self.t.handle, self.t.i32], RO, &[b1, row]);
            self.b.extract_value(row, dword % 4)
        };
        let null_uav = self.b.extract_value(row, 3);
        self.memory = Some(Memory { top, blocks, bindings: b1, remap, samplers, null_srv, null_uav });
    }

    /// Where console slot `slot` (i32) of root slot `k`'s table or heap is in the resource remap: one place per
    /// console descriptor.
    pub(super) fn console_slot(&mut self, k: u32, slot: Value) -> Value {
        let Memory { bindings, .. } = self.memory.expect("the prologue binds b1 in a program with images");
        let ret = self.b.module.ty(Type::Struct(Some("dx.types.CBufRet.i32".into()), vec![self.t.i32; 4]));
        let dword = Bindings::TABLES_DWORD + k;
        let row = self.i32((dword / 4).into());
        let row = self.op_call("dx.op.cbufferLoadLegacy.i32", 59, ret, &[self.t.handle, self.t.i32], RO, &[bindings, row]);
        let base = self.b.extract_value(row, dword % 4);
        self.b.bin(BinOp::Add, base, slot)
    }

    /// The `ResourceDescriptorHeap` index (the read view's) at remap position `at` ([`Ctx::console_slot`]), read once
    /// per wave.
    pub(super) fn resource_index(&mut self, at: Value) -> Value {
        let Memory { remap, .. } = self.memory.expect("the prologue binds b1 in a program with images");
        let remap = remap.expect("the prologue binds the resource remap in a program with images");
        let zero = self.i32(0);
        let entry = self.raw_load(remap, at, Some(zero), 1);
        let entry = self.b.extract_value(entry, 0);
        self.op_call("dx.op.waveReadLaneFirst.i32", 118, self.t.i32, &[self.t.i32], NU, &[entry])
    }

    /// The `SamplerDescriptorHeap` index at sampler remap position `at` ([`Ctx::console_slot`] of a sampler slot), read
    /// once per wave.
    pub(super) fn sampler_index(&mut self, at: Value) -> Value {
        let Memory { samplers, .. } = self.memory.expect("the prologue binds b1 in a program that samples");
        let remap = samplers.expect("the prologue binds the sampler remap in a program that samples");
        let zero = self.i32(0);
        let entry = self.raw_load(remap, at, Some(zero), 1);
        let entry = self.b.extract_value(entry, 0);
        self.op_call("dx.op.waveReadLaneFirst.i32", 118, self.t.i32, &[self.t.i32], NU, &[entry])
    }

    /// A handle to `SamplerDescriptorHeap[index]`, annotated as a comparison sampler when `compared`.
    pub(super) fn sampler_view(&mut self, index: Value, compared: bool) -> Value {
        let (t, f) = (self.b.module.i1(true), self.b.module.i1(false));
        let h = self.op_call("dx.op.createHandleFromHeap", 218, self.t.handle, &[self.t.i32, self.t.i1, self.t.i1], RN, &[index, t, f]);
        let m = &mut *self.b.module;
        let props_ty = m.ty(Type::Struct(Some("dx.types.ResourceProperties".into()), vec![self.t.i32, self.t.i32]));
        let w0 = m.constant(Const::Int(self.t.i32, i64::from(shape::SAMPLER) | i64::from(compared) << 15));
        let w1 = m.constant(Const::Int(self.t.i32, 0));
        let props = Value::Const(m.constant(Const::Aggregate(props_ty, vec![w0, w1])));
        self.op_call("dx.op.annotateHandle", 216, self.t.handle, &[self.t.handle, props_ty], RN, &[h, props])
    }

    /// The `ResourceDescriptorHeap` index of the write view at remap position `at` (the entry's `.y`), read once per
    /// wave.
    pub(super) fn write_view(&mut self, at: Value) -> Value {
        let Memory { remap, .. } = self.memory.expect("the prologue binds b1 in a program with images");
        let remap = remap.expect("the prologue binds the resource remap in a program with images");
        let four = self.i32(4);
        let entry = self.raw_load(remap, at, Some(four), 1);
        let entry = self.b.extract_value(entry, 0);
        self.op_call("dx.op.waveReadLaneFirst.i32", 118, self.t.i32, &[self.t.i32], NU, &[entry])
    }

    /// The directory entry of the page holding `address` (i64).
    fn page(&mut self, address: Value) -> Page {
        if let Some(k) = self.known_run {
            return self.known_run_page(k);
        }
        let Memory { top, blocks, .. } = self.memory.expect("the prologue binds the directory of a program that reads memory");
        let limit = self.i64(1 << 47);
        let inside = self.b.cmp(Pred::IUlt, address, limit);
        let k = self.i64(directory::TOP_SHIFT.into());
        let t = self.b.bin(BinOp::LShr, address, k);
        let t = self.b.cast(CastOp::Trunc, t, self.t.i32);
        let m = self.i32(i64::from(directory::TOP_ENTRIES - 1));
        let t = self.b.bin(BinOp::And, t, m);
        let zero = self.i32(0);
        let block = self.raw_load(top, t, Some(zero), 1);
        let block = self.b.extract_value(block, 0);
        let none = self.i32(i64::from(directory::NONE));
        let has_block = self.b.cmp(Pred::INe, block, none);
        let k = self.i64(directory::PAGE_SHIFT.into());
        let p = self.b.bin(BinOp::LShr, address, k);
        let p = self.b.cast(CastOp::Trunc, p, self.t.i32);
        let m = self.i32(i64::from(directory::BLOCK_PAGES - 1));
        let p = self.b.bin(BinOp::And, p, m);
        let k = self.i32(directory::BLOCK_PAGES.trailing_zeros().into());
        let at = self.b.bin(BinOp::Shl, block, k);
        let at = self.b.bin(BinOp::Or, at, p);
        let entry = self.raw_load(blocks, at, Some(zero), 0b0111);
        let (srv, uav, offset) = (self.b.extract_value(entry, 0), self.b.extract_value(entry, 1), self.b.extract_value(entry, 2));
        let has_view = self.b.cmp(Pred::INe, srv, none);
        let mapped = self.b.bin(BinOp::And, inside, has_block);
        let mapped = self.b.bin(BinOp::And, mapped, has_view);
        Page { mapped, srv, uav, offset, whole: false }
    }

    /// `Bindings::known_runs` entry `k` as the page every address of the current access is in.
    fn known_run_page(&mut self, k: u8) -> Page {
        let Memory { bindings, .. } = self.memory.expect("the prologue binds b1 in a program that reads memory");
        let ret = self.b.module.ty(Type::Struct(Some("dx.types.CBufRet.i32".into()), vec![self.t.i32; 4]));
        let row = self.i32((Bindings::KNOWN_RUNS_DWORD / 4 + u32::from(k)).into());
        let row = self.op_call("dx.op.cbufferLoadLegacy.i32", 59, ret, &[self.t.handle, self.t.i32], RO, &[bindings, row]);
        let (srv, uav, offset) = (self.b.extract_value(row, 0), self.b.extract_value(row, 1), self.b.extract_value(row, 2));
        Page { mapped: self.b.module.i1(true), srv, uav, offset, whole: true }
    }

    /// Runs `f` where `ok` holds (an i1), and gives its value there and 0 elsewhere.
    pub(super) fn guarded(&mut self, ok: Value, f: impl FnOnce(&mut Self) -> Option<Value>) -> Option<Value> {
        let (then, join) = (self.b.new_block(), self.b.new_block());
        let from = self.b.current();
        self.b.cond_br(ok, then, join);
        self.b.at(then);
        let v = f(self);
        let end = self.b.current();
        self.b.br(join);
        self.b.at(join);
        let zero = self.i32(0);
        v.map(|v| self.b.phi(self.t.i32, vec![(v, end), (zero, from)]))
    }

    /// Where `address` (i64) is in its page's views.
    fn in_page(&mut self, page: &Page, address: Value) -> Value {
        let low = self.b.cast(CastOp::Trunc, address, self.t.i32);
        if page.whole {
            return self.b.bin(BinOp::Add, page.offset, low);
        }
        let m = self.i32((directory::PAGE_BYTES - 1) as i64);
        let low = self.b.bin(BinOp::And, low, m);
        self.b.bin(BinOp::Add, page.offset, low)
    }

    fn writable(&mut self, page: &Page) -> Value {
        let none = self.i32(i64::from(directory::NONE));
        self.b.cmp(Pred::INe, page.uav, none)
    }

    /// `n` dwords of title memory through `page`'s views from `at` (its place in them) on, four to a load, each read
    /// through the write view where the page has one and else through the read view; 0 where the page is unmapped. A
    /// dword past the views reads 0, as D3D's raw buffers read out of range.
    fn page_dwords(&mut self, page: &Page, at: Value, n: u32, width: u32, non_uniform: bool) -> Vec<Value> {
        let Memory { null_srv, null_uav, .. } = self.memory.expect("the prologue binds the directory of a program that reads memory");
        let writable = self.writable(page);
        let through_uav = self.b.bin(BinOp::And, page.mapped, writable);
        let yes = self.b.module.i1(true);
        let read_only = self.b.bin(BinOp::Xor, writable, yes);
        let through_srv = self.b.bin(BinOp::And, page.mapped, read_only);
        let mut values: Vec<Option<Value>> = vec![None; n as usize];
        for (through, index, null, uav) in [(through_uav, page.uav, null_uav, true), (through_srv, page.srv, null_srv, false)] {
            let index = self.b.select(through, index, null);
            let view = self.heap_view(index, shape::RAW_BUFFER, uav, 0, non_uniform);
            for first in (0..n).step_by(width as usize) {
                let count = (n - first).min(width);
                let k = self.i32(i64::from(4 * first));
                let place = self.b.bin(BinOp::Add, at, k);
                let loaded = self.raw_load(view, place, None, (1u8 << count) - 1);
                for c in 0..count {
                    let v = self.b.extract_value(loaded, c);
                    let slot = &mut values[(first + c) as usize];
                    *slot = Some(slot.map_or(v, |other| self.b.bin(BinOp::Or, other, v)));
                }
            }
        }
        values.into_iter().map(|v| v.expect("two views")).collect()
    }

    /// The write view of `page` where `enable` holds and the page has one, for `f` to write through at `address`'s place;
    /// what `f` gives there, and 0 elsewhere.
    fn through_write_view(
        &mut self,
        page: &Page,
        address: Value,
        enable: Value,
        f: impl FnOnce(&mut Self, Value, Value) -> Option<Value>,
    ) -> Option<Value> {
        let Memory { null_uav, .. } = self.memory.expect("the prologue binds the directory of a program that reads memory");
        let ok = self.b.bin(BinOp::And, enable, page.mapped);
        let writable = self.writable(page);
        let ok = self.b.bin(BinOp::And, ok, writable);
        let index = self.b.select(ok, page.uav, null_uav);
        let at = self.in_page(page, address);
        let view = self.heap_view(index, shape::RAW_BUFFER, true, 0, true);
        let v = f(self, view, at)?;
        let zero = self.i32(0);
        Some(self.b.select(ok, v, zero))
    }

    /// Each of the `n` dwords from `address` (i64) on, aligned down to a dword, with its page. The dwords span at most
    /// two pages: the first dword's and the last's.
    fn dword_pages(&mut self, address: Value, n: u32) -> Vec<(Page, Value)> {
        let m = self.i64(!3);
        let address = self.b.bin(BinOp::And, address, m);
        let first = self.page(address);
        if first.whole {
            return (0..n)
                .map(|i| {
                    let k = self.i64(i64::from(4 * i));
                    let a = self.b.bin(BinOp::Add, address, k);
                    (Page { ..first }, a)
                })
                .collect();
        }
        let last = if n > 1 {
            let k = self.i64(i64::from(4 * (n - 1)));
            let a = self.b.bin(BinOp::Add, address, k);
            Some(self.page(a))
        } else {
            None
        };
        let k = self.i64(directory::PAGE_SHIFT.into());
        let first_page = self.b.bin(BinOp::LShr, address, k);
        (0..n)
            .map(|i| {
                let k = self.i64(i64::from(4 * i));
                let a = self.b.bin(BinOp::Add, address, k);
                let page = match &last {
                    Some(last) if i > 0 => {
                        let shift = self.i64(directory::PAGE_SHIFT.into());
                        let p = self.b.bin(BinOp::LShr, a, shift);
                        let same = self.b.cmp(Pred::IEq, p, first_page);
                        Page {
                            mapped: self.b.select(same, first.mapped, last.mapped),
                            srv: self.b.select(same, first.srv, last.srv),
                            uav: self.b.select(same, first.uav, last.uav),
                            offset: self.b.select(same, first.offset, last.offset),
                            whole: false,
                        }
                    }
                    _ => Page { ..first },
                };
                (page, a)
            })
            .collect()
    }

    /// `n` dwords from `address` (i64) on, aligned down to a dword, dword `i` read where `read(i)` holds (an i1). They
    /// span at most two pages, the first dword's and the last's, and each dword takes its own page's: the first page's
    /// views are read four dwords to a load from the access's place, past the page's end where it runs over; the last
    /// page's a dword to a load, each at its own place, since the access starts before the page and so, in its views,
    /// before their start.
    fn read_dwords(&mut self, address: Value, n: u32, non_uniform: bool, mut read: impl FnMut(&mut Self, u32) -> Value) -> Vec<Value> {
        let m = self.i64(!3);
        let address = self.b.bin(BinOp::And, address, m);
        let first = self.page(address);
        let at = self.in_page(&first, address);
        let mut values = self.page_dwords(&first, at, n, 4, non_uniform);
        if !first.whole && n > 1 {
            let k = self.i64(i64::from(4 * (n - 1)));
            let end = self.b.bin(BinOp::Add, address, k);
            let last = self.page(end);
            let at = self.in_page(&last, address);
            let page = self.i32(directory::PAGE_BYTES as i64);
            let at = self.b.bin(BinOp::Sub, at, page);
            let later = self.page_dwords(&last, at, n, 1, non_uniform);
            let k = self.i32((directory::PAGE_BYTES - 1) as i64);
            let low = self.b.cast(CastOp::Trunc, address, self.t.i32);
            let low = self.b.bin(BinOp::And, low, k);
            for (i, (v, later)) in values.iter_mut().zip(later).enumerate().skip(1) {
                let k = self.i32(directory::PAGE_BYTES as i64 - 4 * i as i64);
                let same = self.b.cmp(Pred::IUlt, low, k);
                *v = self.b.select(same, *v, later);
            }
        }
        let zero = self.i32(0);
        values
            .into_iter()
            .enumerate()
            .map(|(i, v)| {
                let r = read(self, i as u32);
                self.b.select(r, v, zero)
            })
            .collect()
    }
}

/// Whether a program reads the clock, so its prologue starts the wave's count of reads ([`super::CLOCK`]).
pub(super) fn reads_clock(program: &crate::ir::Program) -> bool {
    program.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i.op, Op::SMemtime | Op::SMemrealtime))
}

/// `s_memtime` (or with `reference`, `s_memrealtime`) into `s[sdata:sdata+1]`: `b1`'s clock advanced by
/// [`crate::binding::CLOCK_STEP`] for each read the wave has made, this one included; the reference clock is the same
/// time at [`crate::binding::REALTIME_HZ`].
fn clock(cx: &mut Ctx<'_, '_>, reference: bool, sdata: u8) {
    use crate::binding::{CLOCK_HZ, CLOCK_STEP, REALTIME_HZ};
    let reads = cx.get(super::CLOCK);
    let one = cx.i32(1);
    let reads = cx.b.bin(BinOp::Add, reads, one);
    cx.set(super::CLOCK, reads);
    let b1 = cx.cbuffer_handle(crate::binding::BINDINGS, Bindings::DWORDS * 4);
    let dword = Bindings::CLOCK_DWORD;
    let row = cx.i32((dword / 4).into());
    let ret = cx.b.module.ty(Type::Struct(Some("dx.types.CBufRet.i32".into()), vec![cx.t.i32; 4]));
    let row = cx.op_call("dx.op.cbufferLoadLegacy.i32", 59, ret, &[cx.t.handle, cx.t.i32], RO, &[b1, row]);
    let (lo, hi) = (cx.b.extract_value(row, dword % 4), cx.b.extract_value(row, dword % 4 + 1));
    let base = cx.join(lo, hi);
    let i64_ty = cx.i64_ty();
    let reads = cx.zext(reads, i64_ty);
    let step = cx.i64(CLOCK_STEP as i64);
    let advanced = cx.b.bin(BinOp::Mul, reads, step);
    let mut ticks = cx.b.bin(BinOp::Add, base, advanced);
    if reference {
        let (num, den) = (cx.i64((REALTIME_HZ / 1_000_000) as i64), cx.i64((CLOCK_HZ / 1_000_000) as i64));
        let scaled = cx.b.bin(BinOp::Mul, ticks, num);
        ticks = cx.b.bin(BinOp::UDiv, scaled, den);
    }
    let (lo, hi) = cx.split(ticks);
    cx.set(Slot::from(sdata), lo);
    cx.set(Slot::from(sdata) + 1, hi);
}

/// A scalar memory instruction.
pub(super) fn smem(cx: &mut Ctx<'_, '_>, op: Op, s: &Smem) -> Result<()> {
    if matches!(op, Op::SDcacheInv | Op::SGl1Inv | Op::SDcacheWb | Op::SDcacheDiscard) {
        return Ok(());
    }
    if matches!(op, Op::SMemtime | Op::SMemrealtime) {
        clock(cx, op == Op::SMemrealtime, s.sdata);
        return Ok(());
    }
    let n = dwords(op).ok_or(Refusal::Op(op))?;
    let base = Slot::from(s.sbase);
    let soffset = match s.soffset {
        Some(o) => {
            let v = cx.src(o)?;
            cx.soffsets.insert((cx.cur, cx.index), v);
            v
        }
        None => cx.i32(0),
    };
    let table = super::descriptors::entry(cx.sources, cx.cur as u32, cx.index, s.sbase)
        .is_some_and(|r| cx.driver_sgprs.contains(&(r, crate::container::native::RootType::VertexBuffers)));
    if table && !op.name().starts_with("s_buffer_") {
        let values = vertex_buffer_dwords(cx, s.offset, soffset, n);
        for (i, v) in values.into_iter().enumerate() {
            cx.set(Slot::from(s.sdata) + i as Slot, v);
        }
        return Ok(());
    }
    let i64_ty = cx.i64_ty();
    let (w0, w1) = (cx.get(base), cx.get(base + 1));
    let k = cx.i32(0xFFFF);
    let hi = cx.b.bin(BinOp::And, w1, k);
    let address = cx.join(w0, hi);
    let values = if op.name().starts_with("s_buffer_") {
        // The offset is 32 bits, the immediate and the SGPR added; each dword is checked against the V#'s range.
        let imm = cx.i32(s.offset.into());
        let offset = cx.b.bin(BinOp::Add, imm, soffset);
        let offset = cx.zext(offset, i64_ty);
        let k = cx.i32(16);
        let stride = cx.b.bin(BinOp::LShr, w1, k);
        let k = cx.i32(0x3FFF);
        let stride = cx.b.bin(BinOp::And, stride, k);
        let records = cx.get(base + 2);
        let records = cx.zext(records, i64_ty);
        let wide = cx.zext(stride, i64_ty);
        let scaled = cx.b.bin(BinOp::Mul, records, wide);
        let zero = cx.i32(0);
        let raw = cx.b.cmp(Pred::IEq, stride, zero);
        let bytes = cx.b.select(raw, records, scaled);
        let address = cx.b.bin(BinOp::Add, address, offset);
        cx.read_dwords(address, n, false, |cx, i| {
            let k = cx.i64(i64::from(4 * i));
            let at = cx.b.bin(BinOp::Add, offset, k);
            cx.b.cmp(Pred::IUlt, at, bytes)
        })
    } else {
        // The immediate is signed, the SGPR unsigned.
        let imm = cx.i64(s.offset.into());
        let soffset = cx.zext(soffset, i64_ty);
        let address = cx.b.bin(BinOp::Add, address, imm);
        let address = cx.b.bin(BinOp::Add, address, soffset);
        let yes = cx.b.module.i1(true);
        cx.read_dwords(address, n, false, |_, _| yes)
    };
    for (i, v) in values.into_iter().enumerate() {
        cx.set(Slot::from(s.sdata) + i as Slot, v);
    }
    Ok(())
}

/// `n` dwords of the vertex-buffer table ([`crate::container::native::RootType::VertexBuffers`]) from byte `offset` plus
/// `soffset`, read from `b1`'s V#s ([`Bindings::vertex_buffers`]); a dword past the table reads 0.
fn vertex_buffer_dwords(cx: &mut Ctx<'_, '_>, offset: i32, soffset: Value, n: u32) -> Vec<Value> {
    let b1 = cx.memory.as_ref().expect("a program with scalar loads binds b1").bindings;
    let ret = cx.b.module.ty(Type::Struct(Some("dx.types.CBufRet.i32".into()), vec![cx.t.i32; 4]));
    let imm = cx.i32(offset.into());
    let bytes = cx.b.bin(BinOp::Add, imm, soffset);
    let two = cx.i32(2);
    let first = cx.b.bin(BinOp::LShr, bytes, two);
    let last = binding::VERTEX_BUFFER_SLOTS * 4 - 1;
    (0..n)
        .map(|i| {
            let k = cx.i32(i.into());
            let dword = cx.b.bin(BinOp::Add, first, k);
            let end = cx.i32(last.into());
            let inside = cx.b.cmp(Pred::IUle, dword, end);
            let zero = cx.i32(0);
            let at = cx.b.select(inside, dword, zero);
            let two = cx.i32(2);
            let row = cx.b.bin(BinOp::LShr, at, two);
            let base = cx.i32((Bindings::VERTEX_BUFFERS_DWORD / 4).into());
            let row = cx.b.bin(BinOp::Add, row, base);
            let row = cx.op_call("dx.op.cbufferLoadLegacy.i32", 59, ret, &[cx.t.handle, cx.t.i32], RO, &[b1, row]);
            let three = cx.i32(3);
            let lane = cx.b.bin(BinOp::And, at, three);
            let mut v = cx.b.extract_value(row, 0);
            for c in 1..4u32 {
                let k = cx.i32(c.into());
                let is = cx.b.cmp(Pred::IEq, lane, k);
                let x = cx.b.extract_value(row, c);
                v = cx.b.select(is, x, v);
            }
            cx.b.select(inside, v, zero)
        })
        .collect()
}

/// A buffer address: the V#'s fields and the parts of the address its range checks look at.
struct BufferAt {
    address: Value,
    /// The V#'s last word: its DST_SEL and format.
    word3: Value,
    /// The VGPR and immediate offsets (i64).
    offset: Value,
    /// The offset plus the SGPR offset, which a raw buffer checks (i64).
    raw_at: Value,
    stride: Value,
    records: Value,
    index_in: Value,
    has_records: Value,
    oob: Value,
}

impl BufferAt {
    fn new(cx: &mut Ctx<'_, '_>, b: &Buf) -> Result<BufferAt> {
        let w: Vec<Value> = (0..4).map(|i| cx.get(Slot::from(b.srsrc) + i)).collect();
        let zero = cx.i32(0);
        let index = if b.idxen { cx.get(cx.vgpr(b.vaddr)) } else { zero };
        let voffset = if b.offen { cx.get(cx.vgpr(b.vaddr + u8::from(b.idxen))) } else { zero };
        let soffset = cx.src(b.soffset)?;
        Ok(BufferAt::of(cx, &w, index, voffset, soffset, b.offset))
    }

    /// The address of the V# `w` at `index`, the VGPR offset `voffset`, the SGPR offset `soffset` and the immediate
    /// `imm`.
    fn of(cx: &mut Ctx<'_, '_>, w: &[Value], index: Value, voffset: Value, soffset: Value, imm: u16) -> BufferAt {
        let i64_ty = cx.i64_ty();
        let k = cx.i32(0xFFFF);
        let hi = cx.b.bin(BinOp::And, w[1], k);
        let base = cx.join(w[0], hi);
        let k = cx.i32(16);
        let stride = cx.b.bin(BinOp::LShr, w[1], k);
        let k = cx.i32(0x3FFF);
        let stride = cx.b.bin(BinOp::And, stride, k);
        let k = cx.i32(28);
        let oob = cx.b.bin(BinOp::LShr, w[3], k);
        let k = cx.i32(3);
        let oob = cx.b.bin(BinOp::And, oob, k);
        let imm = cx.i32(imm.into());
        let offset = cx.b.bin(BinOp::Add, voffset, imm);
        let offset = cx.zext(offset, i64_ty);
        let (stride, index) = (cx.zext(stride, i64_ty), cx.zext(index, i64_ty));
        let strided = cx.b.bin(BinOp::Mul, stride, index);
        let at = cx.b.bin(BinOp::Add, strided, offset);
        let soffset = cx.zext(soffset, i64_ty);
        let address = cx.b.bin(BinOp::Add, base, soffset);
        let address = cx.b.bin(BinOp::Add, address, at);
        let raw_at = cx.b.bin(BinOp::Add, offset, soffset);
        let records = cx.zext(w[2], i64_ty);
        let index_in = cx.b.cmp(Pred::IUlt, index, records);
        let none = cx.i64(0);
        let has_records = cx.b.cmp(Pred::INe, records, none);
        BufferAt { address, word3: w[3], offset, raw_at, stride, records, index_in, has_records, oob }
    }

    /// Whether dword `i` is in the V#'s range, by its OOB_SELECT.
    fn inside(&self, cx: &mut Ctx<'_, '_>, i: u32) -> Value {
        let k = cx.i64(i64::from(4 * (i + 1)));
        self.holds(cx, k)
    }

    /// Whether the first `k` bytes (i64) are in the V#'s range, by its OOB_SELECT.
    fn holds(&self, cx: &mut Ctx<'_, '_>, k: Value) -> Value {
        let end = cx.b.bin(BinOp::Add, self.offset, k);
        let in_stride = cx.b.cmp(Pred::IUle, end, self.stride);
        let structured_offset = cx.b.bin(BinOp::And, self.index_in, in_stride);
        let end = cx.b.bin(BinOp::Add, self.raw_at, k);
        let raw = cx.b.cmp(Pred::IUle, end, self.records);
        let modes = [structured_offset, self.index_in, self.has_records];
        let mut ok = raw;
        for (mode, v) in modes.into_iter().enumerate() {
            let m = cx.i32(mode as i64);
            let is = cx.b.cmp(Pred::IEq, self.oob, m);
            ok = cx.b.select(is, v, ok);
        }
        ok
    }
}

/// Refuses an instruction whose `count` VGPRs from `first` on run past v255.
fn vgprs(op: Op, first: u8, count: u32) -> Result<()> {
    if u32::from(first) + count > 256 { Err(Refusal::Form(op, "VGPRs past v255")) } else { Ok(()) }
}

/// A MUBUF instruction: dword loads and stores and 32-bit atomics, and the cache invalidations, which have nothing to
/// do on the host.
pub(super) fn buffer(cx: &mut Ctx<'_, '_>, op: Op, b: &Buf) -> Result<()> {
    if matches!(op, Op::BufferGl0Inv | Op::BufferGl1Inv) {
        return Ok(());
    }
    let access = access(op).ok_or(Refusal::Op(op))?;
    if b.lds || b.tfe {
        return Err(Refusal::Form(op, "the data to LDS or TFE"));
    }
    vgprs(op, b.vaddr, u32::from(b.idxen) + u32::from(b.offen))?;
    vgprs(op, b.vdata, access.data().max(access.results(b.glc)))?;
    if let Some((k, word3)) = cx.typed_view {
        return view_access(cx, op, access, b, k, word3);
    }
    cx.part("address");
    let at = BufferAt::new(cx, b)?;
    let active = cx.active();
    if let Access::Format(n, place) | Access::StoreFormat(n, place) = access {
        cx.part("format decode");
        let format = match b.format {
            Some(f) => cx.i32(f.into()),
            None => {
                let k = cx.i32(12);
                let f = cx.b.bin(BinOp::LShr, at.word3, k);
                let k = cx.i32(0x7F);
                cx.b.bin(BinOp::And, f, k)
            }
        };
        if let Access::Format(..) = access {
            format_load(cx, &at, format, active, n, place, b.vdata);
        } else {
            format_store(cx, &at, format, b.format, active, n, place, b.vdata);
        }
        return Ok(());
    }
    if let Access::Part { bytes, .. } | Access::StorePart { bytes, .. } = access {
        let k = cx.i64(bytes.into());
        let inside = at.holds(cx, k);
        let ok = cx.b.bin(BinOp::And, inside, active);
        sub_dword(cx, access, at.address, b.vdata, b.vdata, ok);
        return Ok(());
    }
    vector(cx, access, at.address, b.vdata, b.vdata, b.glc, |cx, i| {
        let ok = at.inside(cx, i);
        cx.b.bin(BinOp::And, ok, active)
    });
    Ok(())
}

/// Whether a typed view ([`binding::TypedView`]) of a V# whose word 3 is `word3` takes the MUBUF or MTBUF access `op`
/// whole: a typed load or store in the V#'s own format by index alone (no VGPR, SGPR or immediate offset), so the V#'s
/// check of it is the view's bounds; a store only where the host converts its channels as the console does, not into
/// 8- or 16-bit integer channels, which a typed UAV store saturates and the console wraps.
pub(super) fn view_takes(op: Op, b: &Buf, word3: u32) -> bool {
    use super::formats::{SINT, UINT};
    let format = word3 >> 12 & 0x7F;
    let Some((layout, nf)) = super::formats::format(format) else { return false };
    let typed = match access(op) {
        Some(Access::Format(..)) => true,
        Some(Access::StoreFormat(..)) => !matches!(nf, UINT | SINT) || matches!(layout, 4 | 11 | 14),
        _ => false,
    };
    typed
        && binding::TypedView::holds(format)
        && word3 >> 28 & 3 <= 1
        && b.idxen
        && !b.offen
        && b.offset == 0
        && matches!(b.soffset, Operand::Null | Operand::Int(0))
        && !b.lds
        && !b.tfe
        && b.format.is_none_or(|f| u32::from(f) == format)
}

/// A typed load or store ([`view_takes`]) through `Bindings::typed_views` entry `k`, a typed UAV over the V#'s range in
/// its format, whose word 3 is `word3`: one `bufferLoad` or `bufferStore` at the index, the host converting the
/// format. Past the view's elements a load reads 0 in every channel, as the console's does, but a missing alpha, which
/// D3D reads as 1 there and the console as 0, so it is 1 only below the view's elements; a store there, or from a
/// lane off in EXEC (sent past every element), is dropped.
fn view_access(cx: &mut Ctx<'_, '_>, op: Op, access: Access, b: &Buf, k: u8, word3: u32) -> Result<()> {
    use super::formats::{self, SINT, UINT};
    let Some((layout, nf)) = formats::format(word3 >> 12 & 0x7F) else { return Err(Refusal::Op(op)) };
    let count = formats::LAYOUTS[usize::from(layout)].len();
    let float = !matches!(nf, UINT | SINT);
    cx.part("view");
    let Memory { bindings, .. } = cx.memory.expect("the prologue binds b1 in a program that reads memory");
    let ret = cx.b.module.ty(Type::Struct(Some("dx.types.CBufRet.i32".into()), vec![cx.t.i32; 4]));
    let row = cx.i32((Bindings::TYPED_VIEWS_DWORD / 4 + u32::from(k)).into());
    let row = cx.op_call("dx.op.cbufferLoadLegacy.i32", 59, ret, &[cx.t.handle, cx.t.i32], RO, &[bindings, row]);
    let (uav, elements) = (cx.b.extract_value(row, 0), cx.b.extract_value(row, 1));
    let ty = match nf {
        UINT => 5,
        SINT => 4,
        _ => 9,
    };
    let view = cx.heap_view(uav, shape::TYPED_BUFFER, true, ty | (count as u32) << 8, false);
    let index = cx.get(cx.vgpr(b.vaddr));
    let (value_ty, suffix) = if float { (cx.t.f32, "f32") } else { (cx.t.i32, "i32") };
    let word3 = cx.i32(word3.into());
    let undef = cx.b.module.undef(cx.t.i32);
    let one = cx.i32(if float { 1.0f32.to_bits().into() } else { 1 });
    match access {
        Access::Format(n, place) => {
            cx.part("load");
            let r =
                cx.b.module
                    .ty(Type::Struct(Some(format!("dx.types.ResRet.{suffix}")), vec![value_ty, value_ty, value_ty, value_ty, cx.t.i32]));
            let loaded =
                cx.op_call(&format!("dx.op.bufferLoad.{suffix}"), 68, r, &[cx.t.handle, cx.t.i32, cx.t.i32], RO, &[view, index, undef]);
            let inside = cx.b.cmp(Pred::IUlt, index, elements);
            let zero = cx.i32(0);
            let channels: [Value; 4] = std::array::from_fn(|c| match c {
                _ if c < count => {
                    let v = cx.b.extract_value(loaded, c as u32);
                    if float { cx.bitcast(v, cx.t.i32) } else { v }
                }
                3 => cx.b.select(inside, one, zero),
                _ => zero,
            });
            let integer = (place != Place::Whole).then(|| cx.b.module.i1(!float));
            put_channels(cx, word3, channels, one, integer, n, place, b.vdata);
        }
        Access::StoreFormat(n, place) => {
            let nf = cx.i32(nf.into());
            let channels = stored_channels(cx, word3, nf, n, place, b.vdata);
            cx.part("write");
            let values: Vec<Value> = channels.iter().map(|&c| if float { cx.bitcast(c, cx.t.f32) } else { c }).collect();
            let active = cx.active();
            let past = cx.i32(-1);
            let at = cx.b.select(active, index, past);
            let mask = cx.b.module.i8(0xF);
            let params = [&[cx.t.handle][..], &[cx.t.i32; 2], &[value_ty; 4], &[cx.t.i8]].concat();
            let args = [&[view, at, undef][..], &values, &[mask]].concat();
            cx.op_call(&format!("dx.op.bufferStore.{suffix}"), 69, cx.t.void, &params, NU, &args);
        }
        _ => return Err(Refusal::Op(op)),
    }
    Ok(())
}

/// One input of a vertex program's fetch ([`super::fetch`]): `a`'s element of the vertex at `index` in its slot's
/// V# in `b1`, its first `channels` channels as `a` selects them into `v[vdata]` on. The element is at byte
/// `index * stride + offset`, kept in 64 bits as the V#'s raw range check's offset, so an element past 4 GiB reads 0
/// with no check of its own (one an NVIDIA driver failed to compile a vertex shader with).
pub(super) fn fetch_element(cx: &mut Ctx<'_, '_>, a: &super::fetch::Attribute, index: Value, vdata: u8, channels: u32) {
    let zero = cx.i32(0);
    let w = vertex_buffer_dwords(cx, 16 * i32::from(a.slot), zero, 4);
    let k = cx.i32(16);
    let stride = cx.b.bin(BinOp::LShr, w[1], k);
    let k = cx.i32(0x3FFF);
    let stride = cx.b.bin(BinOp::And, stride, k);
    let i64_ty = cx.i64_ty();
    let (index, stride) = (cx.zext(index, i64_ty), cx.zext(stride, i64_ty));
    let offset = cx.b.bin(BinOp::Mul, index, stride);
    let k = cx.i64(a.offset.into());
    let offset = cx.b.bin(BinOp::Add, offset, k);
    let mut at = BufferAt::of(cx, &w, zero, zero, zero, 0);
    at.address = cx.b.bin(BinOp::Add, at.address, offset);
    (at.offset, at.raw_at) = (offset, offset);
    let select = a.select.iter().enumerate().fold(0u32, |s, (c, &x)| s | u32::from(x) << (3 * c));
    at.word3 = cx.i32(select.into());
    let format = cx.i32(a.format.into());
    let active = cx.active();
    format_load(cx, &at, format, active, channels, Place::Whole, vdata);
}

/// A typed load: the element of `format` (i32) at the buffer address, checked all or nothing against the V#'s range,
/// unpacked, and its first `n` channels written to `v[vdata]` on as the V#'s DST_SEL picks them, in `place`. Out of
/// range, every channel is 0 but a selected one. A D16 channel is a float format's value narrowed to the nearest even
/// half, or an integer format's low 16 bits.
fn format_load(cx: &mut Ctx<'_, '_>, at: &BufferAt, format: Value, active: Value, n: u32, place: Place, vdata: u8) {
    cx.part("format decode");
    let element = super::formats::element(cx, format);
    cx.part("bounds");
    let i64_ty = cx.i64_ty();
    let bytes = cx.zext(element.bytes, i64_ty);
    let inside = at.holds(cx, bytes);
    let inside = cx.b.bin(BinOp::And, inside, active);
    cx.part("directory");
    let low = cx.b.cast(CastOp::Trunc, at.address, cx.t.i32);
    let k = cx.i32(3);
    let shift = cx.b.bin(BinOp::And, low, k);
    let end = cx.b.bin(BinOp::Add, element.bytes, shift);
    let dwords = cx.read_dwords(at.address, 4, true, |cx, i| {
        let k = cx.i32(i64::from(4 * i));
        let needed = cx.b.cmp(Pred::IUlt, k, end);
        cx.b.bin(BinOp::And, inside, needed)
    });
    cx.part("unaligned element");
    let k = cx.i32(3);
    let bits = cx.b.bin(BinOp::Shl, shift, k);
    let k = cx.i32(32);
    let rest = cx.b.bin(BinOp::Sub, k, bits);
    let k = cx.i32(31);
    let rest = cx.b.bin(BinOp::And, rest, k);
    let zero = cx.i32(0);
    let aligned = cx.b.cmp(Pred::IEq, bits, zero);
    let element_dwords: [Value; 4] = std::array::from_fn(|i| {
        let low = cx.b.bin(BinOp::LShr, dwords[i], bits);
        let high = match dwords.get(i + 1) {
            Some(&next) => cx.b.bin(BinOp::Shl, next, rest),
            None => zero,
        };
        let high = cx.b.select(aligned, zero, high);
        cx.b.bin(BinOp::Or, low, high)
    });
    cx.part("format decode");
    let channels = element.unpack(cx, &element_dwords);
    let zero = cx.i32(0);
    let channels = channels.map(|c| cx.b.select(inside, c, zero));
    let one = element.one(cx);
    let integer = (place != Place::Whole).then(|| element.integer(cx));
    put_channels(cx, at.word3, channels, one, integer, n, place, vdata);
}

/// A typed load's result: of the element's four `channels` (i32 bits), the first `n` as DST_SEL in `word3` picks them
/// (`one` where it picks 1), written to `v[vdata]` on in `place`. A D16 channel is the low 16 bits where `integer`
/// holds, else the float narrowed to the nearest even half.
#[allow(clippy::too_many_arguments)]
fn put_channels(
    cx: &mut Ctx<'_, '_>,
    word3: Value,
    channels: [Value; 4],
    one: Value,
    integer: Option<Value>,
    n: u32,
    place: Place,
    vdata: u8,
) {
    let zero = cx.i32(0);
    cx.part("swizzle");
    let mut picked = Vec::new();
    for k in 0..n {
        let shift = cx.i32(i64::from(3 * k));
        let sel = cx.b.bin(BinOp::LShr, word3, shift);
        let seven = cx.i32(7);
        let sel = cx.b.bin(BinOp::And, sel, seven);
        let mut v = zero;
        for (code, value) in [(1, one), (4, channels[0]), (5, channels[1]), (6, channels[2]), (7, channels[3])] {
            let c = cx.i32(code);
            let is = cx.b.cmp(Pred::IEq, sel, c);
            v = cx.b.select(is, value, v);
        }
        if let Some(integer) = integer {
            let k = cx.i32(0xFFFF);
            let low = cx.b.bin(BinOp::And, v, k);
            let f = cx.bitcast(v, cx.t.f32);
            let half = super::f16::narrow(cx, f, super::hwreg::Round::NearestEven);
            v = cx.b.select(integer, low, half);
        }
        picked.push(v);
    }
    cx.part("result");
    let (keep, k16) = (cx.i32(0xFFFF), cx.i32(16));
    match place {
        Place::Whole => {
            for (k, v) in picked.into_iter().enumerate() {
                cx.vdst(vdata + k as u8, v);
            }
        }
        Place::High => {
            let old = cx.get(cx.vgpr(vdata));
            let kept = cx.b.bin(BinOp::And, old, keep);
            let high = cx.b.bin(BinOp::Shl, picked[0], k16);
            let v = cx.b.bin(BinOp::Or, kept, high);
            cx.vdst(vdata, v);
        }
        Place::Low => {
            for (k, pair) in picked.chunks(2).enumerate() {
                let high = match pair.get(1) {
                    Some(&h) => cx.b.bin(BinOp::Shl, h, k16),
                    None => {
                        let old = cx.get(cx.vgpr(vdata + k as u8));
                        let k = cx.i32(0xFFFF_0000);
                        cx.b.bin(BinOp::And, old, k)
                    }
                };
                let v = cx.b.bin(BinOp::Or, pair[0], high);
                cx.vdst(vdata + k as u8, v);
            }
        }
    }
}

/// A typed store: the first `n` channels from `v[vdata]` on, in `place`, each to the element's channel the V#'s DST_SEL
/// gives it (so a load through the same V# reads them back where they were), the channels none reaches 0, packed into
/// the element of `format` (i32; `fixed` when the instruction gives it) and written at the buffer address where the
/// element is in the V#'s range, all or nothing. A D16 channel is an f16 widened for a float format, the 16 bits zero-
/// or sign-extended for an integer one. The element sits at its components' alignment, so it spans at most four dwords;
/// a dword it fills is stored whole, one it covers part of has its bytes cleared with an atomic AND and set with an
/// atomic OR, since other lanes may write the rest of the dword. With the format fixed, the dwords and the ways of
/// writing them the element can't take are left out.
#[allow(clippy::too_many_arguments)]
fn format_store(cx: &mut Ctx<'_, '_>, at: &BufferAt, format: Value, fixed: Option<u8>, active: Value, n: u32, place: Place, vdata: u8) {
    use super::formats;
    cx.part("format decode");
    let element = formats::element(cx, format);
    let channels = stored_channels(cx, at.word3, element.nf, n, place, vdata);
    cx.part("format encode");
    let packed = element.pack(cx, &channels);
    cx.part("bounds");
    let i64_ty = cx.i64_ty();
    let bytes = cx.zext(element.bytes, i64_ty);
    let inside = at.holds(cx, bytes);
    let inside = cx.b.bin(BinOp::And, inside, active);
    cx.part("unaligned element");
    let zero = cx.i32(0);
    let (ones, k4, k8) = (cx.i32(-1), cx.i32(4), cx.i32(8));
    let masks: [Value; 4] = std::array::from_fn(|i| {
        let start = cx.i32(4 * i as i64);
        let left = cx.b.bin(BinOp::Sub, element.bytes, start);
        let full = cx.b.cmp(Pred::ISge, left, k4);
        let none = cx.b.cmp(Pred::ISle, left, zero);
        let one = cx.i32(1);
        let bits = cx.b.bin(BinOp::Mul, left, k8);
        let k31 = cx.i32(31);
        let bits = cx.b.bin(BinOp::And, bits, k31);
        let part = cx.b.bin(BinOp::Shl, one, bits);
        let part = cx.b.bin(BinOp::Sub, part, one);
        let m = cx.b.select(full, ones, part);
        cx.b.select(none, zero, m)
    });
    let low = cx.b.cast(CastOp::Trunc, at.address, cx.t.i32);
    let k = cx.i32(3);
    let shift = cx.b.bin(BinOp::And, low, k);
    let bits = cx.b.bin(BinOp::Shl, shift, k);
    let k = cx.i32(32);
    let rest = cx.b.bin(BinOp::Sub, k, bits);
    let k = cx.i32(31);
    let rest = cx.b.bin(BinOp::And, rest, k);
    let aligned = cx.b.cmp(Pred::IEq, bits, zero);
    let shifted = |cx: &mut Ctx<'_, '_>, words: &[Value; 4], i: usize| {
        let here = cx.b.bin(BinOp::Shl, words[i], bits);
        if i == 0 {
            return here;
        }
        let carried = cx.b.bin(BinOp::LShr, words[i - 1], rest);
        let carried = cx.b.select(aligned, zero, carried);
        cx.b.bin(BinOp::Or, here, carried)
    };
    let (dwords, whole, part) = match fixed.and_then(|f| formats::format(f.into())) {
        Some((layout, _)) => {
            let bytes = formats::bytes(layout);
            let widths: Vec<u8> = formats::LAYOUTS[usize::from(layout)].iter().map(|&(_, w)| w).collect();
            let align = match widths.first() {
                Some(&w) if matches!(w, 8 | 16) && widths.iter().all(|&x| x == w) => u32::from(w / 8),
                _ => 4,
            };
            ((bytes + 4 - align).div_ceil(4).min(4), bytes >= 4, !bytes.is_multiple_of(4) || align < 4)
        }
        None => (4, true, true),
    };
    cx.part("directory");
    let pages = cx.dword_pages(at.address, dwords);
    cx.part("write");
    for (i, (page, a)) in pages.into_iter().enumerate() {
        let value = shifted(cx, &packed, i);
        let mask = shifted(cx, &masks, i);
        let value = cx.b.bin(BinOp::And, value, mask);
        let filled = cx.b.cmp(Pred::IEq, mask, ones);
        if whole {
            let enable = cx.b.bin(BinOp::And, inside, filled);
            cx.through_write_view(&page, a, enable, |cx, view, at| {
                let (undef, m) = (cx.b.module.undef(cx.t.i32), cx.b.module.i8(1));
                let params = [&[cx.t.handle][..], &[cx.t.i32; 6], &[cx.t.i8]].concat();
                let args = [view, at, undef, value, undef, undef, undef, m];
                cx.op_call("dx.op.bufferStore.i32", 69, cx.t.void, &params, NU, &args);
                None
            });
        }
        if part {
            let touched = cx.b.cmp(Pred::INe, mask, zero);
            let yes = cx.b.module.i1(true);
            let not_filled = cx.b.bin(BinOp::Xor, filled, yes);
            let enable = cx.b.bin(BinOp::And, inside, touched);
            let enable = cx.b.bin(BinOp::And, enable, not_filled);
            let clear = cx.b.bin(BinOp::Xor, mask, ones);
            cx.through_write_view(&page, a, enable, |cx, view, at| {
                let undef = cx.b.module.undef(cx.t.i32);
                let params = [&[cx.t.handle][..], &[cx.t.i32; 5]].concat();
                for (code, operand) in [(1, clear), (2, value)] {
                    let code = cx.i32(code);
                    cx.op_call("dx.op.atomicBinOp.i32", 78, cx.t.i32, &params, NU, &[view, code, at, undef, undef, operand]);
                }
                None
            });
        }
    }
}

/// A typed store's channels: the first `n` from `v[vdata]` on, in `place`, each to the element's channel DST_SEL in
/// `word3` gives it (the last one there wins), the channels none reaches 0. A D16 channel is an f16 widened, or for
/// number format `nf` UINT or SINT the 16 bits zero- or sign-extended.
fn stored_channels(cx: &mut Ctx<'_, '_>, word3: Value, nf: Value, n: u32, place: Place, vdata: u8) -> [Value; 4] {
    use super::formats::{SINT, UINT};
    let (k16, k_half) = (cx.i32(16), cx.i32(0xFFFF));
    let (uint, sint) = (cx.i32(UINT.into()), cx.i32(SINT.into()));
    let is_uint = cx.b.cmp(Pred::IEq, nf, uint);
    let is_sint = cx.b.cmp(Pred::IEq, nf, sint);
    let data: Vec<Value> = (0..n)
        .map(|k| {
            let (r, high) = match place {
                Place::Whole => return cx.get(cx.vgpr(vdata + k as u8)),
                Place::Low => (vdata + (k / 2) as u8, k % 2 == 1),
                Place::High => (vdata, true),
            };
            let mut v = cx.get(cx.vgpr(r));
            if high {
                v = cx.b.bin(BinOp::LShr, v, k16);
            }
            let zext = cx.b.bin(BinOp::And, v, k_half);
            let up = cx.b.bin(BinOp::Shl, v, k16);
            let sext = cx.b.bin(BinOp::AShr, up, k16);
            let wide = super::f16::widen(cx, zext);
            let float = cx.bitcast(wide, cx.t.i32);
            let v = cx.b.select(is_uint, zext, float);
            cx.b.select(is_sint, sext, v)
        })
        .collect();
    cx.part("swizzle");
    let zero = cx.i32(0);
    std::array::from_fn(|c| {
        let mut v = zero;
        for (k, &d) in data.iter().enumerate() {
            let shift = cx.i32(3 * k as i64);
            let sel = cx.b.bin(BinOp::LShr, word3, shift);
            let seven = cx.i32(7);
            let sel = cx.b.bin(BinOp::And, sel, seven);
            let code = cx.i32(4 + c as i64);
            let is = cx.b.cmp(Pred::IEq, sel, code);
            v = cx.b.select(is, d, v);
        }
        v
    })
}

/// A GLOBAL instruction: dword loads and stores and 32-bit atomics at a 64-bit address, unchecked but for the
/// directory.
pub(super) fn global(cx: &mut Ctx<'_, '_>, op: Op, f: &Flat) -> Result<()> {
    let access = access(op).ok_or(Refusal::Op(op))?;
    if f.lds {
        return Err(Refusal::Form(op, "the data to LDS"));
    }
    vgprs(op, f.addr, if f.saddr.is_some() { 1 } else { 2 })?;
    vgprs(op, f.data, access.data())?;
    vgprs(op, f.vdst, access.results(f.glc))?;
    let i64_ty = cx.i64_ty();
    let address = match f.saddr {
        Some(o) => {
            let slot = cx.slot_of(o).ok_or(Refusal::Form(op, "a special scalar base"))?;
            let (lo, hi) = (cx.get(slot), cx.get(slot + 1));
            let base = cx.join(lo, hi);
            let v = cx.get(cx.vgpr(f.addr));
            let v = cx.zext(v, i64_ty);
            cx.b.bin(BinOp::Add, base, v)
        }
        None => {
            let (lo, hi) = (cx.get(cx.vgpr(f.addr)), cx.get(cx.vgpr(f.addr + 1)));
            cx.join(lo, hi)
        }
    };
    let imm = cx.i64(f.offset.into());
    let address = cx.b.bin(BinOp::Add, address, imm);
    let active = cx.active();
    if let Access::Part { .. } | Access::StorePart { .. } = access {
        sub_dword(cx, access, address, f.data, f.vdst, active);
        return Ok(());
    }
    vector(cx, access, address, f.data, f.vdst, f.glc, |_, _| active);
    Ok(())
}

/// A byte or short load or store at `address` (i64, any alignment) in the lanes where `ok` holds: its bytes are in the
/// dword around `address` and, where they cross its end, the next one. A load reads both dwords (0 where `ok` is false
/// or a page is unmapped) and shifts the value out; a store clears its bits in each dword it touches with an atomic AND
/// and sets them with an atomic OR, so lanes writing other bytes of the same dword keep theirs.
fn sub_dword(cx: &mut Ctx<'_, '_>, access: Access, address: Value, data: u8, vdst: u8, ok: Value) {
    let low = cx.b.cast(CastOp::Trunc, address, cx.t.i32);
    let k = cx.i32(3);
    let low = cx.b.bin(BinOp::And, low, k);
    let k = cx.i32(3);
    let bits = cx.b.bin(BinOp::Shl, low, k);
    match access {
        Access::Part { bytes, signed, place } => {
            let end = cx.i32(i64::from(4 - bytes));
            let crosses = cx.b.cmp(Pred::IUgt, low, end);
            let next = cx.b.bin(BinOp::And, ok, crosses);
            let dwords = cx.read_dwords(address, 2, true, |_, i| if i == 0 { ok } else { next });
            let first = cx.b.bin(BinOp::LShr, dwords[0], bits);
            let k = cx.i32(32);
            let rest = cx.b.bin(BinOp::Sub, k, bits);
            let k = cx.i32(31);
            let rest = cx.b.bin(BinOp::And, rest, k);
            let second = cx.b.bin(BinOp::Shl, dwords[1], rest);
            let zero = cx.i32(0);
            let aligned = cx.b.cmp(Pred::IEq, bits, zero);
            let second = cx.b.select(aligned, zero, second);
            let value = cx.b.bin(BinOp::Or, first, second);
            let k = cx.i32(i64::from(32 - 8 * bytes));
            let up = cx.b.bin(BinOp::Shl, value, k);
            let value = cx.b.bin(if signed { BinOp::AShr } else { BinOp::LShr }, up, k);
            let old = cx.get(cx.vgpr(vdst));
            let value = match place {
                Place::Whole => value,
                Place::Low => {
                    let (keep, half) = (cx.i32(0xFFFF_0000), cx.i32(0xFFFF));
                    let kept = cx.b.bin(BinOp::And, old, keep);
                    let value = cx.b.bin(BinOp::And, value, half);
                    cx.b.bin(BinOp::Or, kept, value)
                }
                Place::High => {
                    let (keep, k) = (cx.i32(0xFFFF), cx.i32(16));
                    let kept = cx.b.bin(BinOp::And, old, keep);
                    let value = cx.b.bin(BinOp::Shl, value, k);
                    cx.b.bin(BinOp::Or, kept, value)
                }
            };
            cx.vdst(vdst, value);
        }
        Access::StorePart { bytes, high } => {
            let i64_ty = cx.i64_ty();
            let mut v = cx.get(cx.vgpr(data));
            if high {
                let k = cx.i32(16);
                v = cx.b.bin(BinOp::LShr, v, k);
            }
            let width = (1i64 << (8 * bytes)) - 1;
            let k = cx.i32(width);
            let v = cx.b.bin(BinOp::And, v, k);
            let v = cx.zext(v, i64_ty);
            let bits = cx.zext(bits, i64_ty);
            let value = cx.b.bin(BinOp::Shl, v, bits);
            let k = cx.i64(width);
            let mask = cx.b.bin(BinOp::Shl, k, bits);
            for (i, (page, a)) in cx.dword_pages(address, 2).into_iter().enumerate() {
                let k = cx.i64(32 * i as i64);
                let part = |cx: &mut Ctx<'_, '_>, x| {
                    let x = cx.b.bin(BinOp::LShr, x, k);
                    cx.b.cast(CastOp::Trunc, x, cx.t.i32)
                };
                let (value, mask) = (part(cx, value), part(cx, mask));
                let zero = cx.i32(0);
                let touched = cx.b.cmp(Pred::INe, mask, zero);
                let enable = cx.b.bin(BinOp::And, ok, touched);
                let ones = cx.i32(-1);
                let clear = cx.b.bin(BinOp::Xor, mask, ones);
                cx.through_write_view(&page, a, enable, |cx, view, at| {
                    let undef = cx.b.module.undef(cx.t.i32);
                    let params = [&[cx.t.handle][..], &[cx.t.i32; 5]].concat();
                    for (code, operand) in [(1, clear), (2, value)] {
                        let code = cx.i32(code);
                        cx.op_call("dx.op.atomicBinOp.i32", 78, cx.t.i32, &params, NU, &[view, code, at, undef, undef, operand]);
                    }
                    None
                });
            }
        }
        _ => unreachable!("only bytes and shorts take this path"),
    }
}

/// A vector memory access at `address` (i64) in the lanes and dwords `enable` gives: data from `v[data]` on, results to
/// `v[vdst]` on.
fn vector(
    cx: &mut Ctx<'_, '_>,
    access: Access,
    address: Value,
    data: u8,
    vdst: u8,
    glc: bool,
    mut enable: impl FnMut(&mut Ctx<'_, '_>, u32) -> Value,
) {
    match access {
        Access::Format(..) | Access::StoreFormat(..) => unreachable!("typed loads and stores take a V#"),
        Access::Part { .. } | Access::StorePart { .. } => unreachable!("bytes and shorts take `sub_dword`"),
        Access::Load(n) => {
            let values = cx.read_dwords(address, n, true, |cx, i| enable(cx, i));
            for (i, v) in values.into_iter().enumerate() {
                cx.vdst(vdst + i as u8, v);
            }
        }
        Access::Store(n) => {
            let values: Vec<Value> = (0..n).map(|i| cx.get(cx.vgpr(data + i as u8))).collect();
            for (i, (page, a)) in cx.dword_pages(address, n).into_iter().enumerate() {
                let e = enable(cx, i as u32);
                cx.through_write_view(&page, a, e, |cx, view, at| {
                    let (undef, mask) = (cx.b.module.undef(cx.t.i32), cx.b.module.i8(1));
                    let params = [&[cx.t.handle][..], &[cx.t.i32; 6], &[cx.t.i8]].concat();
                    let args = [view, at, undef, values[i], undef, undef, undef, mask];
                    cx.op_call("dx.op.bufferStore.i32", 69, cx.t.void, &params, NU, &args);
                    None
                });
            }
        }
        Access::Atomic(atomic) => {
            let src = cx.get(cx.vgpr(data));
            let cmp = (atomic == Atomic::CmpSwap).then(|| cx.get(cx.vgpr(data + 1)));
            let (page, a) = cx.dword_pages(address, 1).remove(0);
            let e = enable(cx, 0);
            let old = cx.through_write_view(&page, a, e, |cx, view, at| {
                let undef = cx.b.module.undef(cx.t.i32);
                Some(match (atomic, cmp) {
                    (Atomic::Bin(code, negate), _) => {
                        let value = if negate {
                            let zero = cx.i32(0);
                            cx.b.bin(BinOp::Sub, zero, src)
                        } else {
                            src
                        };
                        let code = cx.i32(code);
                        let params = [&[cx.t.handle][..], &[cx.t.i32; 5]].concat();
                        cx.op_call("dx.op.atomicBinOp.i32", 78, cx.t.i32, &params, NU, &[view, code, at, undef, undef, value])
                    }
                    (Atomic::Float { max }, _) => {
                        let zero = cx.i32(0);
                        let neg = cx.b.cmp(Pred::ISlt, src, zero);
                        let k = cx.i32(0x7FFF_FFFF);
                        let magnitude = cx.b.bin(BinOp::And, src, k);
                        let inf = cx.i32(0x7F80_0000);
                        let nan = cx.b.cmp(Pred::IUgt, magnitude, inf);
                        let keep = cx.i32(if max { i64::from(i32::MIN) } else { i64::from(i32::MAX) });
                        let signed = cx.b.select(nan, keep, src);
                        let t = cx.b.module.i1(true);
                        let not_nan = cx.b.bin(BinOp::Xor, nan, t);
                        let unsigned = cx.b.bin(BinOp::And, neg, not_nan);
                        let not_unsigned = cx.b.bin(BinOp::Xor, unsigned, t);
                        let params = [&[cx.t.handle][..], &[cx.t.i32; 5]].concat();
                        let atomic = |cx: &mut Ctx<'_, '_>, ok, code: i64, value| {
                            cx.guarded(ok, |cx| {
                                let code = cx.i32(code);
                                Some(cx.op_call("dx.op.atomicBinOp.i32", 78, cx.t.i32, &params, NU, &[view, code, at, undef, undef, value]))
                            })
                        };
                        let both = |cx: &mut Ctx<'_, '_>, ok: Value| {
                            let first = cx.b.bin(BinOp::And, ok, not_unsigned);
                            let second = cx.b.bin(BinOp::And, ok, unsigned);
                            let a = atomic(cx, first, if max { 5 } else { 4 }, signed);
                            let b = atomic(cx, second, if max { 6 } else { 7 }, src);
                            let (a, b) = (a.expect("an atomic gives the value before it"), b.expect("an atomic gives the value before it"));
                            cx.b.bin(BinOp::Or, a, b)
                        };
                        let old = both(cx, t);
                        let old_magnitude = cx.b.bin(BinOp::And, old, k);
                        let old_nan = cx.b.cmp(Pred::IUgt, old_magnitude, inf);
                        let kept_signed = cx.b.cmp(if max { Pred::ISge } else { Pred::ISle }, old, signed);
                        let kept_unsigned = cx.b.cmp(if max { Pred::IUle } else { Pred::IUge }, old, src);
                        let kept = cx.b.select(unsigned, kept_unsigned, kept_signed);
                        let repair = cx.b.bin(BinOp::And, old_nan, not_nan);
                        let repair = cx.b.bin(BinOp::And, repair, kept);
                        let swapped = cx.guarded(repair, |cx| {
                            let params = [&[cx.t.handle][..], &[cx.t.i32; 5]].concat();
                            Some(cx.op_call(
                                "dx.op.atomicCompareExchange.i32",
                                79,
                                cx.t.i32,
                                &params,
                                NU,
                                &[view, at, undef, undef, old, src],
                            ))
                        });
                        let swapped = swapped.expect("a compare-swap gives the value before it");
                        let lost = cx.b.cmp(Pred::INe, swapped, old);
                        let retry = cx.b.bin(BinOp::And, repair, lost);
                        let before = both(cx, retry);
                        cx.b.select(retry, before, old)
                    }
                    (Atomic::CmpSwap, cmp) => {
                        let cmp = cmp.expect("a compare-swap reads its compare value");
                        let params = [&[cx.t.handle][..], &[cx.t.i32; 5]].concat();
                        cx.op_call("dx.op.atomicCompareExchange.i32", 79, cx.t.i32, &params, NU, &[view, at, undef, undef, cmp, src])
                    }
                })
            });
            if glc {
                cx.vdst(vdst, old.expect("an atomic gives the value before it"));
            }
        }
    }
}
