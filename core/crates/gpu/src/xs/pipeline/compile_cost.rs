//! A lever, not a check (ignored): what the host's compiler takes for captured pipelines. `XSEMU_COMPILE_LIST` names
//! a file of `.xsp` captures (`gpu.capture_shaders`), one path a line; each is built on the hardware adapter as
//! the Core builds a serialized pipeline (its programs translated without a title root signature to fit), and its
//! compile timed. Each module carries a nonce in its `llvm.ident` (`XSEMU_COMPILE_NONCE`, 0 for none; by default one of
//! the run's own), so the driver's cache, which keys on the module and not the container's other parts, hasn't seen it.
//! `XSEMU_COMPILE_COUNT` stops after that many are built, past the ones the translator refuses. One line per capture:
//! milliseconds, the milliseconds of building it again from the compiled form the pipeline cache kept (in a folder of
//! its own), then each stage and its DXIL bytes. `XSEMU_COMPILE_THREADS` (`4,18`) then builds the ones built, translated
//! afresh under a nonce of the pass's own and compiled unseen, on that many threads at once, one line each with the
//! wall-clock time, the compile milliseconds summed over the threads and the most private bytes the process added. Run it on a PC with the GPU in question:
//! `XSEMU_TEST_HARDWARE=1 XSEMU_COMPILE_LIST=list.txt cargo test --release -p xsemu-gpu compile_cost -- --ignored --nocapture`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use super::{GraphicsRecipe, Stage, StageRecipe, Stages, compute_pipeline, graphics_root, host_root, kept, stream_pipeline, translated};
use crate::xs::capture::Pipeline;
use crate::xs::com::downcast;
use crate::xs::device::Device;
use crate::xs::entry::tests::title_device;
use crate::xs::{graphics, serialized};
use xsemu_shader::container::StageIo;
use xsemu_telemetry::thread::Role;

fn recipe(stage: Stage, native: xsemu_shader::container::NativeProgram, params: Option<Vec<(u8, u8)>>) -> (Stage, StageRecipe) {
    let named = format!("the serialized {} program", stage.name());
    (stage, StageRecipe { native: Arc::new(native), params, attributes: Vec::new(), named })
}

