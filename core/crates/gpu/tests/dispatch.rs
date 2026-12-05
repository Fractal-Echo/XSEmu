//! The dispatch runner end to end on WARP: a shader from our own DXIL emitter, signed by `dxil.dll`, run with user
//! data and read back. Without WARP at shader model 6.6 with 32-lane waves, or without `dxil.dll`, it prints SKIPPED,
//! unless `XSEMU_REQUIRE_WARP` is set (CI sets it). One shader reads and writes title memory through the binding
//! contract's directory, another through the resource remap of a console heap larger than the host's.
#![cfg(windows)]

use xsemu_gpu::dispatch::{Bound, MEMORY_VIEW, NULL_VIEW, TitleMemory};
use xsemu_shader::dxil::entry::shape;
use xsemu_shader::dxil::{Attr, BinOp, CastOp, Class, Const, Entry, Kind, Module, Pred, Resource, Type, Value, container};

const THREADS: u32 = 64;
const GROUPS: u32 = 2;

/// `[WaveSize(32)] [numthreads(64, 1, 1)]`, shader model 6.6: with `k` the first dword of `b0`, stores `tid * 3 + k`
/// at dword `tid` of the raw buffer `u0, space 100`, and the lane index at dword `128 + tid`.
fn shader(threads: u32) -> Vec<u8> {
    let mut m = Module::new();
    let void = m.void();
    let i32_ty = m.int(32);
    let i8_ty = m.int(8);
    let i1_ty = m.int(1);
    let i8p = m.pointer(i8_ty, 0);
    let handle = m.ty(Type::Struct(Some("dx.types.Handle".into()), vec![i8p]));
    let bind_ty = m.ty(Type::Struct(Some("dx.types.ResBind".into()), vec![i32_ty, i32_ty, i32_ty, i8_ty]));
    let props_ty = m.ty(Type::Struct(Some("dx.types.ResourceProperties".into()), vec![i32_ty, i32_ty]));
    let cbuf_ret = m.ty(Type::Struct(Some("dx.types.CBufRet.i32".into()), vec![i32_ty; 4]));
    let rn = [Attr::NoUnwind, Attr::ReadNone];
    let ro = [Attr::NoUnwind, Attr::ReadOnly];
    let from_binding = m.declare("dx.op.createHandleFromBinding", handle, &[i32_ty, bind_ty, i32_ty, i1_ty], &rn);
    let annotate = m.declare("dx.op.annotateHandle", handle, &[i32_ty, handle, props_ty], &rn);
    let thread_id = m.declare("dx.op.threadId.i32", i32_ty, &[i32_ty, i32_ty], &rn);
    let lane = m.declare("dx.op.waveGetLaneIndex", i32_ty, &[i32_ty], &ro);
    let cbuffer = m.declare("dx.op.cbufferLoadLegacy.i32", cbuf_ret, &[i32_ty, handle, i32_ty], &ro);
    let store_params = [&[i32_ty, handle][..], &[i32_ty; 6], &[i8_ty, i32_ty]].concat();
    let store = m.declare("dx.op.rawBufferStore.i32", void, &store_params, &[Attr::NoUnwind]);
    let handle_of = |m: &mut Module, class: Class, space: i64, props: [i64; 2]| {
        let int = |m: &mut Module, ty, v| m.constant(Const::Int(ty, v));
        let bind = vec![int(m, i32_ty, 0), int(m, i32_ty, 0), int(m, i32_ty, space), int(m, i8_ty, class as i64)];
        let bind = Value::Const(m.constant(Const::Aggregate(bind_ty, bind)));
        let props = vec![int(m, i32_ty, props[0]), int(m, i32_ty, props[1])];
        (bind, Value::Const(m.constant(Const::Aggregate(props_ty, props))))
    };
    let cb_binding = handle_of(&mut m, Class::Cbv, 0, [shape::CBUFFER.into(), 16]);
    let uav_binding = handle_of(&mut m, Class::Uav, 100, [0x1000 | i64::from(shape::RAW_BUFFER), 0]);
    let mut b = m.define("main", void, &[], &[]);
    let make = |b: &mut xsemu_shader::dxil::Builder<'_>, (bind, props): (Value, Value)| {
        let args = vec![b.module.i32(217), bind, b.module.i32(0), b.module.i1(false)];
        let h = b.call(from_binding, args);
        let args = vec![b.module.i32(216), h, props];
        b.call(annotate, args)
    };
    let cb = make(&mut b, cb_binding);
    let uav = make(&mut b, uav_binding);
    let args = vec![b.module.i32(93), b.module.i32(0)];
    let tid = b.call(thread_id, args);
    let args = vec![b.module.i32(111)];
    let lane_index = b.call(lane, args);
    let args = vec![b.module.i32(59), cb, b.module.i32(0)];
    let row = b.call(cbuffer, args);
    let k = b.extract_value(row, 0);
    let three = b.module.i32(3);
    let v = b.bin(BinOp::Mul, tid, three);
    let v = b.bin(BinOp::Add, v, k);
    let four = b.module.i32(4);
    let at = b.bin(BinOp::Mul, tid, four);
    let undef = b.module.undef(i32_ty);
    let args = vec![b.module.i32(140), uav, at, undef, v, undef, undef, undef, b.module.i8(1), b.module.i32(4)];
    b.call(store, args);
    let lanes_at = b.module.i32(i64::from(threads * GROUPS * 4));
    let at = b.bin(BinOp::Add, at, lanes_at);
    let args = vec![b.module.i32(140), uav, at, undef, lane_index, undef, undef, undef, b.module.i8(1), b.module.i32(4)];
    b.call(store, args);
    b.ret(None);
    let main = b.finish();
    let mut e = Entry::new(Kind::Compute, 6);
    e.threads = [threads, 1, 1];
    e.wave_size = Some(32);
    e.flags = 0x10 | 1 << 19;
    e.features = 0x4000;
    let mut cbv = Resource::new(Class::Cbv, shape::CBUFFER, 0, 0, 1);
    cbv.size = 16;
    e.resources = vec![Resource::new(Class::Uav, shape::RAW_BUFFER, 100, 0, 1), cbv];
    e.metadata(&mut m, main);
    container::build(&m, &e)
}

