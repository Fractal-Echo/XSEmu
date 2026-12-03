//! Images (MIMG), heap-indexed (`crate::binding`): an image's T# is traced to the scalar load that read it from a table
//! or heap root parameter ([`super::descriptors`]), and the image is reached as `ResourceDescriptorHeap[r]`, `r` read
//! from the resource remap once per wave (`WaveReadLaneFirst`: its index comes from SGPRs, so it is the same in every
//! lane), plus `uav_offset` for the write view. A T# traced anywhere else is refused by name: an image has no
//! memory-addressed form.
//!
//! `image_load` and `image_load_mip` read the read view and `image_store` writes the write view, of 1D, 2D, 3D and 1D
//! and 2D array images; the T#'s DST_SEL is the read view's mapping. A load from an image the program also stores to
//! reads the write view instead (a typed UAV load, so the program needs the host's additional typed UAV load formats),
//! its channels picked by DST_SEL in the shader, since a write view has no mapping; where a load's descriptor can't be
//! told apart from a store's as the program is translated, it is as the program runs ([`bind`]). A view's component type has to match
//! its format's, which is only known when the shader runs, so each access branches on the T#'s number format (in the
//! SGPRs the load filled): UINT and SINT formats go through an integer view, every other format through a float one. A
//! load gives the channels `dmask` picks, in order, to `v[vdata]` on. Refused by name: `image_load_mip` from an image
//! the program also stores to or may (a write view is one mip), a load beside a store through a T# at an SGPR offset,
//! cube and multisampled images, TFE and LWE, D16 and A16, and stores of fewer than four channels.

use std::collections::HashMap;

use super::descriptors::{Origin, trace};
use super::formats::{SINT, UINT, element};
use super::{Ctx, NU, RO, Refusal, Result, Slot, Type, Value};
use crate::binding::{MAX_TABLES, RESOURCE_STRIDE};
use crate::container::NativeProgram;
use crate::container::native::RootType;
use crate::dxil::entry::shape;
use crate::dxil::{BinOp, Const, Pred};
use crate::ir::Program;
use crate::ir::effects::address_count;
use crate::isa::{Fields, Mimg, Op};

/// Where an image instruction's T# is: root slot `k`, `offset` bytes in, plus the SGPR offset of the load at `load`
/// (block and index) when it has one; and which of the image's views it goes through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Bound {
    pub k: u32,
    offset: i64,
    load: Option<(usize, usize)>,
    pub view: View,
}

/// The view an image instruction goes through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum View {
    Read,
    /// A store, or a load from the same descriptor as a store.
    Write,
    /// The write view when the T#'s console slot is one of these stores' (root slot and byte offset) as the program
    /// runs, else the read view.
    WriteIfStoredAt(Vec<(u32, i64)>),
}

/// DXIL's component types for a view's properties.
const F32: u32 = 9;
const I32: u32 = 4;
const U32: u32 = 5;

/// The operations this module takes.
fn taken(op: Op) -> bool {
    matches!(op.name(), "image_load" | "image_load_mip" | "image_store")
}

