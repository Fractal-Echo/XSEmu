//! A program in parts computes what it does whole: each compute capture (`.xsp`, `gpu.capture_shaders`) that
//! `XSEMU_COMPILE_LIST` names, one path a line, translated whole and cut into parts (`XSEMU_PARTS_PIECES`, `6,8`), with
//! the test dump of the first `XSEMU_PARTS_DUMP` (16) VGPRs it writes. Each runs two groups over a seeded title memory:
//! a table of raw V#s at the user data's addresses, each over the rest, which holds small integers and floats under 1,
//! so loads read and stores write memory the dispatch maps, and loop counts read from memory stay small.
//!
//! The reference interpreter (`xsemu_shader::testing::reference`) runs each over the same memory; then, on the first
//! hardware adapter with `XSEMU_DISPATCH_HARDWARE` (and on WARP too with `XSEMU_PARTS_WARP`, else WARP alone), the
//! whole program, which the GPU may refuse, and each cut's parts. Dump and memory dwords are compared with the
//! reference's, floats within `XSEMU_PARTS_ULPS` (4) units in the last place, and a cut fails where its parts differ
//! from the reference in more dwords than the whole program does on that device (in any, where the whole is refused);
//! parts the host refuses (0x8007000E) are reported, not failed. Each capture's line says how many of its
//! instructions the reference ran, which bounds what the comparison covers.
//! WARP takes minutes to compile programs of this size, so it's opt-in.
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
use xsemu_shader::isa::{Operand, decode};
use xsemu_shader::testing::{CODE_ADDRESS, reference};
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

/// Dwords that differ from the reference's, and of those, the ones further apart than `ulps` read as floats; a
/// dword the reference leaves undefined (`None`) is not compared.
fn differ(got: &[u32], want: &[Option<u32>], ulps: u32) -> (usize, usize) {
    let far = |x: u32, y: u32| {
        let (fx, fy) = (f32::from_bits(x), f32::from_bits(y));
        if fx.is_nan() && fy.is_nan() || fx == fy {
            return false;
        }
        let key = |v: u32| if v >> 31 == 0 { i64::from(v) } else { -i64::from(v & 0x7FFF_FFFF) };
        key(x).abs_diff(key(y)) > u64::from(ulps)
    };
    let short = got.len().abs_diff(want.len());
    let pairs = || got.iter().zip(want).filter_map(|(&x, y)| y.filter(|&y| y != x).map(|y| (x, y)));
    (pairs().count() + short, pairs().filter(|&(x, y)| far(x, y)).count() + short)
}

/// Each operation `code` holds, once, with its count; and its instructions.
fn operations(code: &[u32]) -> (String, usize) {
    let mut seen = std::collections::BTreeMap::new();
    let mut at = 0;
    while let Ok(inst) = decode(code, at) {
        *seen.entry(inst.op.name()).or_insert(0) += 1;
        at += inst.words.max(1) as usize;
    }
    (seen.iter().map(|(op, n)| format!("{op} {n}")).collect::<Vec<_>>().join(", "), seen.values().sum())
}

fn words(bytes: &[u8]) -> Vec<u32> {
    bytes.as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect()
}