#[test]
fn dispatch_on_warp() {
    let warp = match xsemu_gpu::dispatch::warp() {
        Ok(warp) => warp,
        Err(e) if std::env::var_os("XSEMU_REQUIRE_WARP").is_none() => {
            eprintln!("SKIPPED: {e}");
            return;
        }
        Err(e) => panic!("XSEMU_REQUIRE_WARP is set: {e}"),
    };
    eprintln!("dispatch runner: {:?}", warp.caps);
    let n = (THREADS * GROUPS) as usize;
    let out = xsemu_gpu::dispatch::run_compute(&shader(THREADS), &[1], n * 2 * 4, [GROUPS, 1, 1]).unwrap();
    let expected: Vec<u32> = (0..n as u32).map(|t| t * 3 + 1).chain((0..n as u32).map(|t| t % 32)).collect();
    assert_eq!(out, expected);
    eprintln!("dispatch ran: {n} threads in waves of 32 on WARP");
}

/// How WARP lays a group whose size isn't a multiple of 32 into 32-lane waves: printed, for the translator's layouts.
#[test]
fn lanes_on_warp_by_group_size() {
    if xsemu_gpu::dispatch::warp().is_err() {
        eprintln!("SKIPPED");
        return;
    }
    for threads in [40, 96, 100, 128] {
        let n = (threads * GROUPS) as usize;
        let out = xsemu_gpu::dispatch::run_compute(&shader(threads), &[1], n * 2 * 4, [GROUPS, 1, 1]).unwrap();
        let lanes = &out[n..];
        let off: Vec<String> =
            (0..n).filter(|&t| lanes[t] as usize != t % threads as usize % 32).take(8).map(|t| format!("{t}:{}", lanes[t])).collect();
        eprintln!(
            "WARP lanes, groups of {threads}: {} threads off tid % 32 {off:?}",
            (0..n).filter(|&t| lanes[t] as usize != t % threads as usize % 32).count()
        );
    }
}

