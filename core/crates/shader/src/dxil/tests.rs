use super::entry::{component, interp, semantic, shape};
use super::*;

/// `[numthreads(64, 1, 1)]`: stores each thread's ID at four times it in a raw UAV, `u0`.
pub(super) fn compute() -> Vec<u8> {
    let mut m = Module::new();
    let void = m.void();
    let i32_ty = m.int(32);
    let i8_ty = m.int(8);
    let i1_ty = m.int(1);
    let i8p = m.pointer(i8_ty, 0);
    let handle = m.ty(Type::Struct(Some("dx.types.Handle".into()), vec![i8p]));
    let thread_id = m.declare("dx.op.threadId.i32", i32_ty, &[i32_ty, i32_ty], &[Attr::NoUnwind, Attr::ReadNone]);
    let create = m.declare("dx.op.createHandle", handle, &[i32_ty, i8_ty, i32_ty, i32_ty, i1_ty], &[Attr::NoUnwind, Attr::ReadOnly]);
    let store = m.declare(
        "dx.op.bufferStore.i32",
        void,
        &[i32_ty, handle, i32_ty, i32_ty, i32_ty, i32_ty, i32_ty, i32_ty, i8_ty],
        &[Attr::NoUnwind],
    );
    let mut b = m.define("main", void, &[], &[]);
    let args = [b.module.i32(57), b.module.i8(1), b.module.i32(0), b.module.i32(0), b.module.i1(false)];
    let h = b.call(create, args.to_vec());
    let args = vec![b.module.i32(93), b.module.i32(0)];
    let tid = b.call(thread_id, args);
    let two = b.module.i32(2);
    let at = b.bin(BinOp::Shl, tid, two);
    let undef = b.module.undef(i32_ty);
    let args = vec![b.module.i32(69), h, at, undef, tid, undef, undef, undef, b.module.i8(1)];
    b.call(store, args);
    b.ret(None);
    let main = b.finish();
    let mut e = Entry::new(Kind::Compute, 0);
    e.threads = [64, 1, 1];
    e.flags = 0x10;
    e.resources.push(Resource::new(Class::Uav, shape::RAW_BUFFER, 0, 0, 1));
    e.metadata(&mut m, main);
    container::build(&m, &e)
}

/// Returns `float4(uv, position.z, 1)` from `SV_Position` and `TEXCOORD0`.
pub(super) fn pixel() -> Vec<u8> {
    pixel_with(4)
}

/// The same shader with a target of `cols` components.
pub(super) fn pixel_with(cols: u8) -> Vec<u8> {
    let mut m = Module::new();
    let void = m.void();
    let i32_ty = m.int(32);
    let i8_ty = m.int(8);
    let f32_ty = m.float();
    let load = m.declare("dx.op.loadInput.f32", f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], &[Attr::NoUnwind, Attr::ReadNone]);
    let store = m.declare("dx.op.storeOutput.f32", void, &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], &[Attr::NoUnwind]);
    let mut b = m.define("main", void, &[], &[]);
    let undef = b.module.undef(i32_ty);
    let input = |b: &mut Builder<'_>, element: i64, col: i64| {
        let args = vec![b.module.i32(4), b.module.i32(element), b.module.i32(0), b.module.i8(col), undef];
        b.call(load, args)
    };
    let u = input(&mut b, 1, 0);
    let v = input(&mut b, 1, 1);
    let z = input(&mut b, 0, 2);
    let one = b.module.f32(1.0);
    for (col, value) in [u, v, z, one].into_iter().take(cols.into()).enumerate() {
        let args = vec![b.module.i32(5), b.module.i32(0), b.module.i32(0), b.module.i8(col as i64), value];
        b.call(store, args);
    }
    b.ret(None);
    let main = b.finish();
    let mut e = Entry::new(Kind::Pixel, 0);
    let element = |name: &str, semantic, interp, row, cols, usage| Element {
        name: name.into(),
        indices: vec![0],
        semantic,
        component: component::F32,
        interp,
        start_row: row,
        start_col: 0,
        cols,
        usage,
        stream: 0,
    };
    e.inputs.push(element("SV_Position", semantic::POSITION, interp::LINEAR_NOPERSPECTIVE, 0, 4, 0b0100));
    e.inputs.push(element("TEXCOORD", semantic::ARBITRARY, interp::LINEAR, 1, 2, 0b11));
    e.outputs.push(element("SV_Target", semantic::TARGET, interp::UNDEFINED, 0, cols, (1 << cols) - 1));
    e.dependencies = [0, 0, 1 << 2, 0, 1 << 0, 1 << 1].map(|d| d & ((1 << cols) - 1)).to_vec();
    e.metadata(&mut m, main);
    container::build(&m, &e)
}

