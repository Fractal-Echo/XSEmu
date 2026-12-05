//! A program in parts computes what it does whole: each compute capture (`.xsp`, `gpu.capture_shaders`) that
//! `XSEMU_COMPILE_LIST` names, one path a line, translated whole and cut into parts (`XSEMU_PARTS_PIECES`, `6,8`), with
//! the test dump of the first `XSEMU_PARTS_DUMP` (16) VGPRs it writes. Each runs two groups over a seeded title memory:
//! a table of raw V#s at the user data's addresses, each over the rest, which holds small integers and floats under 1,
//! so loads read and stores write memory the dispatch maps, and loop counts read from memory stay small.
//!
//! With `XSEMU_DISPATCH_HARDWARE` the parts run first on the first hardware adapter, which may refuse the whole
//! program; then the whole program runs on WARP, and each cut's parts on the GPU must match it within
//! `XSEMU_PARTS_ULPS` (4) units in the last place, and on WARP bit for bit, dump and memory. The whole program runs on
//! WARP again last: one that differs from itself (racing stores) fails the check, since nothing it's compared with holds.
//! Each run prints its seconds as it starts and ends. The captures never leave the machine:
//! the output names programs by their place in the list and their size.
//!
//! Ignored: run it by hand,
//! `XSEMU_COMPILE_LIST=list.txt cargo test --release -p xsemu-gpu --test parts_match -- --ignored --nocapture`.
#![cfg(windows)]

use std::time::Instant;

use xsemu_gpu::dispatch::{Bound, TitleMemory, Warp, hardware, warp};
use xsemu_gpu::xs::capture::Pipeline;
use xsemu_gpu::xs::serialized;
use xsemu_shader::binding::CODE_ADDRESS_DWORD;
use xsemu_shader::container::{NativeProgram, StageIo};
use xsemu_shader::ir::Program;
use xsemu_shader::ir::effects::{Reg, effects};
use xsemu_shader::isa::Operand;
use xsemu_shader::testing::CODE_ADDRESS;
use xsemu_shader::translate::split::{Split, translate_dumping};
use xsemu_shader::translate::{Known, translate_dumping_known};

const BASE: u64 = 0x1_0000;
const TABLE_BYTES: usize = 64 << 10;
const MEMORY_BYTES: usize = 1 << 20;
const RECORDS: u32 = 4096;
const WORD3: u32 = 0x3101_6FAC;
const GROUPS: u32 = 2;

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.into())
}

