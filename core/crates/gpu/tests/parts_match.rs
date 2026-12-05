//! A program in parts computes what it does whole: each compute capture (`.xsp`, `gpu.capture_shaders`) that
//! `XSEMU_COMPILE_LIST` names, one path a line, translated whole and cut into parts (`XSEMU_PARTS_PIECES`, `6,8`), with
//! the test dump of the first `XSEMU_PARTS_DUMP` (16) VGPRs it writes. Each runs two groups over a seeded title memory
//! (a table of raw V#s over the rest, which holds values of one kind) and seeded user data: of `XSEMU_PARTS_SEARCH` (256)
//! seeds, the one under which the reference interpreter runs the most of the program's instructions.
//!
//! The reference interpreter (`xsemu_shader::testing::reference`) drives that search, and its dump and memory are
//! printed against each run. The check itself is on one device at a time: the first hardware adapter with
//! `XSEMU_DISPATCH_HARDWARE` (and WARP too with `XSEMU_PARTS_WARP`, else WARP alone, which takes minutes to compile
//! programs of this size). Each cut's parts must match the whole program on that device, or where the host refuses
//! the whole program, the first cut it takes: dump and memory dwords, floats within `XSEMU_PARTS_ULPS` (4) units in the
//! last place. The reference reads a T# from memory where the host reads its view, so against the reference only
//! programs whose path takes no image agree. Parts the host refuses (0x8007000E) are reported, not failed. Each
//! capture's line says how many of its instructions the reference ran, which bounds what the comparison covers.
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

/// How a seed fills title memory and the user data: the table's V#s (word 3, record count and stride), the rest's values and
/// what each user SGPR holds. [`Env::of`] picks each from the seed, so a search over seeds finds one that takes the
/// program furthest (the reference's instruction count).
#[derive(Clone, Copy, Debug)]
struct Env {
    seed: u64,
    word3: u32,
    records: u32,
    stride: u32,
    fill: u8,
    user: u8,
}

impl Env {
    fn of(seed: u64) -> Env {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let word3 = [WORD3, 0x3101_4FAC, 0x3004_DFAC, 0x2_7FAC][(r.next() % 4) as usize];
        let records = [RECORDS, 64, 1 << 20, u32::MAX][(r.next() % 4) as usize];
        let stride = [0, 4, 8, 16][(r.next() % 4) as usize];
        Env { seed, word3, records, stride, fill: (r.next() % 6) as u8, user: (r.next() % 4) as u8 }
    }

