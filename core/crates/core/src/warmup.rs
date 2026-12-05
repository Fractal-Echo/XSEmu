//! `xsemu-core warm-up`: a title's pipelines built before it runs, so its first minutes of play compile none
//! (docs/core/ARCHITECTURE.md section 7). It reads the title's pipeline record (`xsemu_gpu::xs::record`: each pipeline
//! a run bound, in the order it first did, with what its build translated) and builds each one as that run did,
//! outside the game, on threads of its own: translated into the translation cache, compiled into the compiled-pipeline
//! cache, both in the sandbox the runs use. A pipeline either cache already holds costs a lookup, so a warm-up stopped
//! part way goes on where it stopped when run again, and pipelines that come out the same are compiled once. With
//! `--progress-json` it speaks the launcher's warm-up lines on stdout (docs/launcher-protocol.md, "Warm-up") and takes
//! `{"cmd":"cancel"}` (or the end of stdin) as a cancel: no more builds start, the running ones finish and it exits with
//! code 4.

use std::io::BufRead;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde_json::json;

/// The exit code of a warm-up cancelled with builds left; 3 refuses one beside another Core, 2 is no GPU.
pub const CANCELLED: u8 = 4;
#[cfg(windows)]
pub const ANOTHER_CORE: u8 = 3;
#[cfg(windows)]
pub const NO_DEVICE: u8 = 2;

#[cfg(windows)]
/// Compile threads when none are asked for, at most the PC's hardware threads. On the RTX 3080 (33 pipelines,
/// 2026-12-05): 518 s on one thread, 186 s on 4, 157 s on 8, each compile 15.7, 17.4 and 18.9 s on average; the same
/// 33 split over 4 or 8 processes cost each compile the same (17.8 and 17.5 s), so threads, which share one queue,
/// win. The compile memory gate holds the large ones back when RAM runs short.
pub const DEFAULT_THREADS: usize = 8;

#[cfg(windows)]
/// DXIL bytes from which a compile counts among the giants the progress lines name.
const GIANT_DXIL: usize = 1 << 20;

/// A pass's counters, shared by its threads.
#[derive(Default)]
pub struct Counts {
    /// Pipelines of the phase whose build ended, whatever it came to.
    pub done: AtomicU64,
    pub failed: AtomicU64,
    /// Compiled now, found compiled in the pipeline cache, the same as one built before in this pass, and tracing rays
    /// with `gpu.raytracing` off.
    pub compiled: AtomicU64,
    pub kept: AtomicU64,
    pub same: AtomicU64,
    pub rays_off: AtomicU64,
    pub in_flight: AtomicU64,
    pub giants: AtomicU64,
    /// Milliseconds the driver compiles took, summed over the threads.
    pub compile_ms: AtomicU64,
}

fn get(n: &AtomicU64) -> u64 {
    n.load(Ordering::Relaxed)
}

/// The phase of the launcher's list this warm-up runs: the pipelines a run bound.
pub const BOUND: &str = "bound";

pub fn start_line(total: u64, full: bool, threads: usize) -> String {
    json!({"ev": "warmup_start", "total": total, "full": full, "threads": threads}).to_string()
}

/// A progress line: `counts` of `phase`, `total` pipelines in it, `secs` since it started.
pub fn progress_line(phase: &str, counts: &Counts, total: u64, secs: f64, ram_free_mb: Option<u64>, paused_for_ram: bool) -> String {
    let done = get(&counts.done);
    let rate = if secs > 0.0 { done as f64 / secs } else { 0.0 };
    let mut line = json!({
        "ev": "warmup_progress",
        "done": done,
        "total": total,
        "keys_per_s": (rate * 10.0).round() / 10.0,
        "giants_compiling": get(&counts.giants),
        "in_flight": get(&counts.in_flight),
        "failed": get(&counts.failed),
        "phase": phase,
        "paused_for_ram": paused_for_ram,
    });
    if rate > 0.0 {
        line["eta_s"] = json!((total.saturating_sub(done) as f64 / rate).round() as u64);
    }
    if let Some(mb) = ram_free_mb {
        line["ram_free_mb"] = json!(mb);
    }
    line.to_string()
}