#[test]
#[ignore = "needs captures: compares programs in parts with the reference interpreter on a GPU"]
fn captured_programs_in_parts_compute_what_the_whole_does() {
    let list = std::env::var("XSEMU_COMPILE_LIST").expect("XSEMU_COMPILE_LIST names the captures");
    let pieces: Vec<usize> = env("XSEMU_PARTS_PIECES", "6,8").split(',').filter_map(|p| p.trim().parse().ok()).collect();
    let most: usize = env("XSEMU_PARTS_DUMP", "16").parse().unwrap_or(16);
    let ulps: u32 = env("XSEMU_PARTS_ULPS", "4").parse().unwrap_or(4);
    let mut devices: Vec<&Warp> = Vec::new();
    if std::env::var_os("XSEMU_DISPATCH_HARDWARE").is_some() {
        devices.push(hardware().expect("a hardware adapter"));
    }
    if devices.is_empty() || std::env::var_os("XSEMU_PARTS_WARP").is_some() {
        devices.push(warp().expect("WARP"));
    }
    let (mut failures, mut unchecked) = (Vec::new(), 0);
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
        let memory = [(BASE, setup.memory.clone())];
        let dispatch = reference::Dispatch {
            code: &native.code,
            wave: native.wave,
            pixel: None,
            got: None,
            threads,
            groups: GROUPS,
            user_data: &setup.user_data,
            dump: &dump,
            memory: &memory,
            lds_bytes: native.lds_bytes,
            compute: Some(io),
        };
        let want = match timed(&format!("{name} on the reference interpreter"), || reference::run(&dispatch)) {
            Ok(ran) => ran,
            Err(e) => {
                println!("{name}: the reference interpreter refused it: {e}");
                println!("  its operations: {}", operations(&native.code).0);
                unchecked += 1;
                continue;
            }
        };
        let want_memory: Vec<Option<u32>> = want.memory.first().map(|m| words(m).into_iter().map(Some).collect()).unwrap_or_default();
        let defined = want.dump.iter().flatten().count();
        let written = words(&setup.memory).iter().zip(&want_memory).filter(|(a, b)| Some(**a) != **b).count();
        let instructions = operations(&native.code).1;
        println!(
            "{name}: the reference runs {} of {instructions} instructions, defines {defined} of {} dump dwords and writes {written} memory dwords",
            want.visited,
            want.dump.len()
        );
        let whole = translate_dumping_known(&native, &dump, &Known::default());
        let splits: Vec<Split> = pieces
            .iter()
            .filter_map(|&p| {
                translate_dumping(&native, &dump, &Known::default(), p)
                    .map_err(|e| println!("{name} in {p} parts: refused by the translator: {e}"))
                    .ok()
            })
            .collect();
        for &device in &devices {
            let compare = |ran: &Ran| (differ(&ran.0, &want.dump, ulps), differ(&words(&ran.1), &want_memory, ulps));
            let mut baseline = None;
            match &whole {
                Ok(whole) => match timed(&format!("{name} whole on {}", device.caps.adapter), || setup.run(device, &[&whole.container], 0))
                {
                    Ok(ran) => {
                        let ((d, df), (m, mf)) = compare(&ran);
                        println!("  {name} whole on {}: dump {d} differ ({df} far), memory {m} differ ({mf} far)", device.caps.adapter);
                        baseline = Some(df + mf);
                    }
                    Err(e) => println!("  {name} whole on {}: {}", device.caps.adapter, e.chars().take(160).collect::<String>()),
                },
                Err(e) => println!("  {name} whole: refused by the translator: {e}"),
            }
            for split in &splits {
                let sizes: Vec<usize> = split.parts.iter().map(|t| t.container.len() >> 10).collect();
                let at = format!("{name} in {} parts ({sizes:?} KiB) on {}", split.parts.len(), device.caps.adapter);
                match timed(&at, || setup.run_split(device, split)) {
                    Ok(ran) => {
                        let ((d, df), (m, mf)) = compare(&ran);
                        println!("  {at}: dump {d} differ ({df} far), memory {m} differ ({mf} far)");
                        if df + mf > baseline.unwrap_or(0) {
                            failures.push(at);
                        }
                    }
                    Err(e) if e.contains("0x8007000E") => println!("  {at}: refused by the host"),
                    Err(e) => {
                        println!("  {at}: {}", e.chars().take(200).collect::<String>());
                        failures.push(at);
                    }
                }
            }
        }
    }
    println!("{unchecked} captures the reference interpreter couldn't run");
    assert!(
        failures.is_empty(),
        "{} runs in parts differ from the reference more than the whole does:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