    /// The table of V#s over the rest of memory, then the rest: small integers and floats under 1, bytes, ones,
    /// 1.0, wide integers or floats up to 1024 by `fill`.
    fn memory(&self) -> Vec<u8> {
        let mut r = Rng(self.seed | 1);
        let data = (MEMORY_BYTES - TABLE_BYTES) as u64 - 4096;
        let mut words = Vec::with_capacity(MEMORY_BYTES / 4);
        while words.len() < TABLE_BYTES / 4 {
            let at = BASE + TABLE_BYTES as u64 + ((r.next() % data) & !15);
            words.extend([at as u32, (at >> 32) as u32 | self.stride << 16, self.records, self.word3]);
        }
        while words.len() < MEMORY_BYTES / 4 {
            let x = r.next();
            let unit = ((x >> 8) as u32 & 0xFF_FFFF) as f32 / 16_777_216.0;
            words.push(match self.fill {
                0 if x & 1 == 0 => (x >> 8) as u32 & 15,
                0 => unit.to_bits(),
                1 => (x >> 8) as u32 & 0xFF,
                2 => u32::MAX,
                3 => 1.0f32.to_bits(),
                4 => (x >> 8) as u32,
                _ => (unit * 1024.0).to_bits(),
            });
        }
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// The user data: each SGPR pair an address in the table, each four a V# over it, small integers, or the table's
    /// address in each, by `user`; then the code's address.
    fn user_data(&self, native: &NativeProgram) -> Vec<u32> {
        let StageIo::Cs(io) = &native.io else { return Vec::new() };
        let at = |i: u32| BASE + u64::from(i) * 128;
        let mut b0: Vec<u32> = (0..u32::from(io.user_sgprs()))
            .map(|i| match self.user {
                0 if i % 2 == 0 => at(i) as u32,
                0 => (at(i) >> 32) as u32,
                1 => [at(i & !3) as u32, (at(i & !3) >> 32) as u32 | self.stride << 16, self.records, self.word3][(i % 4) as usize],
                2 => i % 8,
                _ => BASE as u32,
            })
            .collect();
        b0.resize(CODE_ADDRESS_DWORD as usize, 0);
        b0.extend([CODE_ADDRESS as u32, (CODE_ADDRESS >> 32) as u32]);
        b0
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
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

/// What a run is compared with: dump and memory dwords, `None` where nothing is expected.
type Expected = (Vec<Option<u32>>, Vec<Option<u32>>);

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
        let search: u64 = env("XSEMU_PARTS_SEARCH", "256").parse().unwrap_or(256);
        let out_bytes = (GROUPS * threads) as usize * dump.len() * 4;
        let run_reference = |e: &Env, memory: &[(u64, Vec<u8>)], user_data: &[u32]| {
            reference::run(&reference::Dispatch {
                code: &native.code,
                wave: native.wave,
                pixel: None,
                got: None,
                threads,
                groups: GROUPS,
                user_data,
                dump: &dump,
                memory,
                lds_bytes: native.lds_bytes,
                compute: Some(io),
            })
            .map_err(|why| format!("{why} (seed {})", e.seed))
        };
        let found = timed(&format!("{name}: searching {search} seeds on the reference interpreter"), || {
            let mut best: Option<(Env, Setup, reference::Ran)> = None;
            let mut last = String::new();
            for seed in 1..=search.max(1) {
                let e = Env::of(seed * 7919 + n as u64);
                let setup = Setup { user_data: e.user_data(&native), memory: e.memory(), out_bytes };
                match run_reference(&e, &[(BASE, setup.memory.clone())], &setup.user_data) {
                    Ok(ran) if best.as_ref().is_none_or(|b| ran.visited > b.2.visited) => best = Some((e, setup, ran)),
                    Ok(_) => {}
                    Err(why) => last = why,
                }
            }
            best.ok_or(last)
        });
        let (e, setup, want) = match found {
            Ok((e, setup, want)) => (e, setup, Some(want)),
            Err(why) => {
                println!("{name}: the reference interpreter refused it: {why}");
                println!("  its operations: {}", operations(&native.code).0);
                unchecked += 1;
                let e = Env::of(n as u64 + 1);
                let setup = Setup { user_data: e.user_data(&native), memory: e.memory(), out_bytes };
                (e, setup, None)
            }
        };
        let want = want.map(|want| {
            let memory: Vec<Option<u32>> = want.memory.first().map(|m| words(m).into_iter().map(Some).collect()).unwrap_or_default();
            let defined = want.dump.iter().flatten().count();
            let written = words(&setup.memory).iter().zip(&memory).filter(|(a, b)| Some(**a) != **b).count();
            println!(
                "{name}: under {e:?} the reference runs {} of {} instructions, defines {defined} of {} dump dwords and writes {written} memory dwords",
                want.visited,
                operations(&native.code).1,
                want.dump.len()
            );
            if std::env::var_os("XSEMU_PARTS_HEAD").is_some() {
                let mut at = 0;
                for _ in 0..48 {
                    let Ok(inst) = decode(&native.code, at) else { break };
                    println!("    {at:5}: {inst}");
                    at += inst.words.max(1) as usize;
                }
            }
            (want.dump, memory)
        });
        let whole = translate_dumping_known(&native, &dump, &Known::default());
        let splits: Vec<Split> = pieces
            .iter()
            .filter_map(|&p| {
                translate_dumping(&native, &dump, &Known::default(), p)
                    .map_err(|e| println!("{name} in {p} parts: refused by the translator: {e}"))
                    .ok()
            })
            .collect();
        let some = |ran: &Ran| -> Expected { (ran.0.iter().copied().map(Some).collect(), words(&ran.1).into_iter().map(Some).collect()) };
        for &device in &devices {
            let mut baseline: Option<(String, Expected)> = None;
            let report = |at: &str, ran: &Ran, against: &str, (dump, memory): &Expected| {
                let ((d, df), (m, mf)) = (differ(&ran.0, dump, ulps), differ(&words(&ran.1), memory, ulps));
                println!("  {at} against {against}: dump {d} differ ({df} far), memory {m} differ ({mf} far)");
                df + mf
            };
            match &whole {
                Ok(whole) => {
                    let at = format!("{name} whole on {}", device.caps.adapter);
                    match timed(&at, || setup.run(device, &[&whole.container], 0)) {
                        Ok(ran) => {
                            if let Some(want) = &want {
                                report(&at, &ran, "the reference", want);
                            }
                            baseline = Some(("the whole".into(), some(&ran)));
                        }
                        Err(e) => println!("  {at}: {}", e.chars().take(160).collect::<String>()),
                    }
                }
                Err(e) => println!("  {name} whole: refused by the translator: {e}"),
            }
            for split in &splits {
                let sizes: Vec<usize> = split.parts.iter().map(|t| t.container.len() >> 10).collect();
                let at = format!("{name} in {} parts ({sizes:?} KiB) on {}", split.parts.len(), device.caps.adapter);
                match timed(&at, || setup.run_split(device, split)) {
                    Ok(ran) => {
                        if let Some(want) = &want {
                            report(&at, &ran, "the reference", want);
                        }
                        match &baseline {
                            Some((what, base)) => {
                                if report(&at, &ran, what, base) > 0 {
                                    failures.push(format!("{at} against {what}"));
                                }
                            }
                            None => baseline = Some((format!("{} parts", split.parts.len()), some(&ran))),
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
        "{} runs in parts differ from the whole program (or the first cut the host took) on the same device:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