/// The last line: what the pass built, whether it ran out its list, and its exit code.
pub fn done_line(counts: &Counts, total: u64, secs: f64, cancelled: bool) -> String {
    let left = total.saturating_sub(get(&counts.done));
    let built = get(&counts.compiled) + get(&counts.kept) + get(&counts.same);
    json!({
        "ev": "warmup_done",
        "built": built,
        "failed": get(&counts.failed),
        "left": left,
        "too_big": 0,
        "took_s": (secs * 10.0).round() / 10.0,
        "complete": left == 0,
        "cancelled": cancelled && left > 0,
        "code": if cancelled && left > 0 { CANCELLED } else { 0 },
        "compiled": get(&counts.compiled),
        "kept": get(&counts.kept),
        "same": get(&counts.same),
        "rays_off": get(&counts.rays_off),
    })
    .to_string()
}

pub fn error_line(message: &str) -> String {
    json!({"ev": "error", "message": message}).to_string()
}

/// Whether the launcher's line is a cancel.
fn is_cancel(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line).is_ok_and(|v| v["cmd"] == "cancel")
}

/// Sets `cancel` when `input` gives a cancel line or ends.
pub fn watch(input: impl BufRead, cancel: &AtomicBool) {
    for line in input.lines() {
        match line {
            Ok(l) if !is_cancel(&l) => continue,
            _ => break,
        }
    }
    cancel.store(true, Ordering::Relaxed);
}

/// A one-line account of a pass for stderr.
pub fn summary(counts: &Counts, total: u64, secs: f64) -> String {
    format!(
        "{} of {total} recorded pipelines in {secs:.1} s: {} compiled ({:.1} s of driver compiles), {} already compiled, {} the same as \
         another, {} tracing rays with gpu.raytracing off, {} failed",
        get(&counts.done),
        get(&counts.compiled),
        get(&counts.compile_ms) as f64 / 1e3,
        get(&counts.kept),
        get(&counts.same),
        get(&counts.rays_off),
        get(&counts.failed)
    )
}

#[cfg(windows)]
/// Prints `line` to stdout with `--progress-json`, else its account to stderr.
fn say(json_out: bool, line: &str, human: impl FnOnce() -> String) {
    if json_out {
        println!("{line}");
    } else {
        eprintln!("xsemu-core: warm-up: {}", human());
    }
}

