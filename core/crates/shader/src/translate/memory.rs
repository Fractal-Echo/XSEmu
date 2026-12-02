//! Title memory, memory-addressed (`crate::binding`): a 64-bit title GPU address is looked up in the two-level
//! directory, and the bytes are read from the raw view its page names. The directory's own views are bounds-checked
//! (an out-of-range read of them gives 0), so only the read of title memory itself, which indexes the heap with the
//! page's view, waits behind a branch on the page being mapped. A page with a write view is read through it, never its
//! read view: the dispatch may write it, so it stays in UNORDERED_ACCESS, where a read through an SRV is invalid.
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

use super::{Ctx, RN, RO, Refusal, Result, Slot, Type, Value};
use crate::binding::{self, Bindings, directory};
use crate::dxil::entry::shape;
use crate::dxil::{BinOp, CastOp, Const, Pred, TypeId};
use crate::isa::{Buf, Fields, Flat, Op, Smem};

/// The directory's views and `b1`, made in the prologue of a program that reads title memory.
#[derive(Clone, Copy)]
pub(super) struct Memory {
    top: Value,
    blocks: Value,
}

/// A page's entry: whether it is mapped, its raw read and write views and where the page starts in them.
struct Page {
    mapped: Value,
    srv: Value,
    uav: Value,
    offset: Value,
}

/// Whether a program reaches title memory, so its prologue binds `b1` and the directory.
pub(super) fn uses_memory(program: &crate::ir::Program) -> bool {
    program
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(|i| matches!(i.fields, Fields::Smem(_) | Fields::Buf(_) | Fields::Flat(_)) && dwords(i.op).is_some())
}

/// The dwords an operation loads, for the loads this module takes.
fn dwords(op: Op) -> Option<u32> {
    let name = op.name();
    let rest =
        ["s_load_dword", "s_buffer_load_dword", "buffer_load_dword", "global_load_dword"].iter().find_map(|p| name.strip_prefix(p))?;
    match rest {
        "" => Some(1),
        _ => rest.strip_prefix('x')?.parse().ok(),
    }
}

impl Ctx<'_, '_> {
    fn ret_ty(&mut self) -> TypeId {
        self.b.module.ty(Type::Struct(Some("dx.types.ResRet.i32".into()), vec![self.t.i32, self.t.i32, self.t.i32, self.t.i32, self.t.i32]))
    }

    /// A view of `ResourceDescriptorHeap[index]` with the given resource properties.
    pub(super) fn heap_view(&mut self, index: Value, kind: u8, uav: bool, stride: u32, non_uniform: bool) -> Value {
        let (f, nu) = (self.b.module.i1(false), self.b.module.i1(non_uniform));
        let h = self.op_call("dx.op.createHandleFromHeap", 218, self.t.handle, &[self.t.i32, self.t.i1, self.t.i1], RN, &[index, f, nu]);
        let m = &mut *self.b.module;
        let props_ty = m.ty(Type::Struct(Some("dx.types.ResourceProperties".into()), vec![self.t.i32, self.t.i32]));
        let word0 = i64::from(kind) | if uav { 1 << 12 } else { 0 };
        let w0 = m.constant(Const::Int(self.t.i32, word0));
        let w1 = m.constant(Const::Int(self.t.i32, stride.into()));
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
        self.memory = Some(Memory { top, blocks });
    }

    /// The directory entry of the page holding `address` (i64).
    fn page(&mut self, address: Value) -> Page {
        let Memory { top, blocks } = self.memory.expect("the prologue binds the directory of a program that reads memory");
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
        Page { mapped, srv, uav, offset }
    }

    /// The dword at `address` (i64, dword-aligned) of title memory in `page`, or 0 where `read` is false or the page
    /// is unmapped.
    fn read_dword(&mut self, page: &Page, address: Value, read: Value, non_uniform: bool) -> Value {
        let ok = self.b.bin(BinOp::And, read, page.mapped);
        let (then, join) = (self.b.new_block(), self.b.new_block());
        let from = self.b.current();
        self.b.cond_br(ok, then, join);
        self.b.at(then);
        let low = self.b.cast(CastOp::Trunc, address, self.t.i32);
        let m = self.i32((directory::PAGE_BYTES - 1) as i64);
        let low = self.b.bin(BinOp::And, low, m);
        let at = self.b.bin(BinOp::Add, page.offset, low);
        let none = self.i32(i64::from(directory::NONE));
        let writable = self.b.cmp(Pred::INe, page.uav, none);
        let (via_uav, via_srv, read) = (self.b.new_block(), self.b.new_block(), self.b.new_block());
        self.b.cond_br(writable, via_uav, via_srv);
        let mut values = Vec::new();
        for (block, index, uav) in [(via_uav, page.uav, true), (via_srv, page.srv, false)] {
            self.b.at(block);
            let view = self.heap_view(index, shape::RAW_BUFFER, uav, 0, non_uniform);
            let v = self.raw_load(view, at, None, 1);
            values.push((self.b.extract_value(v, 0), self.b.current()));
            self.b.br(read);
        }
        self.b.at(read);
        let v = self.b.phi(self.t.i32, values);
        let end = self.b.current();
        self.b.br(join);
        self.b.at(join);
        let zero = self.i32(0);
        self.b.phi(self.t.i32, vec![(v, end), (zero, from)])
    }