/// `[numthreads(64, 1, 1)]`, shader model 6.6: with `A` the first two dwords of `b0` (low, high), thread `t` follows
/// the binding contract's directory by hand for `a = A + 4t` (its top level and blocks named by `b1`), stores the dword
/// it finds there through the page's write view (memory a dispatch writes is read through it) at dword `t` of
/// `u0, space 100`, and writes `t` to `a` through the same view.
fn title_memory_shader() -> Vec<u8> {
    let mut m = Module::new();
    let void = m.void();
    let i32_ty = m.int(32);
    let i8_ty = m.int(8);
    let i1_ty = m.int(1);
    let i8p = m.pointer(i8_ty, 0);
    let handle = m.ty(Type::Struct(Some("dx.types.Handle".into()), vec![i8p]));
    let bind_ty = m.ty(Type::Struct(Some("dx.types.ResBind".into()), vec![i32_ty, i32_ty, i32_ty, i8_ty]));
    let props_ty = m.ty(Type::Struct(Some("dx.types.ResourceProperties".into()), vec![i32_ty, i32_ty]));
    let cbuf_ret = m.ty(Type::Struct(Some("dx.types.CBufRet.i32".into()), vec![i32_ty; 4]));
    let res_ret = m.ty(Type::Struct(Some("dx.types.ResRet.i32".into()), vec![i32_ty; 5]));
    let rn = [Attr::NoUnwind, Attr::ReadNone];
    let ro = [Attr::NoUnwind, Attr::ReadOnly];
    let from_binding = m.declare("dx.op.createHandleFromBinding", handle, &[i32_ty, bind_ty, i32_ty, i1_ty], &rn);
    let from_heap = m.declare("dx.op.createHandleFromHeap", handle, &[i32_ty, i32_ty, i1_ty, i1_ty], &rn);
    let annotate = m.declare("dx.op.annotateHandle", handle, &[i32_ty, handle, props_ty], &rn);
    let thread_id = m.declare("dx.op.threadId.i32", i32_ty, &[i32_ty, i32_ty], &rn);
    let cbuffer = m.declare("dx.op.cbufferLoadLegacy.i32", cbuf_ret, &[i32_ty, handle, i32_ty], &ro);
    let load = m.declare("dx.op.rawBufferLoad.i32", res_ret, &[i32_ty, handle, i32_ty, i32_ty, i8_ty, i32_ty], &ro);
    let store_params = [&[i32_ty, handle][..], &[i32_ty; 6], &[i8_ty, i32_ty]].concat();
    let store = m.declare("dx.op.rawBufferStore.i32", void, &store_params, &[Attr::NoUnwind]);
    let props = |m: &mut Module, props: [i64; 2]| {
        let props = vec![m.constant(Const::Int(i32_ty, props[0])), m.constant(Const::Int(i32_ty, props[1]))];
        Value::Const(m.constant(Const::Aggregate(props_ty, props)))
    };
    let bound = |m: &mut Module, class: Class, register: i64, space: i64| {
        let int = |m: &mut Module, ty, v| m.constant(Const::Int(ty, v));
        let bind = vec![int(m, i32_ty, register), int(m, i32_ty, register), int(m, i32_ty, space), int(m, i8_ty, class as i64)];
        Value::Const(m.constant(Const::Aggregate(bind_ty, bind)))
    };
    let cb_props = props(&mut m, [shape::CBUFFER.into(), 16]);
    let dump_props = props(&mut m, [0x1000 | i64::from(shape::RAW_BUFFER), 0]);
    let top_props = props(&mut m, [shape::STRUCTURED_BUFFER.into(), 4]);
    let block_props = props(&mut m, [shape::STRUCTURED_BUFFER.into(), 16]);
    let uav_props = dump_props;
    let b0 = bound(&mut m, Class::Cbv, 0, 0);
    let b1 = bound(&mut m, Class::Cbv, 1, 0);
    let u0 = bound(&mut m, Class::Uav, 0, 100);
    let mut b = m.define("main", void, &[], &[]);
    let binding = |b: &mut xsemu_shader::dxil::Builder<'_>, bind: Value, register: i64, props: Value| {
        let args = vec![b.module.i32(217), bind, b.module.i32(register), b.module.i1(false)];
        let h = b.call(from_binding, args);
        let args = vec![b.module.i32(216), h, props];
        b.call(annotate, args)
    };
    let heap = |b: &mut xsemu_shader::dxil::Builder<'_>, index: Value, non_uniform: bool, props: Value| {
        let args = vec![b.module.i32(218), index, b.module.i1(false), b.module.i1(non_uniform)];
        let h = b.call(from_heap, args);
        let args = vec![b.module.i32(216), h, props];
        b.call(annotate, args)
    };
    let load_x = |b: &mut xsemu_shader::dxil::Builder<'_>, h: Value, index: Value, offset: Value, mask: i64| {
        let args = vec![b.module.i32(139), h, index, offset, b.module.i8(mask), b.module.i32(4)];
        b.call(load, args)
    };
    let cb0 = binding(&mut b, b0, 0, cb_props);
    let cb1 = binding(&mut b, b1, 1, cb_props);
    let dump = binding(&mut b, u0, 0, dump_props);
    let args = vec![b.module.i32(93), b.module.i32(0)];
    let tid = b.call(thread_id, args);
    let args = vec![b.module.i32(59), cb0, b.module.i32(0)];
    let user = b.call(cbuffer, args);
    let (lo, hi) = (b.extract_value(user, 0), b.extract_value(user, 1));
    let args = vec![b.module.i32(59), cb1, b.module.i32(0)];
    let bindings = b.call(cbuffer, args);
    let (top_index, blocks_index) = (b.extract_value(bindings, 0), b.extract_value(bindings, 1));
    let four = b.module.i32(4);
    let dump_at = b.bin(BinOp::Mul, tid, four);
    let lo = b.bin(BinOp::Add, lo, dump_at);
    let wrapped = b.cmp(Pred::IUlt, lo, dump_at);
    let carry = b.cast(CastOp::ZExt, wrapped, i32_ty);
    let hi = b.bin(BinOp::Add, hi, carry);
    let sixteen = b.module.i32(16);
    let page = b.bin(BinOp::LShr, lo, sixteen);
    let mask = b.module.i32(0xFFFF);
    let in_page = b.bin(BinOp::And, lo, mask);
    let top = heap(&mut b, top_index, false, top_props);
    let zero = b.module.i32(0);
    let block = load_x(&mut b, top, hi, zero, 1);
    let block = b.extract_value(block, 0);
    let block = b.bin(BinOp::Shl, block, sixteen);
    let slot = b.bin(BinOp::Or, block, page);
    let blocks = heap(&mut b, blocks_index, false, block_props);
    let entry = load_x(&mut b, blocks, slot, zero, 0xF);
    let (uav, offset) = (b.extract_value(entry, 1), b.extract_value(entry, 2));
    let at = b.bin(BinOp::Add, offset, in_page);
    let undef = b.module.undef(i32_ty);
    let memory = heap(&mut b, uav, true, uav_props);
    let v = load_x(&mut b, memory, at, undef, 1);
    let v = b.extract_value(v, 0);
    let args = vec![b.module.i32(140), dump, dump_at, undef, v, undef, undef, undef, b.module.i8(1), b.module.i32(4)];
    b.call(store, args);
    let args = vec![b.module.i32(140), memory, at, undef, tid, undef, undef, undef, b.module.i8(1), b.module.i32(4)];
    b.call(store, args);
    b.ret(None);
    let main = b.finish();
    let mut e = Entry::new(Kind::Compute, 6);
    e.threads = [THREADS, 1, 1];
    e.flags = 0x10 | 1 << 30;
    e.features = 0x200_0000;
    let mut cbvs = [0, 1].map(|register| Resource::new(Class::Cbv, shape::CBUFFER, 0, register, 1));
    for c in &mut cbvs {
        c.size = 16;
    }
    e.resources = [vec![Resource::new(Class::Uav, shape::RAW_BUFFER, 100, 0, 1)], cbvs.to_vec()].concat();
    e.metadata(&mut m, main);
    container::build(&m, &e)
}