/// Control flow and memory: a loop with phis over an `alloca` array, a switch, a select and casts, and an atomic add on
/// groupshared memory, stored to a raw UAV.
pub(super) fn looping() -> Vec<u8> {
    let mut m = Module::new();
    let void = m.void();
    let i32_ty = m.int(32);
    let i8_ty = m.int(8);
    let i1_ty = m.int(1);
    let f32_ty = m.float();
    let i8p = m.pointer(i8_ty, 0);
    let handle = m.ty(Type::Struct(Some("dx.types.Handle".into()), vec![i8p]));
    let thread_id = m.declare("dx.op.threadId.i32", i32_ty, &[i32_ty, i32_ty], &[Attr::NoUnwind, Attr::ReadNone]);
    let create = m.declare("dx.op.createHandle", handle, &[i32_ty, i8_ty, i32_ty, i32_ty, i1_ty], &[Attr::NoUnwind, Attr::ReadOnly]);
    let store = m.declare(
        "dx.op.bufferStore.i32",
        void,
        &[i32_ty, handle, i32_ty, i32_ty, i32_ty, i32_ty, i32_ty, i32_ty, i8_ty],
        &[Attr::NoUnwind],
    );
    let lds_ty = m.ty(Type::Array(64, i32_ty));
    let lds_init = m.constant(Const::Undef(lds_ty));
    let lds = m.global(module::Global {
        name: "lds".into(),
        ty: lds_ty,
        addrspace: 3,
        constant: false,
        init: Some(lds_init),
        align: 4,
        internal: true,
    });
    let arr_ty = m.ty(Type::Array(4, i32_ty));
    let mut b = m.define("main", void, &[], &[]);
    let entry = b.current();
    let header = b.new_block();
    let body = b.new_block();
    let odd = b.new_block();
    let even = b.new_block();
    let latch = b.new_block();
    let exit = b.new_block();
    let args = [b.module.i32(57), b.module.i8(1), b.module.i32(0), b.module.i32(0), b.module.i1(false)];
    let h = b.call(create, args.to_vec());
    let args = vec![b.module.i32(93), b.module.i32(0)];
    let tid = b.call(thread_id, args);
    let scratch = b.alloca(arr_ty, 4);
    let zero = b.module.i32(0);
    b.br(header);

    b.at(header);
    let i = b.phi(i32_ty, vec![(zero, entry)]);
    let sum = b.phi(i32_ty, vec![(zero, entry)]);
    let four = b.module.i32(4);
    let more = b.cmp(Pred::IUlt, i, four);
    b.cond_br(more, body, exit);

    b.at(body);
    let slot = b.gep(scratch, vec![zero, i]);
    b.store(slot, i, 4);
    let one = b.module.i32(1);
    let bit = b.bin(BinOp::And, i, one);
    let one_c = match one {
        Value::Const(c) => c,
        _ => unreachable!(),
    };
    b.switch(bit, even, vec![(one_c, odd)]);

    b.at(odd);
    let f = b.cast(CastOp::UIToFP, i, f32_ty);
    let half = b.module.f32(0.5);
    let big = b.cmp(Pred::FOgt, f, half);
    let pick = b.select(big, tid, i);
    b.br(latch);

    b.at(even);
    b.br(latch);

    b.at(latch);
    let add = b.phi(i32_ty, vec![(pick, odd), (one, even)]);
    let loaded = b.load(slot, 4);
    let s1 = b.bin(BinOp::Add, sum, add);
    let s2 = b.bin(BinOp::Add, s1, loaded);
    let next = b.bin(BinOp::Add, i, one);
    b.add_incoming(i, next, latch);
    b.add_incoming(sum, s2, latch);
    b.br(header);

    b.at(exit);
    let sixty_three = b.module.i32(63);
    let lane = b.bin(BinOp::And, tid, sixty_three);
    let cell = b.gep(Value::Global(lds), vec![zero, lane]);
    let old = b.atomic_rmw(RmwOp::Add, cell, sum);
    let swapped = b.cmpxchg(cell, old, tid);
    let before = b.extract_value(swapped, 0);
    let old = b.bin(BinOp::Xor, old, before);
    let two = b.module.i32(2);
    let at = b.bin(BinOp::Shl, tid, two);
    let undef = b.module.undef(i32_ty);
    let args = vec![b.module.i32(69), h, at, undef, old, undef, undef, undef, b.module.i8(1)];
    b.call(store, args);
    b.ret(None);
    let main = b.finish();
    let mut e = Entry::new(Kind::Compute, 0);
    e.threads = [64, 1, 1];
    e.flags = 0x10;
    e.resources.push(Resource::new(Class::Uav, shape::RAW_BUFFER, 0, 0, 1));
    e.metadata(&mut m, main);
    container::build(&m, &e)
}