    /// `n` dwords from `address` (i64) on, dword `i` read where `read(i)` holds (an i1). The dwords span at most two
    /// pages: the first dword's and the last's.
    fn read_dwords(&mut self, address: Value, n: u32, non_uniform: bool, mut read: impl FnMut(&mut Self, u32) -> Value) -> Vec<Value> {
        let m = self.i64(!3);
        let address = self.b.bin(BinOp::And, address, m);
        let first = self.page(address);
        let last = if n > 1 {
            let k = self.i64(i64::from(4 * (n - 1)));
            let a = self.b.bin(BinOp::Add, address, k);
            Some((self.page(a), a))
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
                    Some((last, _)) if i > 0 => {
                        let shift = self.i64(directory::PAGE_SHIFT.into());
                        let p = self.b.bin(BinOp::LShr, a, shift);
                        let same = self.b.cmp(Pred::IEq, p, first_page);
                        Page {
                            mapped: self.b.select(same, first.mapped, last.mapped),
                            srv: self.b.select(same, first.srv, last.srv),
                            uav: self.b.select(same, first.uav, last.uav),
                            offset: self.b.select(same, first.offset, last.offset),
                        }
                    }
                    _ => Page { mapped: first.mapped, srv: first.srv, uav: first.uav, offset: first.offset },
                };
                let r = read(self, i);
                self.read_dword(&page, a, r, non_uniform)
            })
            .collect()
    }
}

/// A scalar memory instruction.
pub(super) fn smem(cx: &mut Ctx<'_, '_>, op: Op, s: &Smem) -> Result<()> {
    if matches!(op, Op::SDcacheInv | Op::SGl1Inv | Op::SDcacheWb | Op::SDcacheDiscard) {
        return Ok(());
    }
    let n = dwords(op).ok_or(Refusal::Op(op))?;
    let base = Slot::from(s.sbase);
    let soffset = match s.soffset {
        Some(o) => cx.src(o)?,
        None => cx.i32(0),
    };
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

/// Refuses an instruction whose `count` VGPRs from `first` on run past v255.
fn vgprs(op: Op, first: u8, count: u32) -> Result<()> {
    if u32::from(first) + count > 256 { Err(Refusal::Form(op, "VGPRs past v255")) } else { Ok(()) }
}

/// A MUBUF instruction: dword loads, and the cache invalidations, which have nothing to do on the host.
pub(super) fn buffer(cx: &mut Ctx<'_, '_>, op: Op, b: &Buf) -> Result<()> {
    if matches!(op, Op::BufferGl0Inv | Op::BufferGl1Inv) {
        return Ok(());
    }
    let n = dwords(op).ok_or(Refusal::Op(op))?;
    if b.lds || b.tfe {
        return Err(Refusal::Form(op, "the data to LDS or TFE"));
    }
    vgprs(op, b.vaddr, u32::from(b.idxen) + u32::from(b.offen))?;
    vgprs(op, b.vdata, n)?;
    let i64_ty = cx.i64_ty();
    let w: Vec<Value> = (0..4).map(|i| cx.get(Slot::from(b.srsrc) + i)).collect();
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
    let zero = cx.i32(0);
    let index = if b.idxen { cx.get(cx.vgpr(b.vaddr)) } else { zero };
    let voffset = if b.offen { cx.get(cx.vgpr(b.vaddr + u8::from(b.idxen))) } else { zero };
    let soffset = cx.src(b.soffset)?;
    let imm = cx.i32(b.offset.into());
    let offset = cx.b.bin(BinOp::Add, voffset, imm);
    let offset = cx.zext(offset, i64_ty);
    let (wide_stride, wide_index) = (cx.zext(stride, i64_ty), cx.zext(index, i64_ty));
    let strided = cx.b.bin(BinOp::Mul, wide_stride, wide_index);
    let at = cx.b.bin(BinOp::Add, strided, offset);
    let soffset = cx.zext(soffset, i64_ty);
    let address = cx.b.bin(BinOp::Add, base, soffset);
    let address = cx.b.bin(BinOp::Add, address, at);
    let raw_at = cx.b.bin(BinOp::Add, offset, soffset);
    let records = cx.zext(w[2], i64_ty);
    let index_in = cx.b.cmp(Pred::IUlt, wide_index, records);
    let none = cx.i64(0);
    let has_records = cx.b.cmp(Pred::INe, records, none);
    let active = cx.active();
    let values = cx.read_dwords(address, n, true, |cx, i| {
        let k = cx.i64(i64::from(4 * (i + 1)));
        let end = cx.b.bin(BinOp::Add, offset, k);
        let in_stride = cx.b.cmp(Pred::IUle, end, wide_stride);
        let structured_offset = cx.b.bin(BinOp::And, index_in, in_stride);
        let end = cx.b.bin(BinOp::Add, raw_at, k);
        let raw = cx.b.cmp(Pred::IUle, end, records);
        let modes = [structured_offset, index_in, has_records, raw];
        let mut ok = raw;
        for (mode, v) in modes.into_iter().enumerate().take(3) {
            let m = cx.i32(mode as i64);
            let is = cx.b.cmp(Pred::IEq, oob, m);
            ok = cx.b.select(is, v, ok);
        }
        cx.b.bin(BinOp::And, ok, active)
    });
    for (i, v) in values.into_iter().enumerate() {
        cx.vdst(b.vdata + i as u8, v);
    }
    Ok(())
}

/// A GLOBAL instruction: dword loads from a 64-bit address, unchecked but for the directory.
pub(super) fn global(cx: &mut Ctx<'_, '_>, op: Op, f: &Flat) -> Result<()> {
    let n = dwords(op).ok_or(Refusal::Op(op))?;
    if f.lds {
        return Err(Refusal::Form(op, "the data to LDS"));
    }
    vgprs(op, f.addr, if f.saddr.is_some() { 1 } else { 2 })?;
    vgprs(op, f.vdst, n)?;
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
    let values = cx.read_dwords(address, n, true, |_, _| active);
    for (i, v) in values.into_iter().enumerate() {
        cx.vdst(f.vdst + i as u8, v);
    }
    Ok(())
}