#[cfg(windows)]
pub fn run(opts: &crate::cli::WarmUpOptions) -> std::process::ExitCode {
    use std::process::ExitCode;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use xsemu_gpu::xs::record::Record;
    use xsemu_gpu::xs::warm::{Built, Warmer};
    use xsemu_settings::Store;
    use xsemu_telemetry::Owner;
    use xsemu_telemetry::alloc::owner_scope;
    use xsemu_telemetry::sampler::{self, Sampler};
    use xsemu_telemetry::thread::{Role, spawn};

    let json_out = opts.progress_json;
    let started = Instant::now();
    let fail = |code: u8, message: String| {
        say(json_out, &error_line(&message), || message.clone());
        ExitCode::from(code)
    };
    let nothing = |why: &str| {
        let counts = Counts::default();
        say(json_out, &start_line(0, opts.full, 0), || why.to_string());
        say(json_out, &done_line(&counts, 0, 0.0, false), String::new);
        ExitCode::SUCCESS
    };
    let Some(game) = &opts.game else { return nothing("no game folder given: nothing to warm up") };
    if let Some(pid) = other_core() {
        return fail(ANOTHER_CORE, format!("another XSEmu Core is running (xsemu-core.exe {pid})"));
    }
    let store = match Store::new(crate::all_settings()) {
        Ok(s) => s,
        Err(e) => return fail(1, e.to_string()),
    };
    if let Some(path) = &opts.settings {
        match std::fs::read_to_string(path) {
            Ok(text) => store.load_toml(&text).iter().for_each(|p| eprintln!("xsemu-core: {p}")),
            Err(e) => eprintln!("xsemu-core: settings file {}: {e}", path.display()),
        }
    }
    let on = |id: &str| store.key::<bool>(id).map(|k| store.get(k)).unwrap_or(false);
    if !on("gpu.shader_cache") {
        return nothing("gpu.shader_cache is off, so a run reads no cache a warm-up could fill");
    }
    let sandbox = match crate::app::sandbox_of(opts.sandbox.as_deref()) {
        Ok(s) => s,
        Err(e) => return fail(1, e.to_string()),
    };
    let package = match xsemu_loader::Package::open(game) {
        Ok(p) => p,
        Err(e) => return fail(1, e.to_string()),
    };
    let Some(id) = package.folder_id() else { return nothing("the package names no title id to keep a record under") };
    let record_scope = owner_scope(Owner::GpuObjects);
    let record = match Record::read(&xsemu_gpu::xs::record::path(&sandbox, id)) {
        Ok(r) => r,
        Err(e) => return fail(1, format!("the pipeline record: {e}")),
    };
    drop(record_scope);
    if record.pipelines.is_empty() {
        return nothing("the title has no pipeline record yet: one run of it records what it builds");
    }
    let _sampler = Sampler::start(|| Duration::from_secs(1));
    let gpu = match xsemu_gpu::device::Gpu::new(opts.warp) {
        Ok(g) => g,
        Err(e) => return fail(NO_DEVICE, format!("no D3D12 device: {e}")),
    };
    let caches = std::path::absolute(sandbox.join("xsemu-shader-cache"))
        .and_then(|f| xsemu_shader::cache::set_folder(Some(f)))
        .and_then(|()| std::path::absolute(sandbox.join("xsemu-pipeline-cache")))
        .and_then(|f| xsemu_gpu::xs::pipeline_cache::set_folder(Some(f), &gpu.driver_identity()));
    if let Err(e) = caches {
        return fail(1, format!("the caches: {e}"));
    }
    let warmer = match Warmer::new(gpu, on("gpu.raytracing"), &record) {
        Ok(w) => Arc::new(w),
        Err(hr) => return fail(NO_DEVICE, format!("the console device: {hr:#010x}")),
    };
    eprintln!(
        "xsemu-core: warm-up: {} recorded pipelines of {} programs, {} of {} static samplers placed where the record says{}",
        record.pipelines.len(),
        record.programs.len(),
        warmer.samplers_placed,
        record.samplers.len(),
        match record.unreadable {
            0 => String::new(),
            n => format!(", {n} entries another version of the Core wrote skipped"),
        }
    );

    let threads = if opts.threads == 0 { DEFAULT_THREADS.min(xsemu_gpu::xs::compile::hardware_threads()) } else { opts.threads };
    let total = record.pipelines.len() as u64;
    let pipelines = Arc::new(record.pipelines);
    say(json_out, &start_line(total, opts.full, threads), || format!("{total} pipelines on {threads} threads"));
    let cancel = Arc::new(AtomicBool::new(false));
    if json_out {
        let cancel = cancel.clone();
        let _ = spawn("warm-up-stdin", Role::Io, move || watch(std::io::stdin().lock(), &cancel));
    }
    let counts = Arc::new(Counts::default());
    let next = Arc::new(AtomicU64::new(0));
    let keys = Arc::new(Mutex::new(std::collections::HashSet::new()));
    let said = Arc::new(AtomicU64::new(0));
    let phase_started = Instant::now();
    let workers: Vec<_> = (0..threads)
        .filter_map(|k| {
            let (warmer, pipelines, counts, next, keys, cancel, said) =
                (warmer.clone(), pipelines.clone(), counts.clone(), next.clone(), keys.clone(), cancel.clone(), said.clone());
            spawn(&format!("warm-up-{k}"), Role::ShaderCompile, move || {
                let _scope = owner_scope(Owner::GpuObjects);
                while !cancel.load(Ordering::Relaxed) {
                    let n = next.fetch_add(1, Ordering::Relaxed) as usize;
                    let Some(p) = pipelines.get(n) else { break };
                    let outcome = warmer.translate(p).and_then(|t| match t {
                        Err(built) => Ok(Some(built)),
                        Ok(t) if !keys.lock().unwrap_or_else(|e| e.into_inner()).insert(t.key) => Ok(None),
                        Ok(t) => {
                            let giant = t.dxil >= GIANT_DXIL;
                            counts.in_flight.fetch_add(1, Ordering::Relaxed);
                            counts.giants.fetch_add(u64::from(giant), Ordering::Relaxed);
                            let built = warmer.compile(t, &cancel);
                            counts.giants.fetch_sub(u64::from(giant), Ordering::Relaxed);
                            counts.in_flight.fetch_sub(1, Ordering::Relaxed);
                            built.map(Some)
                        }
                    });
                    match outcome {
                        Ok(Some(Built::Cancelled)) => break,
                        Ok(None) => counts.same.fetch_add(1, Ordering::Relaxed),
                        Ok(Some(Built::Kept)) => counts.kept.fetch_add(1, Ordering::Relaxed),
                        Ok(Some(Built::RaysOff)) => counts.rays_off.fetch_add(1, Ordering::Relaxed),
                        Ok(Some(Built::Compiled { ms, .. })) => {
                            counts.compile_ms.fetch_add(ms as u64, Ordering::Relaxed);
                            counts.compiled.fetch_add(1, Ordering::Relaxed)
                        }
                        Err(why) => {
                            if said.fetch_add(1, Ordering::Relaxed) < 20 {
                                eprintln!("xsemu-core: warm-up: recorded pipeline {n}: {why}");
                            }
                            counts.failed.fetch_add(1, Ordering::Relaxed)
                        }
                    };
                    counts.done.fetch_add(1, Ordering::Relaxed);
                }
            })
            .ok()
        })
        .collect();
    let mut held = xsemu_gpu::xs::compile::held_for_memory();
    while workers.iter().any(|w| !w.is_finished()) {
        std::thread::sleep(Duration::from_millis(250));
        if phase_started.elapsed().as_millis() % 1000 >= 250 {
            continue;
        }
        let now = xsemu_gpu::xs::compile::held_for_memory();
        let ram = sampler::try_latest().map(|s| s.system.available >> 20).filter(|&mb| mb > 0);
        let line = progress_line(BOUND, &counts, total, phase_started.elapsed().as_secs_f64(), ram, now > held);
        held = now;
        say(json_out, &line, || summary(&counts, total, phase_started.elapsed().as_secs_f64()));
    }
    for w in workers {
        let _ = w.join();
    }
    let secs = phase_started.elapsed().as_secs_f64();
    let line = progress_line(BOUND, &counts, total, secs, None, false);
    say(json_out, &line, String::new);
    eprintln!("xsemu-core: warm-up: {}", summary(&counts, total, secs));
    for line in xsemu_gpu::xs::pipeline_stats::status() {
        eprintln!("xsemu-core: {line}");
    }
    let cancelled = cancel.load(Ordering::Relaxed) && get(&counts.done) < total;
    say(json_out, &done_line(&counts, total, started.elapsed().as_secs_f64(), cancelled), || summary(&counts, total, secs));
    if cancelled { ExitCode::from(CANCELLED) } else { ExitCode::SUCCESS }
}