/// Every resource class: a constant buffer, a structured buffer, a texture and its sampler in space 1, and a typed UAV.
pub(super) fn resources() -> Vec<u8> {
    let mut m = Module::new();
    let void = m.void();
    let i32_ty = m.int(32);
    let i8_ty = m.int(8);
    let i1_ty = m.int(1);
    let f32_ty = m.float();
    let i8p = m.pointer(i8_ty, 0);
    let handle = m.ty(Type::Struct(Some("dx.types.Handle".into()), vec![i8p]));
    let cbuf_ret = m.ty(Type::Struct(Some("dx.types.CBufRet.f32".into()), vec![f32_ty; 4]));
    let ret_i32 = m.ty(Type::Struct(Some("dx.types.ResRet.i32".into()), vec![i32_ty; 5]));
    let ret_f32 = m.ty(Type::Struct(Some("dx.types.ResRet.f32".into()), [vec![f32_ty; 4], vec![i32_ty]].concat()));
    let ro = [Attr::NoUnwind, Attr::ReadOnly];
    let create = m.declare("dx.op.createHandle", handle, &[i32_ty, i8_ty, i32_ty, i32_ty, i1_ty], &ro);
    let thread_id = m.declare("dx.op.threadId.i32", i32_ty, &[i32_ty, i32_ty], &[Attr::NoUnwind, Attr::ReadNone]);
    let cbuffer = m.declare("dx.op.cbufferLoadLegacy.f32", cbuf_ret, &[i32_ty, handle, i32_ty], &ro);
    let buffer = m.declare("dx.op.bufferLoad.i32", ret_i32, &[i32_ty, handle, i32_ty, i32_ty], &ro);
    let sample_params = [&[i32_ty, handle, handle][..], &[f32_ty; 4], &[i32_ty; 3], &[f32_ty]].concat();
    let sample = m.declare("dx.op.sampleLevel.f32", ret_f32, &sample_params, &ro);
    let store_params = [&[i32_ty, handle][..], &[i32_ty; 3], &[f32_ty; 4], &[i8_ty]].concat();
    let store = m.declare("dx.op.textureStore.f32", void, &store_params, &[Attr::NoUnwind]);
    let mut b = m.define("main", void, &[], &[]);
    let handle_of = |b: &mut Builder<'_>, class: Class, id: i64, index: i64| {
        let args = vec![b.module.i32(57), b.module.i8(class as i64), b.module.i32(id), b.module.i32(index), b.module.i1(false)];
        b.call(create, args)
    };
    let cb = handle_of(&mut b, Class::Cbv, 0, 2);
    let sb = handle_of(&mut b, Class::Srv, 0, 0);
    let tex = handle_of(&mut b, Class::Srv, 1, 3);
    let smp = handle_of(&mut b, Class::Sampler, 0, 0);
    let uav = handle_of(&mut b, Class::Uav, 0, 1);
    let args = vec![b.module.i32(93), b.module.i32(0)];
    let x = b.call(thread_id, args);
    let args = vec![b.module.i32(59), cb, b.module.i32(0)];
    let k = b.call(cbuffer, args);
    let k = b.extract_value(k, 0);
    let args = vec![b.module.i32(68), sb, b.module.i32(0), b.module.i32(0)];
    let s = b.call(buffer, args);
    let s = b.extract_value(s, 0);
    let s = b.cast(CastOp::UIToFP, s, f32_ty);
    let (fz, iundef, fundef) = (b.module.f32(0.0), b.module.undef(i32_ty), b.module.undef(f32_ty));
    let args = vec![b.module.i32(62), tex, smp, k, s, fundef, fundef, iundef, iundef, iundef, fz];
    let t = b.call(sample, args);
    let t = b.extract_value(t, 0);
    let args = vec![b.module.i32(67), uav, x, x, iundef, t, t, t, t, b.module.i8(15)];
    b.call(store, args);
    b.ret(None);
    let main = b.finish();
    let mut e = Entry::new(Kind::Compute, 0);
    e.threads = [8, 8, 1];
    e.flags = 0x10;
    let mut cbv = Resource::new(Class::Cbv, shape::CBUFFER, 0, 2, 1);
    cbv.size = 16;
    let mut structured = Resource::new(Class::Srv, shape::STRUCTURED_BUFFER, 0, 0, 1);
    structured.stride = 8;
    let mut texture = Resource::new(Class::Srv, shape::TEXTURE_2D, 1, 3, 1);
    texture.element = component::F32;
    let mut target = Resource::new(Class::Uav, shape::TEXTURE_2D, 0, 1, 1);
    target.element = component::F32;
    e.resources = vec![structured, texture, target, cbv, Resource::new(Class::Sampler, shape::SAMPLER, 0, 0, 1)];
    e.metadata(&mut m, main);
    container::build(&m, &e)
}