/// A compile's milliseconds, and each stage's name and DXIL bytes.
type Cost = (f64, Vec<(&'static str, usize)>);

/// The pipeline in `file` built on `device` and timed.
fn cost(device: &Device, file: &[u8], compile: bool) -> Result<Cost, String> {
    let host = &device.gpu.device;
    match Pipeline::decode(file)? {
        Pipeline::Compute { registers, metadata, code } => {
            let native = serialized::compute(registers, metadata, code)?;
            let StageIo::Cs(_) = &native.io else { return Err("no dispatch settings".into()) };
            if std::env::var_os("XSEMU_EXP_PRIMITIVE").is_some() {
                return Err("not the experiment's primitive".into());
            }
            let named = "the serialized compute program".to_string();
            let s = StageRecipe { native: Arc::new(native), params: None, attributes: Vec::new(), named };
            let program = translated(device, &s).map_err(|(_, why)| why)?;
            let dxil = &program.dxil;
            let root = host_root(device).map_err(|hr| format!("the root signature: {hr:#x}"))?;
            let t = Instant::now();
            if compile {
                compute_pipeline(host, &root, dxil).map_err(|e| format!("the host refused it: {e}"))?;
            }
            let ms = t.elapsed().as_secs_f64() * 1e3;
            Ok((ms, vec![("compute", dxil.len())]))
        }
        Pipeline::Graphics { registers, pipeline, vertex, pixel, others } => {
            let mesh = others[0].is_some();
            if let Ok(want) = std::env::var("XSEMU_EXP_PRIMITIVE")
                && (want == "mesh") != mesh
            {
                return Err("not the experiment's primitive".into());
            }
            let primitive = match others[0] {
                Some((code, metadata)) => serialized::Primitive::Mesh(code, metadata),
                None => serialized::Primitive::Vertex(vertex.0, vertex.1),
            };
            let s = serialized::graphics(registers, pipeline, primitive, pixel)?;
            let present = graphics::Bytecode { at: 1, bytes: 1 };
            let state = match (mesh, pixel.is_some()) {
                (true, p) => graphics::Graphics { mesh: present, ps: if p { present } else { Default::default() }, ..s.state },
                (false, p) => graphics::Graphics { vs: present, ps: if p { present } else { Default::default() }, ..s.state },
            };
            let g = graphics::check(state).map_err(|r| format!("{r:?}"))?;
            let first = if mesh { Stage::Mesh } else { Stage::Vertex };
            let mut programs = vec![recipe(first, s.primitive, Some(s.params))];
            programs.extend(s.pixel.map(|native| recipe(Stage::Pixel, native, None)));
            let recipe = GraphicsRecipe { g: kept(g), stages: Stages::new(programs, true) };
            let (_, dxil) = recipe.stages.built(device).map_err(|(_, why)| why)?;
            let root = graphics_root(device).map_err(|hr| format!("the root signature: {hr:#x}"))?;
            let shaders: Vec<(Stage, &[u8])> = dxil.iter().map(|(s, d)| (*s, &d[..])).collect();
            if std::env::var_os("XSEMU_CACHE_EXPERIMENT").is_some() {
                cache_experiment(host, &root, &recipe.g, &shaders);
            }
            let t = Instant::now();
            let made = if compile { stream_pipeline(host, &root, &recipe.g, &shaders).map(|_| ()) } else { Ok(()) };
            let ms = t.elapsed().as_secs_f64() * 1e3;
            made.map_err(|(hr, why)| format!("{why} ({hr:#x})"))?;
            Ok((ms, dxil.iter().map(|(s, d)| (s.name(), d.len())).collect()))
        }
    }
}

/// Which subobject of a graphics stream makes the driver turn its own compiled form down: each stream with one
/// subobject type left out (or the compiled form first), made, its blob taken, and made again with the blob.
fn cache_experiment(
    host: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    root: &windows::Win32::Graphics::Direct3D12::ID3D12RootSignature,
    g: &graphics::Graphics,
    shaders: &[(Stage, &[u8])],
) {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::Interface;
    let at: Vec<_> = shaders.iter().map(|&(s, d)| (s, d.as_ptr() as u64, d.len() as u64)).collect();
    let words = graphics::host_stream(g, root.as_raw() as u64, &at, None);
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut subs: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        let kind = u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
        let (align, size) = match kind {
            0 | 19 => (8, 8 + 8 * usize::from(kind == 19)),
            1..=6 | 24 | 25 => (8, 16),
            8 => (4, 328),
            9 | 13 | 14 | 16 => (4, 4),
            10 => (4, 44),
            15 => (4, 36),
            17 => (4, 8),
            21 => (4, 56),
            26 => (4, size_of::<graphics::DepthStencil>()),
            _ => {
                println!("EXP unknown subobject {kind} at {i}");
                return;
            }
        };
        let start = (i + 4).next_multiple_of(align);
        let end = (start + size).next_multiple_of(8);
        subs.push((kind, bytes[i..end].to_vec()));
        i = end;
    }
    println!("EXP subobjects {:?}", subs.iter().map(|(k, b)| (*k, b.len())).collect::<Vec<_>>());
    let device: ID3D12Device2 = host.cast().unwrap();
    let make = |stream: &[u8]| -> windows::core::Result<ID3D12PipelineState> {
        let mut w: Vec<u64> = stream.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
        let desc = D3D12_PIPELINE_STATE_STREAM_DESC { SizeInBytes: w.len() * 8, pPipelineStateSubobjectStream: w.as_mut_ptr().cast() };
        // SAFETY: a stream whose pointers outlive the call.
        unsafe { device.CreatePipelineState(&desc) }
    };
    let cached =
        |blob: &[u8]| -> Vec<u8> { [19u64, blob.as_ptr() as u64, blob.len() as u64].iter().flat_map(|w| w.to_le_bytes()).collect() };
    let kinds: Vec<Option<u32>> =
        std::iter::once(None).chain(subs.iter().map(|(k, _)| Some(*k)).filter(|k| !matches!(k, Some(0 | 1 | 2 | 24 | 25 | 15)))).collect();
    for (first, skip) in kinds.iter().map(|k| (false, *k)).chain([(true, None)]) {
        let stream: Vec<u8> = subs.iter().filter(|(k, _)| Some(*k) != skip).flat_map(|(_, b)| b.clone()).collect();
        let made = match make(&stream) {
            Ok(p) => p,
            Err(e) => {
                println!("EXP skip {skip:?}: made without the blob failed {:#x}", e.code().0);
                continue;
            }
        };
        // SAFETY: a plain query.
        let blob = unsafe { made.GetCachedBlob() }.unwrap();
        // SAFETY: the blob's bytes, read while it is held.
        let blob = unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) }.to_vec();
        let again = if first { [cached(&blob), stream.clone()].concat() } else { [stream.clone(), cached(&blob)].concat() };
        let r = make(&again).map(|_| ()).map_err(|e| format!("{:#x}", e.code().0));
        let same = make(&stream)
            .ok()
            .and_then(|p| unsafe { p.GetCachedBlob() }.ok())
            .map(|b| unsafe { std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()) } == &blob[..]);
        println!("EXP skip {skip:?} blob-first {first}: blob {} bytes, again {r:?}, a second blob the same {same:?}", blob.len());
        if std::env::var_os("XSEMU_EXP_BRIEF").is_some() {
            break;
        }
    }
    let stream: Vec<u8> = subs.iter().flat_map(|(_, b)| b.clone()).collect();
    let blob_of = |stream: &[u8]| -> Option<Vec<u8>> {
        let p = make(stream).ok()?;
        // SAFETY: a plain query, and the blob's bytes read while it is held.
        let b = unsafe { p.GetCachedBlob() }.ok()?;
        Some(unsafe { std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()) }.to_vec())
    };
    if let (Some(a), Some(b)) = (blob_of(&stream), blob_of(&stream)) {
        let diff: Vec<usize> = a.iter().zip(&b).enumerate().filter(|(_, (x, y))| x != y).map(|(i, _)| i).collect();
        println!(
            "EXP two blobs: {} and {} bytes, {} bytes differ, first at {:?}, last at {:?}",
            a.len(),
            b.len(),
            diff.len(),
            diff.first(),
            diff.last()
        );
        if let Some(&f) = diff.first() {
            let lo = f.saturating_sub(16);
            println!("EXP around {f}: {:02x?} vs {:02x?}", &a[lo..(f + 32).min(a.len())], &b[lo..(f + 32).min(b.len())]);
        }
    }
    let sub = |kind: u32, payload: &[u8], align: usize| -> Vec<u8> {
        let mut v = kind.to_le_bytes().to_vec();
        v.resize(4usize.next_multiple_of(align), 0);
        v.extend_from_slice(payload);
        v.resize(v.len().next_multiple_of(8), 0);
        v
    };
    let extras: Vec<(&str, Vec<u8>)> = vec![
        ("flags", sub(20, &0u32.to_le_bytes(), 4)),
        ("node mask", sub(18, &0u32.to_le_bytes(), 4)),
        ("view instancing", sub(22, &[0u8; 24], 8)),
        ("strip cut", sub(13, &0u32.to_le_bytes(), 4)),
        ("topology", sub(14, &3u32.to_le_bytes(), 4)),
        ("input layout", sub(12, &[0u8; 16], 8)),
        ("stream output", sub(7, &[0u8; 40], 8)),
    ];
    let mut all = stream.clone();
    for (name, extra) in
        extras.iter().map(|(n, e)| (*n, e.clone())).chain([("all", extras.iter().flat_map(|(_, e)| e.clone()).collect::<Vec<u8>>())])
    {
        let s = [stream.clone(), extra.clone()].concat();
        let (a, b) = (blob_of(&s), blob_of(&s));
        let Some(a) = a else {
            println!("EXP with {name}: not made");
            continue;
        };
        if name != "all" {
            all.extend_from_slice(&extra);
        }
        let taken = make(&[s.clone(), cached(&a)].concat()).map(|_| ()).map_err(|e| format!("{:#x}", e.code().0));
        println!("EXP with {name}: same blob {:?}, taken {taken:?}", b.map(|b| b == a));
    }
    let library = || -> Result<String, String> {
        let e = |what: &'static str| move |e: windows::core::Error| format!("{what} {:#x}", e.code().0);
        let d1: ID3D12Device1 = host.cast().map_err(e("ID3D12Device1"))?;
        let made = make(&stream).map_err(e("made"))?;
        // SAFETY (all): plain calls on live objects with buffers that outlive them.
        let empty: ID3D12PipelineLibrary = unsafe { d1.CreatePipelineLibrary(&[]) }.map_err(e("empty library"))?;
        unsafe { empty.StorePipeline(windows::core::w!("p"), &made) }.map_err(e("store"))?;
        let mut bytes = vec![0u8; unsafe { empty.GetSerializedSize() }];
        unsafe { empty.Serialize(&mut bytes) }.map_err(e("serialize"))?;
        let lib: ID3D12PipelineLibrary1 = unsafe { d1.CreatePipelineLibrary(&bytes) }.map_err(e("library from bytes"))?;
        let mut w: Vec<u64> = stream.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
        let desc = D3D12_PIPELINE_STATE_STREAM_DESC { SizeInBytes: w.len() * 8, pPipelineStateSubobjectStream: w.as_mut_ptr().cast() };
        let t = Instant::now();
        let _p: ID3D12PipelineState = unsafe { lib.LoadPipeline(windows::core::w!("p"), &desc) }.map_err(e("load"))?;
        Ok(format!("{} bytes, loaded in {:.1} ms", bytes.len(), t.elapsed().as_secs_f64() * 1e3))
    };
    println!("EXP library: {:?}", library());
}

