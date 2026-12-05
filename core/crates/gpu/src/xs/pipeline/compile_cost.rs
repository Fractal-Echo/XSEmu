//! A lever, not a check (ignored): what the host's compiler takes for captured pipelines. `XSEMU_COMPILE_LIST` names
//! a file of `.xsp` captures (`gpu.capture_shaders`), one path a line; each is built on the hardware adapter as
//! the Core builds a serialized pipeline (its programs translated without a title root signature to fit), and its
//! compile timed. Each module carries a nonce in its `llvm.ident` (`XSEMU_COMPILE_NONCE`, 0 for none; by default one of
//! the run's own), so the driver's cache, which keys on the module and not the container's other parts, hasn't seen it.
//! `XSEMU_COMPILE_COUNT` stops after that many are built, past the ones the translator refuses. One line per capture:
//! milliseconds, the milliseconds of building it again from the compiled form the pipeline cache kept (in a folder of
//! its own), then each stage and its DXIL bytes. `XSEMU_COMPILE_THREADS` (`4,18`) then builds the ones built, translated
//! afresh under a nonce of the pass's own and compiled unseen, on that many threads at once, one line each with the
//! wall-clock time, the compile milliseconds summed over the threads and the most private bytes the process added.
//! `XSEMU_COMPILE_OPCOST` prints, after the first pass, the DXIL instructions each console operation was lowered to
//! over every program translated, most first, and those the translator's cleanup kept (both before the driver's
//! optimisation): constants a bind knows fold in the cleanup, so only the kept count shows them.
//! `XSEMU_COMPILE_WORD3` (hex) translates each program for that V# word 3 at every place its V#s are read from, as
//! though each bind read it there (`gpu.specialize_buffers`); unset, for any. With it, `XSEMU_COMPILE_RUNS` also takes
//! each of the first `KNOWN_RUNS` places as in a known run. `XSEMU_COMPILE_APART` translates each as though its binds
//! found every image pair apart (`Known::images_apart`). Run it on a PC with the GPU in question:
//! `XSEMU_TEST_HARDWARE=1 XSEMU_COMPILE_LIST=list.txt cargo test --release -p xsemu-gpu compile_cost -- --ignored --nocapture`.
//!
//! The descriptor census (`descriptor_census`, no adapter needed) translates the list's programs instead of building
//! them, with `XSEMU_COMPILE_DESCRIPTORS` set: for each typed buffer access and image access
//! (`xsemu_shader::testing::accesses`), how it reaches its descriptor and its DXIL instructions made and kept, generic
//! and with what the lever's binds read (`XSEMU_COMPILE_WORD3`, `XSEMU_COMPILE_APART`), with the known build's by part
//! of the lowering. It prints totals per program, by operation and reach, and over the list; `2` also prints every
//! access. Programs are named by ordinal and size only:
//! `XSEMU_COMPILE_DESCRIPTORS=1 XSEMU_COMPILE_WORD3=3004DFAC XSEMU_COMPILE_APART=1 XSEMU_COMPILE_LIST=list.txt cargo test
//! --release -p xsemu-gpu descriptor_census -- --ignored --nocapture`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use super::{
    GraphicsRecipe, Stage, StageRecipe, Stages, compute_pipeline, drawn_topology, graphics_root, host_root, kept, stream_pipeline,
    translated,
};
use crate::xs::capture::Pipeline;
use crate::xs::com::downcast;
use crate::xs::device::Device;
use crate::xs::entry::tests::title_device;
use crate::xs::{graphics, serialized};
use xsemu_shader::binding::KNOWN_RUNS;
use xsemu_shader::container::StageIo;
use xsemu_shader::testing::accesses::{self, Access, Reach};
use xsemu_shader::translate::{self, Known};
use xsemu_telemetry::thread::Role;

fn recipe(stage: Stage, native: xsemu_shader::container::NativeProgram, params: Option<Vec<(u8, u8)>>) -> (Stage, StageRecipe) {
    let named = format!("the serialized {} program", stage.name());
    (stage, StageRecipe::new(Arc::new(native), params, Vec::new(), named))
}