fn part<'a>(container: &'a [u8], tag: &[u8; 4]) -> &'a [u8] {
    crate::container::Dxbc::parse(container).expect("a container").part(crate::container::FourCC(*tag)).expect("the part")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[test]
fn psv_matches_dxc() {
    // DXC 1.9's PSV0 for the same shaders (validator 1.9, PSV version 3).
    assert_eq!(
        hex(part(&pixel(), b"PSV0")),
        concat!(
            "34000000",
            "00000000000000000000000000000000",
            "00000000ffffffff",
            "000000000201000201000000",
            "000000000000000000000000",
            "0a000000",
            "00000000",
            "10000000",
            "00544558434f4f5244006d61696e0000",
            "0100000000000000",
            "10000000",
            "00000000000000000100440303040000",
            "01000000000000000101420003020000",
            "00000000000000000100441003000000",
            "0000000000000000040000000000000001000000020000000000000000000000",
        )
    );
    assert_eq!(
        hex(part(&compute(), b"PSV0")),
        concat!(
            "34000000",
            "00000000000000000000000000000000",
            "00000000ffffffff",
            "050000000000000000000000",
            "400000000100000001000000",
            "01000000",
            "01000000",
            "18000000",
            "070000000000000000000000000000000b00000000000000",
            "08000000",
            "006d61696e000000",
            "00000000",
        )
    );
}

#[test]
fn signatures_match_dxc() {
    let ps = pixel();
    assert_eq!(
        hex(part(&ps, b"ISG1")),
        concat!(
            "0200000008000000",
            "000000004800000000000000010000000300000000000000",
            "0f04000000000000",
            "000000005400000000000000000000000300000001000000",
            "0303000000000000",
            "53565f506f736974696f6e00544558434f4f524400000000",
        )
    );
    assert_eq!(
        hex(part(&ps, b"OSG1")),
        "0100000008000000000000002800000000000000400000000300000000000000\
         0f0000000000000053565f546172676574000000"
            .replace(' ', "")
    );
}