/// The process's private bytes now.
fn private_bytes() -> u64 {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS_EX { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    // SAFETY: a counters struct of the size it says, for this process.
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast::<PROCESS_MEMORY_COUNTERS>(), c.cb) };
    if ok.is_ok() { c.PrivateUsage as u64 } else { 0 }
}

#[test]
#[ignore = "a lever: times the host's compiles of captured pipelines"]
fn compile_cost() {
    let Some(list) = std::env::var_os("XSEMU_COMPILE_LIST") else { return };
    assert!(std::env::var_os("XSEMU_TEST_HARDWARE").is_some(), "the lever times the hardware adapter's driver: set XSEMU_TEST_HARDWARE");
    let Some(d) = title_device() else { return };
    // SAFETY: the title's device is ours.
    let device = &unsafe { downcast::<Device>(d.as_raw()) }.expect("the title device").inner;
    println!("on {}", device.gpu.info.name);
    let list = std::fs::read_to_string(list).expect("the list");
    let nonce =
        std::env::var("XSEMU_COMPILE_NONCE").ok().and_then(|n| n.parse().ok()).unwrap_or(std::process::id().wrapping_mul(2654435761) | 1);
    xsemu_shader::testing::set_ident_nonce(nonce);
    let assumed = std::env::var("XSEMU_ASSUME").unwrap_or_default();
    if !assumed.is_empty() {
        let has = |k: &str| assumed.split(',').any(|a| a.trim() == k);
        let mut a = xsemu_shader::testing::Assume::default();
        if has("buffers") {
            a.buffer_word3 = Some(0x3004_DFAC);
        }
        if has("images") {
            a.image_words = [None, Some(0x0380_0000), None, Some(0x9009_0FAC), None, Some(0), Some(0), Some(0)];
        }
        if has("samplers") {
            a.sampler = Some([0, 0xFFF << 12, 0x0550_0000, 0]);
        }
        a.direct_memory = has("memory");
        println!("assuming {a:?}");
        xsemu_shader::testing::set_assume(Some(a));
    }
    let kept = std::env::temp_dir().join(format!("xsemu-compile-cost-{}", std::process::id()));
    let one = crate::xs::pipeline_cache::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    crate::xs::pipeline_cache::set_folder(Some(kept.clone()), &device.gpu.driver_identity()).expect("a folder for the compiled pipelines");
    let (mut total, mut total_again, mut count, mut again_count) = (0.0, 0.0, 0, 0);
    let mut built = Vec::new();
    let most: usize = std::env::var("XSEMU_COMPILE_COUNT").ok().and_then(|n| n.parse().ok()).unwrap_or(usize::MAX);
    for (n, path) in list.lines().filter(|l| !l.trim().is_empty()).enumerate() {
        if count == most {
            break;
        }
        let file = std::fs::read(path.trim()).expect("a capture");
        let select = std::env::var_os("XSEMU_COMPILE_SELECT").is_some();
        let (ms, stages) = match cost(device, &file, !select) {
            Ok(cold) => cold,
            Err(why) => {
                println!("#{n} refused: {}", why.chars().take(160).collect::<String>());
                continue;
            }
        };
        total += ms;
        count += 1;
        let stages: Vec<String> = stages.iter().map(|(s, b)| format!("{s} {b}")).collect();
        match cost(device, &file, !select) {
            Ok((again, _)) => {
                total_again += again;
                again_count += 1;
                println!("#{n} {ms:.1} ms, {again:.1} ms from the kept form; {}", stages.join(" "));
            }
            Err(why) => println!("#{n} {ms:.1} ms, again failed: {}; {}", why.chars().take(120).collect::<String>(), stages.join(" ")),
        }
        built.push(file);
    }
    println!(
        "compiled {count}: {total:.0} ms; {again_count} of them built again from the kept forms: {total_again:.0} ms; {}",
        crate::xs::pipeline_cache::describe()
    );
    if crate::debug_layer::wanted() {
        let checked = std::panic::catch_unwind(crate::xs::entry::tests::assert_no_debug_errors);
        if let Err(e) = checked {
            let text = e.downcast_ref::<String>().cloned().unwrap_or_default();
            for line in text.lines().take(40) {
                println!("DEBUG {}", line.chars().take(400).collect::<String>());
            }
        }
    }
    crate::xs::pipeline_cache::set_folder(None, &[]).expect("no folder");
    let _ = std::fs::remove_dir_all(kept);
    drop(one);
    let threads = std::env::var("XSEMU_COMPILE_THREADS").unwrap_or_default();
    for (pass, threads) in threads.split(',').filter_map(|n| n.trim().parse::<usize>().ok()).enumerate() {
        xsemu_shader::cache::forget();
        xsemu_shader::testing::set_ident_nonce(std::process::id().wrapping_mul(2654435761) ^ (pass as u32 + 1) << 20 | 1);
        let base = private_bytes();
        let (done, most) = (std::sync::atomic::AtomicBool::new(false), std::sync::atomic::AtomicU64::new(0));
        let (next, compiled, failed) = (AtomicUsize::new(0), std::sync::Mutex::new(0.0), AtomicUsize::new(0));
        let t = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                let _named = xsemu_telemetry::thread::register_current("compile-cost-memory", Role::Telemetry);
                while !done.load(Ordering::Relaxed) {
                    most.fetch_max(private_bytes(), Ordering::Relaxed);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            });
            let workers: Vec<_> = (0..threads)
                .map(|k| {
                    let (next, compiled, failed, built) = (&next, &compiled, &failed, &built);
                    s.spawn(move || {
                        let _named = xsemu_telemetry::thread::register_current(&format!("compile-cost-{k}"), Role::ShaderCompile);
                        loop {
                            let n = next.fetch_add(1, Ordering::Relaxed);
                            let Some(file) = built.get(n) else { break };
                            match cost(device, file, true) {
                                Ok((ms, _)) => *compiled.lock().unwrap() += ms,
                                Err(why) => {
                                    failed.fetch_add(1, Ordering::Relaxed);
                                    println!("#{n} on {threads} threads failed: {}", why.chars().take(160).collect::<String>());
                                }
                            }
                        }
                    })
                })
                .collect();
            let joined: Vec<_> = workers.into_iter().map(|w| w.join()).collect();
            done.store(true, Ordering::Relaxed);
            if let Some(panicked) = joined.into_iter().find_map(Result::err) {
                std::panic::resume_unwind(panicked);
            }
        });
        let wall = t.elapsed().as_secs_f64() * 1e3;
        let failed = failed.load(Ordering::Relaxed);
        println!(
            "on {threads} threads: {} built, {failed} failed, in {wall:.0} ms, {:.0} ms of compiles; private bytes {} MiB more at most",
            built.len() - failed,
            compiled.lock().unwrap(),
            most.load(Ordering::Relaxed).saturating_sub(base) >> 20
        );
    }
}