/// The seeded title memory: raw V#s, then small integers and floats under 1.
fn memory(seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let data = (MEMORY_BYTES - TABLE_BYTES) as u64 - u64::from(RECORDS);
    let mut words = Vec::with_capacity(MEMORY_BYTES / 4);
    while words.len() < TABLE_BYTES / 4 {
        let at = BASE + TABLE_BYTES as u64 + ((next() % data) & !15);
        words.extend([at as u32, (at >> 32) as u32, RECORDS, WORD3]);
    }
    while words.len() < MEMORY_BYTES / 4 {
        let r = next();
        words.push(if r & 1 == 0 { (r >> 8) as u32 & 15 } else { (((r >> 8) as u32 & 0xFF_FFFF) as f32 / 16_777_216.0).to_bits() });
    }
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// The user data: each SGPR pair an address in the table.
fn user_data(native: &NativeProgram) -> Vec<u32> {
    let StageIo::Cs(io) = &native.io else { return Vec::new() };
    let mut b0: Vec<u32> = (0..u32::from(io.user_sgprs()))
        .map(|i| if i % 2 == 0 { (BASE + u64::from(i) * 128) as u32 } else { (BASE >> 32) as u32 })
        .collect();
    b0.resize(CODE_ADDRESS_DWORD as usize, 0);
    b0.extend([CODE_ADDRESS as u32, (CODE_ADDRESS >> 32) as u32]);
    b0
}

/// The first `most` VGPRs `native` writes.
fn written(native: &NativeProgram, most: usize) -> Vec<Operand> {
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
    regs.into_iter().take(most).map(Operand::Vgpr).collect()
}

/// A run's dump and the title memory after it.
type Ran = (Vec<u32>, Vec<u8>);

struct Setup {
    user_data: Vec<u32>,
    memory: Vec<u8>,
    out_bytes: usize,
}

impl Setup {
    fn run(&self, device: &Warp, parts: &[&[u8]], group_bytes: u64) -> Result<Ran, String> {
        let memory = [TitleMemory { address: BASE, bytes: &self.memory }];
        let groups = [GROUPS, 1, 1];
        let (dump, mut ranges) = match parts {
            [whole] => device.run_bound(whole, &self.user_data, &memory, Bound::default(), self.out_bytes, groups)?,
            _ => device.run_split(parts, group_bytes, &self.user_data, &memory, Bound::default(), self.out_bytes, groups)?,
        };
        Ok((dump, ranges.pop().unwrap_or_default()))
    }

    fn run_split(&self, device: &Warp, split: &Split) -> Result<Ran, String> {
        let parts: Vec<&[u8]> = split.parts.iter().map(|t| &t.container[..]).collect();
        self.run(device, &parts, split.group_bytes())
    }
}

/// `f`, its seconds printed under `what` as it starts and ends.
fn timed<T>(what: &str, f: impl FnOnce() -> T) -> T {
    println!("  {what}: running");
    let t = Instant::now();
    let r = f();
    println!("  {what}: {:.1} s", t.elapsed().as_secs_f64());
    r
}

/// Dwords of `a` and `b` that differ, and of those, the ones further apart than `ulps` read as floats.
fn differ(a: &[u32], b: &[u32], ulps: u32) -> (usize, usize) {
    let far = |x: u32, y: u32| {
        let (fx, fy) = (f32::from_bits(x), f32::from_bits(y));
        if fx.is_nan() && fy.is_nan() || fx == fy {
            return false;
        }
        let key = |v: u32| if v >> 31 == 0 { i64::from(v) } else { -i64::from(v & 0x7FFF_FFFF) };
        key(x).abs_diff(key(y)) > u64::from(ulps)
    };
    let pairs = || a.iter().zip(b).filter(|(x, y)| x != y);
    (pairs().count() + a.len().abs_diff(b.len()), pairs().filter(|(x, y)| far(**x, **y)).count() + a.len().abs_diff(b.len()))
}

fn words(bytes: &[u8]) -> Vec<u32> {
    bytes.as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect()
}

#[test]
#[ignore = "needs captures: compares programs in parts with the whole on WARP and a GPU"]
fn captured_programs_in_parts_compute_what_the_whole_does() {
    let list = std::env::var("XSEMU_COMPILE_LIST").expect("XSEMU_COMPILE_LIST names the captures");
    let pieces: Vec<usize> = env("XSEMU_PARTS_PIECES", "6,8").split(',').filter_map(|p| p.trim().parse().ok()).collect();
    let most: usize = env("XSEMU_PARTS_DUMP", "16").parse().unwrap_or(16);
    let ulps: u32 = env("XSEMU_PARTS_ULPS", "4").parse().unwrap_or(4);
    let warp = warp().expect("WARP");
    let gpu = std::env::var_os("XSEMU_DISPATCH_HARDWARE").map(|_| hardware().expect("a hardware adapter"));
    let mut failures = Vec::new();
    for (n, path) in std::fs::read_to_string(list).expect("the list").lines().map(str::trim).filter(|l| !l.is_empty()).enumerate() {
        let file = std::fs::read(path).expect("a capture");
        let Ok(Pipeline::Compute { registers, metadata, code }) = Pipeline::decode(&file) else { continue };
        let native = match serialized::compute(registers, metadata, code) {
            Ok(native) => native,
            Err(e) => {
                println!("#{n}: not a program: {e}");
                continue;
            }
        };
        let StageIo::Cs(io) = &native.io else { continue };
        let name = format!("#{n} ({} dw)", native.code.len());
        let dump = written(&native, most);
        let threads = io.threads.iter().product::<u32>();
        let setup =
            Setup { user_data: user_data(&native), memory: memory(n as u64 + 1), out_bytes: (GROUPS * threads) as usize * dump.len() * 4 };
        let whole = match translate_dumping_known(&native, &dump, &Known::default()) {
            Ok(t) => t,
            Err(e) => {
                println!("{name}: refused by the translator: {e}");
                continue;
            }
        };
        let splits: Vec<Split> = pieces
            .iter()
            .filter_map(|&p| {
                translate_dumping(&native, &dump, &Known::default(), p)
                    .map_err(|e| println!("{name} in {p} parts: refused by the translator: {e}"))
                    .ok()
            })
            .collect();
        let label = |split: &Split, device: &Warp| {
            let sizes: Vec<usize> = split.parts.iter().map(|t| t.container.len() >> 10).collect();
            format!("{name} in {} parts ({sizes:?} KiB) on {}", split.parts.len(), device.caps.adapter)
        };
        let on_gpu: Vec<Result<Ran, String>> = match gpu {
            Some(gpu) => splits.iter().map(|split| timed(&label(split, gpu), || setup.run_split(gpu, split))).collect(),
            None => Vec::new(),
        };
        let reference = match timed(&format!("{name} whole on WARP"), || setup.run(warp, &[&whole.container], 0)) {
            Ok(ran) => ran,
            Err(e) => {
                println!("{name}: whole on WARP: {e}");
                continue;
            }
        };
        let nonzero = reference.0.iter().filter(|&&w| w != 0).count();
        let changed = words(&reference.1).iter().zip(words(&setup.memory)).filter(|(a, b)| *a != b).count();
        println!("{name}: whole on WARP: {nonzero} of {} dump dwords nonzero, {changed} memory dwords written", reference.0.len());
        let mut compare = |at: String, ran: Result<Ran, String>, exact: bool| match ran {
            Ok(ran) => {
                let (d, df) = differ(&ran.0, &reference.0, ulps);
                let (m, mf) = differ(&words(&ran.1), &words(&reference.1), ulps);
                println!("  {at}: dump {d} differ ({df} far), memory {m} differ ({mf} far)");
                if if exact { d + m > 0 } else { df + mf > 0 } {
                    failures.push(at);
                }
            }
            Err(e) => {
                println!("  {at}: {}", e.chars().take(200).collect::<String>());
                failures.push(at);
            }
        };
        for (split, ran) in splits.iter().zip(on_gpu) {
            compare(label(split, gpu.expect("runs on the GPU")), ran, false);
        }
        for split in &splits {
            let at = label(split, warp);
            let ran = timed(&at, || setup.run_split(warp, split));
            compare(at, ran, true);
        }
        match timed(&format!("{name} whole on WARP again"), || setup.run(warp, &[&whole.container], 0)) {
            Ok(again) if again == reference => {}
            again => {
                println!(
                    "{name}: whole on WARP differs from itself ({}): the comparisons above may not hold",
                    again.map_or_else(|e| e, |_| "racing stores?".into())
                );
                failures.push(format!("{name}: whole on WARP differs from itself"));
            }
        }
    }
    assert!(failures.is_empty(), "{} runs in parts differ from the whole:\n{}", failures.len(), failures.join("\n"));
}
