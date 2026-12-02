//! The dispatch runner end to end on WARP: a shader from our own DXIL emitter, signed by `dxil.dll`, run with user
//! data and read back. Without WARP at shader model 6.6 with 32-lane waves, or without `dxil.dll`, it prints SKIPPED,
//! unless `XSEMU_REQUIRE_WARP` is set (CI sets it).
#![cfg(windows)]

use xsemu_shader::dxil::entry::shape;
use xsemu_shader::dxil::{Attr, BinOp, Class, Const, Entry, Kind, Module, Resource, Type, Value, container};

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