/// Title memory through the directory: thread `t` reads `A + 4t` and writes `t` back there, with `A` 16 bytes below
/// 8 GiB so the threads straddle a 4 GiB boundary, over two ranges that share a page and a third the shader doesn't
/// touch.
#[test]
fn title_memory_on_warp() {
    let warp = match xsemu_gpu::dispatch::warp() {
        Ok(warp) => warp,
        Err(e) if std::env::var_os("XSEMU_REQUIRE_WARP").is_none() => {
            eprintln!("SKIPPED: {e}");
            return;
        }
        Err(e) => panic!("XSEMU_REQUIRE_WARP is set: {e}"),
    };
    let a: u64 = 0x1_FFFF_FFF0;
    let dwords = |range: std::ops::Range<u32>| range.flat_map(|t| (0xC0DE_0000 | t).to_le_bytes()).collect::<Vec<u8>>();
    let (first, second, apart) = (dwords(0..32), dwords(32..THREADS), dwords(0x100..0x104));
    let memory = [
        TitleMemory { address: a, bytes: &first },
        TitleMemory { address: a + 128, bytes: &second },
        TitleMemory { address: 0x3_0000_1000, bytes: &apart },
    ];
    let user = [a as u32, (a >> 32) as u32];
    let (dump, after) = warp.run_with(&title_memory_shader(), &user, &memory, THREADS as usize * 4, [1, 1, 1]).unwrap();
    assert_eq!(dump, (0..THREADS).map(|t| 0xC0DE_0000 | t).collect::<Vec<_>>(), "each thread read its dword");
    let written = |range: std::ops::Range<u32>| range.flat_map(u32::to_le_bytes).collect::<Vec<u8>>();
    assert_eq!(after, vec![written(0..32), written(32..THREADS), apart], "each thread wrote its index");
    eprintln!("title memory ran: {THREADS} threads read and wrote across the 4 GiB boundary at {a:#x} on WARP");
}