/// What the lever's binds read for `native`: `XSEMU_COMPILE_WORD3` at each place its V#s are read from, else nothing;
/// with `XSEMU_COMPILE_APART`, every image pair apart.
fn known(native: &xsemu_shader::container::NativeProgram) -> Known {
    let word3 = std::env::var("XSEMU_COMPILE_WORD3").ok().and_then(|w| u32::from_str_radix(w.trim_start_matches("0x"), 16).ok());
    let images_apart = std::env::var_os("XSEMU_COMPILE_APART").is_some();
    let Some(word3) = word3 else { return Known { images_apart, ..Known::default() } };
    let places = translate::buffer_places(native).unwrap_or_default();
    let runs = std::env::var_os("XSEMU_COMPILE_RUNS").is_some();
    let buffer_runs =
        if runs { places.iter().take(KNOWN_RUNS as usize).enumerate().map(|(k, &p)| (p, k as u8)).collect() } else { Vec::new() };
    Known { buffer_word3: places.into_iter().map(|p| (p, word3)).collect(), buffer_runs, images_apart }
}

/// A compile's milliseconds, and each stage's name and DXIL bytes.
type Cost = (f64, Vec<(&'static str, usize)>);

/// The pipeline in `file` built on `device` and timed.
fn cost(device: &Device, file: &[u8]) -> Result<Cost, String> {
    let host = &device.gpu.device;
    match Pipeline::decode(file)? {
        Pipeline::Compute { registers, metadata, code } => {
            let native = serialized::compute(registers, metadata, code)?;
            let StageIo::Cs(_) = &native.io else { return Err("no dispatch settings".into()) };
            let named = "the serialized compute program".to_string();
            let s = StageRecipe::new(Arc::new(native), None, Vec::new(), named);
            if let Some(pieces) = std::env::var("XSEMU_SPLIT").ok().and_then(|n| n.parse::<usize>().ok()) {
                return split_cost(device, &s.native, pieces);
            }
            let program = translated(device, &s, &known(&s.native)).map_err(|(_, why)| why)?;
            let dxil = &program.dxil;
            let root = host_root(device).map_err(|hr| format!("the root signature: {hr:#x}"))?;
            let t = Instant::now();
            compute_pipeline(host, &root, dxil).map_err(|e| format!("the host refused it: {e}"))?;
            let ms = t.elapsed().as_secs_f64() * 1e3;
            Ok((ms, vec![("compute", dxil.len())]))
        }
        Pipeline::Graphics { registers, pipeline, vertex, pixel, others } => {
            let mesh = others[0].is_some();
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
            let shape: Vec<Known> = recipe.stages.programs.iter().map(|(_, s)| known(&s.native)).collect();
            let (_, dxil) = recipe.stages.built(device, &shape).map_err(|(_, why)| why)?;
            let root = graphics_root(device).map_err(|hr| format!("the root signature: {hr:#x}"))?;
            let shaders: Vec<(Stage, &[u8])> = dxil.iter().map(|(s, d)| (*s, &d[..])).collect();
            let t = Instant::now();
            let made = stream_pipeline(host, &root, &drawn_topology(recipe.g, &recipe.stages), &shaders);
            let ms = t.elapsed().as_secs_f64() * 1e3;
            made.map_err(|(hr, why)| format!("{why} ({hr:#x})"))?;
            Ok((ms, dxil.iter().map(|(s, d)| (s.name(), d.len())).collect()))
        }
    }
}

/// The compute program `native` in `pieces` parts, each compiled against the split root signature and timed.
fn split_cost(device: &Device, native: &xsemu_shader::container::NativeProgram, pieces: usize) -> Result<Cost, String> {
    let host = &device.gpu.device;
    let place = &mut |w: &[u32; 4]| device.bindless.static_sampler(w);
    if std::env::var("XSEMU_SPLIT_WHY").is_ok() {
        print!("{}", xsemu_shader::translate::split::census(native, &known(native)));
        return Err("census only".into());
    }
    let split =
        xsemu_shader::translate::split::translate_on_host(native, place, &known(native), pieces).map_err(|e| format!("split: {e}"))?;
    let root = split_root(host).map_err(|e| format!("the split root signature: {e}"))?;
    println!(
        "  in {pieces} parts at {:?}: {} registers handed on, {} bytes of LDS, {} host threads, {} scratch bytes a group",
        split.cuts,
        split.registers,
        split.lds_bytes,
        split.host_threads,
        split.group_bytes()
    );
    let (mut total, mut out, mut refused) = (0.0, Vec::new(), Vec::new());
    for (i, part) in split.parts.into_iter().enumerate() {
        let mut dxil = part.container;
        xsemu_shader::dxil::container::sign(&mut dxil);
        let t = Instant::now();
        let made = compute_pipeline(host, &root, &dxil);
        let ms = t.elapsed().as_secs_f64() * 1e3;
        match made {
            Ok(_) => println!("  part {i}: {} KiB, {ms:.1} ms", dxil.len().div_ceil(1024)),
            Err(e) => {
                println!("  part {i}: {} KiB, refused after {ms:.1} ms: {e}", dxil.len().div_ceil(1024));
                refused.push(i);
            }
        }
        total += ms;
        out.push(("part", dxil.len()));
    }
    if !refused.is_empty() {
        return Err(format!("the host refused parts {refused:?} of {pieces}"));
    }
    Ok((total, out))
}

/// The binding contract's compute root signature with the split's scratch (`u0, space 101`) and header (`b2`).
fn split_root(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
) -> windows::core::Result<windows::Win32::Graphics::Direct3D12::ID3D12RootSignature> {
    use windows::Win32::Graphics::Direct3D12::*;
    use xsemu_shader::translate::split::{HEADER_REGISTER, SPLIT_SPACE};
    let param = |kind, register, space| D3D12_ROOT_PARAMETER1 {
        ParameterType: kind,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            Descriptor: D3D12_ROOT_DESCRIPTOR1 { ShaderRegister: register, RegisterSpace: space, Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let params = [
        param(D3D12_ROOT_PARAMETER_TYPE_CBV, 0, 0),
        param(D3D12_ROOT_PARAMETER_TYPE_CBV, 1, 0),
        param(D3D12_ROOT_PARAMETER_TYPE_UAV, 0, SPLIT_SPACE),
        param(D3D12_ROOT_PARAMETER_TYPE_CBV, HEADER_REGISTER, 0),
    ];
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: windows::Win32::Graphics::Direct3D12::D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                    | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
                ..Default::default()
            },
        },
    };
    let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
    // SAFETY: a valid description and out pointer; the blob holds the serialized signature.
    unsafe {
        D3D12SerializeVersionedRootSignature(&desc, &mut blob, None)?;
        let blob = blob.expect("a serialized root signature");
        device.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()))
    }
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
    let op_costs = std::env::var_os("XSEMU_COMPILE_OPCOST").is_some();
    xsemu_shader::testing::set_op_costs(op_costs);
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
        let (ms, stages) = match cost(device, &file) {
            Ok(cold) => cold,
            Err(why) => {
                println!("#{n} refused: {}", why.chars().take(160).collect::<String>());
                continue;
            }
        };
        total += ms;
        count += 1;
        let stages: Vec<String> = stages.iter().map(|(s, b)| format!("{s} {b}")).collect();
        match cost(device, &file) {
            Ok((again, _)) => {
                total_again += again;
                again_count += 1;
                println!("#{n} {ms:.1} ms, {again:.1} ms from the kept form; {}", stages.join(" "));
            }
            Err(why) => println!("#{n} {ms:.1} ms, again failed: {}; {}", why.chars().take(120).collect::<String>(), stages.join(" ")),
        }
        built.push(file);
    }
    if op_costs {
        xsemu_shader::testing::set_op_costs(false);
        let costs = xsemu_shader::testing::take_op_costs();
        let all: u64 = costs.iter().map(|c| c.made).sum();
        let kept: u64 = costs.iter().map(|c| c.kept).sum();
        for c in costs.iter().take(40) {
            println!(
                "op {}: {} lowered, {} instructions ({:.1}%), {} kept ({:.1}%)",
                c.op,
                c.lowered,
                c.made,
                100.0 * c.made as f64 / all.max(1) as f64,
                c.kept,
                100.0 * c.kept as f64 / kept.max(1) as f64
            );
        }
        println!("op total: {all} instructions, {kept} kept, over {} operations", costs.len());
    }
    println!(
        "compiled {count}: {total:.0} ms; {again_count} of them built again from the kept forms: {total_again:.0} ms; {}",
        crate::xs::pipeline_cache::describe()
    );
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
                            match cost(device, file) {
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

/// A stage's name, its native program and, for a vertex or mesh program, the pixel input row each parameter feeds.
type Program = (&'static str, xsemu_shader::container::NativeProgram, Option<Vec<(u8, u8)>>);

/// The programs a capture holds.
fn programs(file: &[u8]) -> Result<Vec<Program>, String> {
    match Pipeline::decode(file)? {
        Pipeline::Compute { registers, metadata, code } => Ok(vec![("compute", serialized::compute(registers, metadata, code)?, None)]),
        Pipeline::Graphics { registers, pipeline, vertex, pixel, others } => {
            let (name, primitive) = match others[0] {
                Some((code, metadata)) => ("mesh", serialized::Primitive::Mesh(code, metadata)),
                None => ("vertex", serialized::Primitive::Vertex(vertex.0, vertex.1)),
            };
            let s = serialized::graphics(registers, pipeline, primitive, pixel)?;
            let mut out = vec![(name, s.primitive, Some(s.params))];
            out.extend(s.pixel.map(|native| ("pixel", native, None)));
            Ok(out)
        }
    }
}

/// Accesses of one operation and reach: how many, their instructions generic and known, and the known ones by part.
#[derive(Default)]
struct Totals {
    accesses: u64,
    generic: accesses::Cost,
    known: accesses::Cost,
    parts: Vec<(&'static str, accesses::Cost)>,
}

impl Totals {
    fn add(&mut self, generic: &Access, known: &Access) {
        self.accesses += 1;
        self.generic += generic.cost;
        self.known += known.cost;
        for &(name, c) in &known.parts {
            match self.parts.iter_mut().find(|p| p.0 == name) {
                Some(p) => p.1 += c,
                None => self.parts.push((name, c)),
            }
        }
    }

    fn line(&self) -> String {
        let per = |n: u32| n as f64 / self.accesses.max(1) as f64;
        let parts: Vec<String> = self
            .parts
            .iter()
            .map(|(p, c)| format!("{} {:.0}/{:.0}", if p.is_empty() { "operands" } else { p }, per(c.made), per(c.kept)))
            .collect();
        format!(
            "{} accesses; per access generic {:.0} made {:.0} kept, known {:.0} made {:.0} kept; known by part (made/kept) {}",
            self.accesses,
            per(self.generic.made),
            per(self.generic.kept),
            per(self.known.made),
            per(self.known.kept),
            parts.join(", ")
        )
    }
}

fn place(reach: &Reach) -> String {
    match reach {
        Reach::Place { param, offset } => format!(" (root parameter {param} +{offset:#x})"),
        Reach::Paths(n) => format!(" ({n})"),
        _ => String::new(),
    }
}

fn print_totals(head: &str, totals: &std::collections::BTreeMap<(&'static str, &'static str), Totals>) {
    for ((op, class), t) in totals {
        println!("{head} {op}, {class}: {}", t.line());
    }
}

#[test]
#[ignore = "a lever: the descriptor census of captured pipelines"]
fn descriptor_census() {
    let Some(level) = std::env::var("XSEMU_COMPILE_DESCRIPTORS").ok().and_then(|l| l.parse::<u32>().ok()) else { return };
    let Some(list) = std::env::var_os("XSEMU_COMPILE_LIST") else { return };
    if std::env::var_os("XSEMU_COMPILE_WORD3").is_none() {
        println!("XSEMU_COMPILE_WORD3 unset: the known build knows no V# word 3");
    }
    let list = std::fs::read_to_string(list).expect("the list");
    let mut all = std::collections::BTreeMap::new();
    for (n, path) in list.lines().filter(|l| !l.trim().is_empty()).enumerate() {
        let file = std::fs::read(path.trim()).expect("a capture");
        let programs = match programs(&file) {
            Ok(p) => p,
            Err(why) => {
                println!("#{n} unread: {}", why.chars().take(160).collect::<String>());
                continue;
            }
        };
        for (stage, native, params) in programs {
            let head = format!("#{n} {stage} {} dwords", native.code.len());
            let params = params.as_deref();
            let known = known(&native);
            let census = accesses::descriptor_census(&native, params, &Known::default())
                .and_then(|generic| Ok((generic, accesses::descriptor_census(&native, params, &known)?)));
            let (generic, specialized) = match census {
                Ok(c) => c,
                Err(why) => {
                    println!("{head} refused: {}", why.to_string().chars().take(160).collect::<String>());
                    continue;
                }
            };
            let mut totals = std::collections::BTreeMap::new();
            for (g, k) in generic.iter().zip(&specialized) {
                assert_eq!(g.at, k.at, "both builds list the same accesses");
                if level >= 2 {
                    println!(
                        "{head} b{} i{} {}: {}{} ({}); generic {}/{}, known {}/{}",
                        g.at.0,
                        g.at.1,
                        g.op,
                        g.reach.class(),
                        place(&g.reach),
                        g.shape,
                        g.cost.made,
                        g.cost.kept,
                        k.cost.made,
                        k.cost.kept
                    );
                }
                totals.entry((g.op, g.reach.class())).or_insert_with(Totals::default).add(g, k);
                all.entry((g.op, g.reach.class())).or_insert_with(Totals::default).add(g, k);
            }
            print_totals(&head, &totals);
        }
    }
    print_totals("all", &all);
}