/// The T# of every image instruction this module takes, by block and index; refuses one that isn't heap-indexed. A
/// load goes through the write view when a store reads its T# from the same constant offset of the same root slot,
/// and through the read view when every store's is a different constant offset of that root slot. Otherwise (another
/// root slot, which may reach the same heap, or an SGPR offset) the two are told apart as the program runs, by console
/// slot: the same slot is the same descriptor. Two descriptors of one image that a dispatch reads and writes are a
/// hazard D3D12 forbids, so a different slot reads the read view. A store at an SGPR offset can't be compared from a
/// load, so a load beside one is refused by name, as is a mip load that may read the write view (it is one mip).
pub(super) fn bind(program: &Program, native: &NativeProgram) -> Result<HashMap<(usize, usize), Bound>> {
    let mut found = Vec::new();
    for (b, block) in program.blocks.iter().enumerate() {
        for (i, inst) in block.insts.iter().enumerate() {
            let Fields::Mimg(m) = &inst.fields else { continue };
            if !taken(inst.op) {
                continue;
            }
            let dwords = if m.r128 { 4 } else { 8 };
            let Origin::Indexed { param, root, load, offset, soffset, .. } = trace(program, native, b as u32, i, m.srsrc, dwords) else {
                return Err(Refusal::Form(inst.op, "a T# not read from a table or a resource heap"));
            };
            if root == RootType::SamplerHeap {
                return Err(Refusal::Form(inst.op, "a T# read from a sampler heap"));
            }
            let k = u32::from(native.layout[param].slot);
            if k as usize >= MAX_TABLES {
                return Err(Refusal::Form(inst.op, "a T# from a root slot past the bindings' tables"));
            }
            if soffset.is_none() && (offset < 0 || offset % i64::from(RESOURCE_STRIDE) != 0) {
                return Err(Refusal::Form(inst.op, "a T# between heap slots"));
            }
            let load = soffset.map(|_| (load.0 as usize, load.1));
            let view = if inst.op == Op::ImageStore { View::Write } else { View::Read };
            found.push(((b, i), inst.op, Bound { k, offset, load, view }));
        }
    }
    let stores: Vec<Bound> = found.iter().filter(|(_, op, _)| *op == Op::ImageStore).map(|(_, _, b)| b.clone()).collect();
    for (_, op, at) in &mut found {
        if *op == Op::ImageStore {
            continue;
        }
        let constant = |s: &Bound| s.k == at.k && s.load.is_none() && at.load.is_none();
        let maybe: Vec<&Bound> = stores.iter().filter(|s| !constant(s) || s.offset == at.offset).collect();
        at.view = if maybe.iter().any(|s| constant(s)) {
            View::Write
        } else if maybe.is_empty() {
            View::Read
        } else if maybe.iter().any(|s| s.load.is_some()) {
            return Err(Refusal::Form(*op, "a load beside a store through a T# at an SGPR offset"));
        } else {
            View::WriteIfStoredAt(maybe.iter().map(|s| (s.k, s.offset)).collect())
        };
        match at.view {
            View::Write if *op == Op::ImageLoadMip => {
                return Err(Refusal::Form(*op, "a mip load from an image the program also stores to"));
            }
            View::WriteIfStoredAt(_) if *op == Op::ImageLoadMip => {
                return Err(Refusal::Form(*op, "a mip load from an image a store may reach through another descriptor"));
            }
            _ => {}
        }
    }
    Ok(found.into_iter().map(|(at, _, b)| (at, b)).collect())
}