/// `[numthreads(64, 1, 1)]`, shader model 6.6: with `s` the first dword of `b0` and `T` the resource table `tables[0]`
/// of `b1`, thread `t` reads the resource remap at `T + s` taken through `WaveReadLaneFirst` (`r_u`) and at
/// `T + s + (t & 1)` (`r_l`), stores `r_u`, `r_l` and the dword at byte `4t` of `r_l`'s write view at dwords
/// `3t..3t + 3` of `u0, space 100`, and writes `t` at byte `256 + 4t` of `r_u`'s write view.
fn remap_shader() -> Vec<u8> {
    let mut m = Module::new();
    let void = m.void();
    let i32_ty = m.int(32);
    let i8_ty = m.int(8);
    let i1_ty = m.int(1);
    let i8p = m.pointer(i8_ty, 0);
    let handle = m.ty(Type::Struct(Some("dx.types.Handle".into()), vec![i8p]));
    let bind_ty = m.ty(Type::Struct(Some("dx.types.ResBind".into()), vec![i32_ty, i32_ty, i32_ty, i8_ty]));
    let props_ty = m.ty(Type::Struct(Some("dx.types.ResourceProperties".into()), vec![i32_ty, i32_ty]));
    let cbuf_ret = m.ty(Type::Struct(Some("dx.types.CBufRet.i32".into()), vec![i32_ty; 4]));
    let res_ret = m.ty(Type::Struct(Some("dx.types.ResRet.i32".into()), vec![i32_ty; 5]));
    let rn = [Attr::NoUnwind, Attr::ReadNone];
    let ro = [Attr::NoUnwind, Attr::ReadOnly];
    let from_binding = m.declare("dx.op.createHandleFromBinding", handle, &[i32_ty, bind_ty, i32_ty, i1_ty], &rn);
    let from_heap = m.declare("dx.op.createHandleFromHeap", handle, &[i32_ty, i32_ty, i1_ty, i1_ty], &rn);
    let annotate = m.declare("dx.op.annotateHandle", handle, &[i32_ty, handle, props_ty], &rn);
    let thread_id = m.declare("dx.op.threadId.i32", i32_ty, &[i32_ty, i32_ty], &rn);
    let first = m.declare("dx.op.waveReadLaneFirst.i32", i32_ty, &[i32_ty, i32_ty], &[Attr::NoUnwind]);
    let cbuffer = m.declare("dx.op.cbufferLoadLegacy.i32", cbuf_ret, &[i32_ty, handle, i32_ty], &ro);
    let load = m.declare("dx.op.rawBufferLoad.i32", res_ret, &[i32_ty, handle, i32_ty, i32_ty, i8_ty, i32_ty], &ro);
    let store_params = [&[i32_ty, handle][..], &[i32_ty; 6], &[i8_ty, i32_ty]].concat();
    let store = m.declare("dx.op.rawBufferStore.i32", void, &store_params, &[Attr::NoUnwind]);
    let props = |m: &mut Module, props: [i64; 2]| {
        let props = vec![m.constant(Const::Int(i32_ty, props[0])), m.constant(Const::Int(i32_ty, props[1]))];
        Value::Const(m.constant(Const::Aggregate(props_ty, props)))
    };
    let bound = |m: &mut Module, class: Class, register: i64, space: i64| {
        let int = |m: &mut Module, ty, v| m.constant(Const::Int(ty, v));
        let bind = vec![int(m, i32_ty, register), int(m, i32_ty, register), int(m, i32_ty, space), int(m, i8_ty, class as i64)];
        Value::Const(m.constant(Const::Aggregate(bind_ty, bind)))
    };
    let cb_props = props(&mut m, [shape::CBUFFER.into(), 32]);
    let raw_uav = props(&mut m, [0x1000 | i64::from(shape::RAW_BUFFER), 0]);
    let remap_props = props(&mut m, [shape::STRUCTURED_BUFFER.into(), 8]);
    let b0 = bound(&mut m, Class::Cbv, 0, 0);
    let b1 = bound(&mut m, Class::Cbv, 1, 0);
    let u0 = bound(&mut m, Class::Uav, 0, 100);
    let mut b = m.define("main", void, &[], &[]);
    let binding = |b: &mut xsemu_shader::dxil::Builder<'_>, bind: Value, register: i64, props: Value| {
        let args = vec![b.module.i32(217), bind, b.module.i32(register), b.module.i1(false)];
        let h = b.call(from_binding, args);
        let args = vec![b.module.i32(216), h, props];
        b.call(annotate, args)
    };
    let heap = |b: &mut xsemu_shader::dxil::Builder<'_>, index: Value, non_uniform: bool, props: Value| {
        let args = vec![b.module.i32(218), index, b.module.i1(false), b.module.i1(non_uniform)];
        let h = b.call(from_heap, args);
        let args = vec![b.module.i32(216), h, props];
        b.call(annotate, args)
    };
    let load_x = |b: &mut xsemu_shader::dxil::Builder<'_>, h: Value, index: Value, offset: Value| {
        let args = vec![b.module.i32(139), h, index, offset, b.module.i8(1), b.module.i32(4)];
        let r = b.call(load, args);
        b.extract_value(r, 0)
    };
    let load_y = |b: &mut xsemu_shader::dxil::Builder<'_>, h: Value, index: Value, offset: Value| {
        let args = vec![b.module.i32(139), h, index, offset, b.module.i8(3), b.module.i32(4)];
        let r = b.call(load, args);
        b.extract_value(r, 1)
    };
    let cb0 = binding(&mut b, b0, 0, cb_props);
    let cb1 = binding(&mut b, b1, 1, cb_props);
    let dump = binding(&mut b, u0, 0, raw_uav);
    let args = vec![b.module.i32(93), b.module.i32(0)];
    let tid = b.call(thread_id, args);
    let args = vec![b.module.i32(59), cb0, b.module.i32(0)];
    let user = b.call(cbuffer, args);
    let s = b.extract_value(user, 0);
    let args = vec![b.module.i32(59), cb1, b.module.i32(1)];
    let row1 = b.call(cbuffer, args);
    let (remap_index, table) = (b.extract_value(row1, 0), b.extract_value(row1, 1));
    let slot = b.bin(BinOp::Add, table, s);
    let args = vec![b.module.i32(118), slot];
    let uniform = b.call(first, args);
    let one = b.module.i32(1);
    let odd = b.bin(BinOp::And, tid, one);
    let per_lane = b.bin(BinOp::Add, slot, odd);
    let remap = heap(&mut b, remap_index, false, remap_props);
    let zero = b.module.i32(0);
    let r_u = load_x(&mut b, remap, uniform, zero);
    let r_l = load_x(&mut b, remap, per_lane, zero);
    let four = b.module.i32(4);
    let at = b.bin(BinOp::Mul, tid, four);
    let undef = b.module.undef(i32_ty);
    let w_l = load_y(&mut b, remap, per_lane, zero);
    let lane_view = heap(&mut b, w_l, true, raw_uav);
    let v = load_x(&mut b, lane_view, at, undef);
    let w_u = load_y(&mut b, remap, uniform, zero);
    let wave_view = heap(&mut b, w_u, false, raw_uav);
    let k = b.module.i32(256);
    let to = b.bin(BinOp::Add, at, k);
    let args = vec![b.module.i32(140), wave_view, to, undef, tid, undef, undef, undef, b.module.i8(1), b.module.i32(4)];
    b.call(store, args);
    let twelve = b.module.i32(12);
    let out = b.bin(BinOp::Mul, tid, twelve);
    let args = vec![b.module.i32(140), dump, out, undef, r_u, r_l, v, undef, b.module.i8(7), b.module.i32(4)];
    b.call(store, args);
    b.ret(None);
    let main = b.finish();
    let mut e = Entry::new(Kind::Compute, 6);
    e.threads = [THREADS, 1, 1];
    e.flags = 0x10 | 1 << 19 | 1 << 30;
    e.features = 0x200_0000 | 0x4000;
    let mut cbvs = [0, 1].map(|register| Resource::new(Class::Cbv, shape::CBUFFER, 0, register, 1));
    for c in &mut cbvs {
        c.size = 32;
    }
    e.resources = [vec![Resource::new(Class::Uav, shape::RAW_BUFFER, 100, 0, 1)], cbvs.to_vec()].concat();
    e.metadata(&mut m, main);
    container::build(&m, &e)
}

