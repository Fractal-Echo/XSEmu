//! What pairs cost against halves on a real GPU (ZOR-781's condition 2): 64-lane compute programs that could run in
//! halves, each translated both ways with the test dump of the VGPRs it writes (so the host keeps all of its work),
//! timed with GPU timestamps on the first high-performance adapter. The generated programs of the dispatch tests come
//! first; `XSEMU_LAYOUT_CORPUS` adds the loop-free ones found in the files of a folder, which never leave the machine:
//! the output names programs by their place in the run and their size, nothing else. With no title memory and zero
//! user data, a census program's loads read 0 and its stores are dropped.
//!
//! Ignored: run it by hand on a machine with a GPU,
//! `cargo test --release -p xsemu-gpu --test layout_cost -- --ignored --nocapture`. `XSEMU_LAYOUT_LIMIT` caps the
//! programs (24), `XSEMU_LAYOUT_GROUPS` sets the groups per dispatch (4096).
#![cfg(windows)]

use std::collections::HashSet;
use std::path::Path;

use xsemu_gpu::dispatch::{Warp, hardware};
use xsemu_shader::container::native::NativeProgram;
use xsemu_shader::container::{Dxbc, HwStage, Shader, StageIo, Wave};
use xsemu_shader::ir::Program;
use xsemu_shader::ir::effects::{Reg, effects};
use xsemu_shader::isa::Operand;
use xsemu_shader::testing::suite;
use xsemu_shader::translate::{Layout, layout, translate_dumping, translate_dumping_in_pairs};

fn env(name: &str, default: u32) -> u32 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Every file under `dir`.
fn files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// The 64-lane compute programs embedded in the files under `dir` that run in halves and have no loops, each once, and
/// how many of each kind there were.
fn corpus(dir: &Path) -> (Vec<NativeProgram>, String) {
    let mut paths = Vec::new();
    files(dir, &mut paths);
    paths.sort();
    let (mut seen, mut out) = (HashSet::new(), Vec::new());
    let (mut w64, mut built, mut halves) = (0, 0, 0);
    for path in paths {
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let mut at = 0;
        while let Some(found) = bytes[at..].windows(4).position(|w| w == b"DXBC") {
            at += found;
            let Ok(dxbc) = Dxbc::parse(&bytes[at..]) else {
                at += 4;
                continue;
            };
            at += dxbc.bytes.len().max(4);
            let Ok(shader) = Shader::parse(dxbc.bytes) else { continue };
            for native in shader.native {
                if native.stage != HwStage::Cs || native.wave != Wave::W64 || !seen.insert(native.code.clone()) {
                    continue;
                }
                w64 += 1;
                let Ok(program) = Program::build(&native.code, native.stage, native.wave) else { continue };
                built += 1;
                if layout(&program) != Layout::Halves {
                    continue;
                }
                halves += 1;
                if program.loops().is_empty() {
                    out.push(native);
                }
            }
        }
    }
    let stats = format!("{w64} distinct 64-lane compute programs, {built} in blocks, {halves} of them in halves, {} loop-free", out.len());
    (out, stats)
}

/// The VGPRs `native` writes, at most 32.
fn written(native: &NativeProgram) -> Vec<Operand> {
    let Ok(program) = Program::build(&native.code, native.stage, native.wave) else { return Vec::new() };
    let mut regs: Vec<u8> = program
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .flat_map(|i| effects(i, native.wave).writes)
        .filter_map(|r| if let Reg::V(n) = r { Some(n) } else { None })
        .collect();
    regs.sort_unstable();
    regs.dedup();
    regs.into_iter().take(32).map(Operand::Vgpr).collect()
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// The median GPU times of `a` and `b`, in microseconds: five rounds of nine repeats each, taking turns, so a change
/// in the GPU's clocks falls on both.
fn time(runner: &Warp, a: &[u8], b: &[u8], user_sgprs: usize, out_bytes: usize, groups: u32) -> Result<(f64, f64), String> {
    let user = vec![0; user_sgprs];
    let (mut ta, mut tb) = (Vec::new(), Vec::new());
    for _ in 0..5 {
        ta.extend(runner.time(a, &user, &[], out_bytes, [groups, 1, 1], 9)?);
        tb.extend(runner.time(b, &user, &[], out_bytes, [groups, 1, 1], 9)?);
    }
    Ok((median(ta), median(tb)))
}

#[test]
#[ignore = "measures on a real GPU; run by hand"]
fn pairs_against_halves() {
    let runner = hardware().expect("a hardware adapter that runs shader model 6.6 with 32-lane waves");
    let (limit, groups) = (env("XSEMU_LAYOUT_LIMIT", 24) as usize, env("XSEMU_LAYOUT_GROUPS", 4096));
    eprintln!("adapter: {}; {groups} groups a dispatch", runner.caps.adapter);
    let mut programs: Vec<(String, NativeProgram, Vec<Operand>)> = suite()
        .into_iter()
        .filter(|c| c.wave == Wave::W64 && c.layout() == Some(Layout::Halves))
        .map(|c| (format!("generated {}", c.name), c.native(), c.dump.clone()))
        .collect();
    if let Some(dir) = std::env::var_os("XSEMU_LAYOUT_CORPUS") {
        let (found, stats) = corpus(Path::new(&dir));
        eprintln!("corpus: {stats}");
        programs.extend(found.into_iter().enumerate().map(|(i, n)| {
            let dump = written(&n);
            (format!("corpus #{i}"), n, dump)
        }));
    }
    let mut ratios = Vec::new();
    for (name, native, dump) in programs.into_iter().take(limit) {
        let StageIo::Cs(io) = &native.io else { continue };
        let threads = io.threads.iter().product::<u32>() as usize;
        let (halves, pairs) = match (translate_dumping(&native, &dump), translate_dumping_in_pairs(&native, &dump)) {
            (Ok(h), Ok(p)) => (h, p),
            (h, p) => {
                eprintln!("{name}: not translated ({:?}, {:?})", h.err(), p.err());
                continue;
            }
        };
        let out_bytes = groups as usize * threads * dump.len().max(1) * 4;
        let user = usize::from(io.user_sgprs());
        match time(runner, &halves.container, &pairs.container, user, out_bytes, groups) {
            Ok((h, p)) => {
                ratios.push(p / h);
                eprintln!(
                    "{name}: {} dwords, {threads} threads, {} VGPRs dumped: halves {h:.1} us, pairs {p:.1} us, pairs/halves {:.2}; DXIL {} / {} bytes",
                    native.code.len(),
                    dump.len(),
                    p / h,
                    halves.container.len(),
                    pairs.container.len()
                );
            }
            Err(e) => eprintln!("{name}: {e}"),
        }
    }
    assert!(!ratios.is_empty(), "nothing was timed");
    let geomean = (ratios.iter().map(|r| r.ln()).sum::<f64>() / ratios.len() as f64).exp();
    let max = ratios.iter().copied().fold(f64::MIN, f64::max);
    eprintln!("pairs/halves over {} programs: geometric mean {geomean:.2}, max {max:.2}", ratios.len());
}