/// An image instruction, for the console lane being written.
pub(super) fn lower(cx: &mut Ctx<'_, '_>, op: Op, m: &Mimg) -> Result<()> {
    if !taken(op) {
        return Err(Refusal::Op(op));
    }
    if m.tfe || m.lwe || m.d16 || m.a16 {
        return Err(Refusal::Form(op, "TFE, LWE, D16 or A16"));
    }
    let (kind, coords) = match m.dim {
        0 => (shape::TEXTURE_1D, 1),
        1 => (shape::TEXTURE_2D, 2),
        2 => (shape::TEXTURE_3D, 3),
        4 => (shape::TEXTURE_1D_ARRAY, 2),
        5 => (shape::TEXTURE_2D_ARRAY, 3),
        _ => return Err(Refusal::Form(op, "a cube or multisampled image")),
    };
    let store = op.name() == "image_store";
    if store && m.dmask != 0xF {
        return Err(Refusal::Form(op, "a store of fewer than four channels"));
    }
    let n = address_count(op, m.dim, false);
    let regs: Vec<u32> = match m.nsa {
        true => m.vaddr.iter().take(usize::from(n)).map(|&r| r.into()).collect(),
        false => (0..u32::from(n)).map(|i| u32::from(m.vaddr[0]) + i).collect(),
    };
    let channels = if store { 4 } else { m.dmask.count_ones() };
    if regs.len() < usize::from(n) || regs.iter().any(|&r| r > 255) || u32::from(m.vdata) + channels > 256 {
        return Err(Refusal::Form(op, "VGPRs past v255"));
    }
    let bound = cx.images.get(&(cx.cur, cx.index)).cloned().ok_or(Refusal::Form(op, "a T# not read from a table or a resource heap"))?;
    let mut offset = cx.i32(bound.offset);
    if let Some(load) = bound.load {
        let s = cx.soffsets[&load];
        offset = cx.b.bin(BinOp::Add, offset, s);
    }
    let shift = RESOURCE_STRIDE.trailing_zeros();
    let k = cx.i32(shift.into());
    let slot = cx.b.bin(BinOp::LShr, offset, k);
    let read = cx.resource_index(bound.k, slot, false);
    let write = (bound.view != View::Read).then(|| cx.write_view(read));
    let address: Vec<Value> = regs.iter().map(|&r| cx.get(cx.vgpr(r as u8))).collect();
    let undef = cx.b.module.undef(cx.t.i32);
    let mip = if op == Op::ImageLoadMip { address[coords] } else { cx.i32(0) };
    let at: [Value; 3] = std::array::from_fn(|c| if c < coords { address[c] } else { undef });
    let mut class = number_class(cx, m.srsrc);
    let word3 = (!store && bound.view != View::Read).then(|| cx.get(Slot::from(m.srsrc) + 3));
    let views: &[bool] = match &bound.view {
        View::Read => &[false],
        View::Write => &[true],
        View::WriteIfStoredAt(stores) => {
            let mine = cx.console_slot(bound.k, slot);
            let mut hit = None;
            for &(k, offset) in stores {
                let theirs = cx.i32(offset >> shift);
                let theirs = cx.console_slot(k, theirs);
                let same = cx.b.cmp(Pred::IEq, mine, theirs);
                hit = Some(hit.map_or(same, |h| cx.b.bin(BinOp::Or, h, same)));
            }
            let (three, zero) = (cx.i32(3), cx.i32(0));
            let add = cx.b.select(hit.expect("a store to compare with"), three, zero);
            class = cx.b.bin(BinOp::Add, class, add);
            &[false, true]
        }
    };
    let data: Vec<Value> = if store { (0..4).map(|c| cx.get(cx.vgpr(m.vdata + c))).collect() } else { Vec::new() };
    let active = cx.active();

    let join = cx.b.new_block();
    if store {
        let body = cx.b.new_block();
        cx.b.cond_br(active, body, join);
        cx.b.at(body);
    }
    let kinds: Vec<(bool, u32)> = views.iter().flat_map(|&w| [F32, U32, I32].map(|ty| (w, ty))).collect();
    let blocks: Vec<_> = kinds.iter().map(|_| cx.b.new_block()).collect();
    let cases = (1..blocks.len()).map(|c| (cx.b.module.constant(Const::Int(cx.t.i32, c as i64)), blocks[c])).collect();
    cx.b.switch(class, blocks[0], cases);
    let mut results = Vec::new();
    for (&block, &(written, ty)) in blocks.iter().zip(&kinds) {
        cx.b.at(block);
        let float = ty == F32;
        let (value_ty, suffix) = if float { (cx.t.f32, "f32") } else { (cx.t.i32, "i32") };
        let index = if written { write.expect("a write view's index") } else { read };
        let mip = if written { undef } else { mip };
        let view = cx.heap_view(index, kind, written, ty | 4 << 8, false);
        if store {
            let values: Vec<Value> = data.iter().map(|&d| if float { cx.bitcast(d, value_ty) } else { d }).collect();
            let mask = cx.b.module.i8(0xF);
            let params = [&[cx.t.handle][..], &[cx.t.i32; 3], &[value_ty; 4], &[cx.t.i8]].concat();
            let args = [&[view][..], &at, &values, &[mask]].concat();
            cx.op_call(&format!("dx.op.textureStore.{suffix}"), 67, cx.t.void, &params, NU, &args);
        } else {
            let fields = vec![value_ty, value_ty, value_ty, value_ty, cx.t.i32];
            let ret = cx.b.module.ty(Type::Struct(Some(format!("dx.types.ResRet.{suffix}")), fields));
            let params = [&[cx.t.handle][..], &[cx.t.i32; 7]].concat();
            let args = [&[view, mip][..], &at, &[undef; 3]].concat();
            let r = cx.op_call(&format!("dx.op.textureLoad.{suffix}"), 66, ret, &params, RO, &args);
            let channels: Vec<Value> = (0..4)
                .map(|c| {
                    let v = cx.b.extract_value(r, c);
                    if float { cx.bitcast(v, cx.t.i32) } else { v }
                })
                .collect();
            let channels = match word3.filter(|_| written) {
                Some(word3) => (0..4).map(|c| select(cx, word3, c, &channels, float)).collect(),
                None => channels,
            };
            results.push((channels, cx.b.current()));
        }
        cx.b.br(join);
    }
    cx.b.at(join);
    let picked: Vec<Value> = (0..4)
        .filter(|c| !store && m.dmask & (1 << c) != 0)
        .map(|c| cx.b.phi(cx.t.i32, results.iter().map(|(r, b)| (r[c], *b)).collect()))
        .collect();
    for (n, v) in picked.into_iter().enumerate() {
        cx.vdst(m.vdata + n as u8, v);
    }
    Ok(())
}