#[test]
fn narrow_outputs_record_the_components_never_written() {
    // DXC 1.9's OSG1 for a float2 SV_Target: mask 0x3, never written 0xc.
    assert_eq!(
        hex(part(&pixel_with(2), b"OSG1")),
        "0100000008000000000000002800000000000000400000000300000000000000030c000000000000\
         53565f546172676574000000"
            .replace(' ', "")
    );
}

#[test]
fn hash_is_the_bitcode_md5() {
    let cs = compute();
    let dxil = part(&cs, b"DXIL");
    assert_eq!(&dxil[8..12], b"DXIL");
    assert_eq!(&dxil[24..28], b"BC\xC0\xDE");
    assert_eq!(part(&cs, b"HASH")[4..], md5::md5(&dxil[24..]));
}

/// Runs DXC's validator (`XSEMU_DXV`) over a container: `None` when it isn't set, else its verdict and output; a
/// validator that can't be run is a failed verdict. `XSEMU_DXIL_KEEP` names a folder that keeps every container validated.
pub(crate) fn dxv(name: &str, bytes: &[u8]) -> Option<Result<(), String>> {
    let dxv = std::env::var_os("XSEMU_DXV")?;
    Some(run_dxv(&dxv, name, bytes, false).map(drop))
}

/// Runs the validator, and with `signed` has it write the signed container, which comes back.
fn run_dxv(dxv: &std::ffi::OsStr, name: &str, bytes: &[u8], signed: bool) -> Result<Option<Vec<u8>>, String> {
    let keep = std::env::var_os("XSEMU_DXIL_KEEP");
    let dir = match &keep {
        Some(keep) => std::path::PathBuf::from(keep),
        None => std::env::temp_dir().join(format!("xsemu-dxil-{}", std::process::id())),
    };
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(format!("{name}.dxil"));
    let out_path = dir.join(format!("{name}.signed.dxil"));
    std::fs::write(&path, bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut command = std::process::Command::new(dxv);
    if signed {
        command.arg(format!("-o={}", out_path.display()));
    }
    let out = command.arg(&path).output();
    let written = signed.then(|| std::fs::read(&out_path));
    if keep.is_none() {
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }
    let out = out.map_err(|e| format!("{}: {e}", dxv.to_string_lossy()))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    if !(out.status.success() && text.contains("Validation succeeded")) {
        return Err(text);
    }
    written.transpose().map_err(|e| format!("{}: {e}", out_path.display()))
}

/// With `XSEMU_DXV` naming DXC's validator (`dxv`), each shader must pass it. Elsewhere this prints SKIPPED.
#[test]
fn validator_accepts() {
    let shaders =
        [("compute", compute()), ("pixel", pixel()), ("narrow", pixel_with(2)), ("looping", looping()), ("resources", resources())];
    for (name, bytes) in shaders {
        match dxv(name, &bytes) {
            None => {
                eprintln!("SKIPPED: XSEMU_DXV is not set");
                return;
            }
            Some(verdict) => assert_eq!(verdict, Ok(()), "{name}"),
        }
    }
}

/// With `XSEMU_DXV` naming DXC's validator, the container [`container::sign`] signs is byte for byte the one the
/// validator signs. Elsewhere this prints SKIPPED.
#[test]
fn signing_matches_the_validator() {
    let Some(dxv) = std::env::var_os("XSEMU_DXV") else {
        eprintln!("SKIPPED: XSEMU_DXV is not set");
        return;
    };
    let shaders =
        [("compute", compute()), ("pixel", pixel()), ("narrow", pixel_with(2)), ("looping", looping()), ("resources", resources())];
    for (name, bytes) in shaders {
        let theirs = run_dxv(&dxv, &format!("{name}-signed"), &bytes, true)
            .unwrap_or_else(|e| panic!("{name}: {e}"))
            .expect("asked for the signed container");
        let mut ours = bytes.clone();
        container::sign(&mut ours);
        assert_ne!(ours[4..20], [0; 16], "{name}");
        assert_eq!(ours, theirs, "{name}: {} bytes", bytes.len());
    }
}