/// The resource remap of a console heap of 1,245,184 slots (a title's, more than the host heap holds even without
/// write views): table 0 starts at remap entry 1,000 and the shader reads slots near the heap's end, one naming title
/// memory's views and the next the shared null pair, once per wave and once per lane.
#[test]
fn a_console_heap_larger_than_the_host_heap_is_reached_through_the_remap() {
    let warp = match xsemu_gpu::dispatch::warp() {
        Ok(warp) => warp,
        Err(e) if std::env::var_os("XSEMU_REQUIRE_WARP").is_none() => {
            eprintln!("SKIPPED: {e}");
            return;
        }
        Err(e) => panic!("XSEMU_REQUIRE_WARP is set: {e}"),
    };
    let (slots, table, s) = (1_245_184u32, 1_000u32, 1_244_000u32);
    let mut remap = vec![NULL_VIEW; slots as usize];
    remap[(table + s) as usize] = MEMORY_VIEW;
    let mut tables = [xsemu_shader::binding::UNRESOLVED; xsemu_shader::binding::TABLES];
    tables[0] = table;
    let bytes: Vec<u8> = (0..2 * THREADS).flat_map(|t| (0xC0DE_0000 | t).to_le_bytes()).collect();
    let memory = [TitleMemory { address: 0x5_0000_0000, bytes: &bytes }];
    let bound = Bound { tables, remap: &remap, images: &[], samplers: &[], vertex_buffers: &[], known_runs: &[] };
    let (dump, after) = warp.run_bound(&remap_shader(), &[s], &memory, bound, THREADS as usize * 12, [1, 1, 1]).unwrap();
    for t in 0..THREADS {
        let even = t % 2 == 0;
        let want = [MEMORY_VIEW, if even { MEMORY_VIEW } else { NULL_VIEW }, if even { 0xC0DE_0000 | t } else { 0 }];
        assert_eq!(dump[3 * t as usize..3 * t as usize + 3], want, "thread {t}: r_u, r_l and the dword read through r_l");
    }
    let want: Vec<u8> = (0..THREADS).map(|t| 0xC0DE_0000 | t).chain(0..THREADS).flat_map(u32::to_le_bytes).collect();
    assert_eq!(after, vec![want], "each thread wrote its index through the wave's view");
    eprintln!("remap ran: {slots} console slots, entry {} read per wave and per lane on WARP", table + s);
}