/// Another `xsemu-core.exe` process than this one, by its PID.
#[cfg(windows)]
fn other_core() -> Option<u32> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    // SAFETY: a snapshot of the process list, closed below.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;
    let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let me = std::process::id();
    let mut found = None;
    // SAFETY: walks the snapshot with an entry of the size it says.
    let mut more = unsafe { Process32FirstW(snap, &mut e) }.is_ok();
    while more {
        let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
        let name = String::from_utf16_lossy(&e.szExeFile[..len]);
        if e.th32ProcessID != me && name.eq_ignore_ascii_case("xsemu-core.exe") {
            found = Some(e.th32ProcessID);
            break;
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snap, &mut e) }.is_ok();
    }
    // SAFETY: the snapshot opened above.
    let _ = unsafe { CloseHandle(snap) };
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(line: &str) -> serde_json::Value {
        serde_json::from_str(line).unwrap()
    }

    #[test]
    fn the_lines_are_the_protocols() {
        let s = value(&start_line(1775, false, 4));
        assert_eq!(
            (s["ev"].as_str(), s["total"].as_u64(), s["full"].as_bool(), s["threads"].as_u64()),
            (Some("warmup_start"), Some(1775), Some(false), Some(4))
        );
        let c = Counts::default();
        let p = value(&progress_line(BOUND, &c, 100, 0.0, None, false));
        assert_eq!((p["done"].as_u64(), p["phase"].as_str(), p["keys_per_s"].as_f64()), (Some(0), Some("bound"), Some(0.0)));
        assert!(p.get("eta_s").is_none() && p.get("ram_free_mb").is_none(), "no rate, no ETA");
        c.done.store(30, Ordering::Relaxed);
        c.in_flight.store(3, Ordering::Relaxed);
        let p = value(&progress_line(BOUND, &c, 100, 10.0, Some(12288), true));
        assert_eq!((p["keys_per_s"].as_f64(), p["eta_s"].as_u64(), p["ram_free_mb"].as_u64()), (Some(3.0), Some(23), Some(12288)));
        assert_eq!((p["in_flight"].as_u64(), p["paused_for_ram"].as_bool()), (Some(3), Some(true)));
    }

    #[test]
    fn a_cancel_with_builds_left_ends_with_code_4_and_one_after_the_last_as_a_finish() {
        let c = Counts::default();
        c.done.store(40, Ordering::Relaxed);
        c.compiled.store(25, Ordering::Relaxed);
        c.kept.store(10, Ordering::Relaxed);
        c.same.store(3, Ordering::Relaxed);
        c.failed.store(2, Ordering::Relaxed);
        let d = value(&done_line(&c, 100, 12.34, true));
        assert_eq!((d["built"].as_u64(), d["failed"].as_u64(), d["left"].as_u64()), (Some(38), Some(2), Some(60)));
        assert_eq!((d["complete"].as_bool(), d["cancelled"].as_bool(), d["code"].as_u64()), (Some(false), Some(true), Some(4)));
        assert_eq!(d["took_s"].as_f64(), Some(12.3));
        c.done.store(100, Ordering::Relaxed);
        let d = value(&done_line(&c, 100, 1.0, true));
        assert_eq!((d["complete"].as_bool(), d["cancelled"].as_bool(), d["code"].as_u64()), (Some(true), Some(false), Some(0)));
        assert_eq!(value(&error_line("another \"Core\"\n"))["message"].as_str(), Some("another \"Core\"\n"));
        assert!(summary(&c, 100, 1.0).starts_with("100 of 100 recorded pipelines"));
    }

    #[test]
    fn a_cancel_line_or_the_end_of_input_cancels_and_other_lines_dont() {
        let cancel = AtomicBool::new(false);
        watch(std::io::Cursor::new("{\"cmd\":\"pause\"}\nnot json\n{\"cmd\":\"cancel\"}\n{\"cmd\":\"x\"}\n"), &cancel);
        assert!(cancel.load(Ordering::Relaxed));
        let cancel = AtomicBool::new(false);
        watch(std::io::Cursor::new(""), &cancel);
        assert!(cancel.load(Ordering::Relaxed), "the launcher gone counts as a cancel");
        assert!(!is_cancel("{\"cmd\":\"pause\"}") && is_cancel(" {\"cmd\": \"cancel\"} "));
    }
}