/// Channel `c` of a write view's load as the T#'s DST_SEL (in `word3`) picks it from the view's `channels`: 0, 1 (1.0
/// for a float view), or one of them. A read view's mapping does this for the other loads.
fn select(cx: &mut Ctx<'_, '_>, word3: Value, c: u32, channels: &[Value], float: bool) -> Value {
    let k = cx.i32((3 * c).into());
    let sel = cx.b.bin(BinOp::LShr, word3, k);
    let k = cx.i32(7);
    let sel = cx.b.bin(BinOp::And, sel, k);
    let one = cx.i32(if float { 0x3F80_0000 } else { 1 });
    let zero = cx.i32(0);
    let k = cx.i32(1);
    let is_one = cx.b.cmp(Pred::IEq, sel, k);
    let mut out = cx.b.select(is_one, one, zero);
    for (n, &v) in channels.iter().enumerate() {
        let k = cx.i32(4 + n as i64);
        let is = cx.b.cmp(Pred::IEq, sel, k);
        out = cx.b.select(is, v, out);
    }
    out
}

/// The image-only formats (past the buffer formats) that read as integers: 142, `X24_G8_UINT`, a depth-stencil
/// format's stencil plane, the only one the gpu crate makes views of.
const IMAGE_UINT: [u32; 1] = [142];

/// The view a T# in SGPRs from `srsrc` is read through, by its format's number format: 0 float, 1 UINT, 2 SINT. The
/// buffer formats (1-77) have theirs; an image-only one is UINT if it's in [`IMAGE_UINT`] and float otherwise.
fn number_class(cx: &mut Ctx<'_, '_>, srsrc: u8) -> Value {
    let word1 = cx.get(Slot::from(srsrc) + 1);
    let k = cx.i32(20);
    let format = cx.b.bin(BinOp::LShr, word1, k);
    let k = cx.i32(0x1FF);
    let format = cx.b.bin(BinOp::And, format, k);
    let nf = element(cx, format).nf;
    let (u, s) = (cx.i32(UINT.into()), cx.i32(SINT.into()));
    let (is_u, is_s) = (cx.b.cmp(Pred::IEq, nf, u), cx.b.cmp(Pred::IEq, nf, s));
    let is_u = IMAGE_UINT.iter().fold(is_u, |acc, &f| {
        let f = cx.i32(f.into());
        let is = cx.b.cmp(Pred::IEq, format, f);
        cx.b.bin(BinOp::Or, acc, is)
    });
    let (one, two, zero) = (cx.i32(1), cx.i32(2), cx.i32(0));
    let class = cx.b.select(is_s, two, zero);
    cx.b.select(is_u, one, class)
}
