//! `gpu.activity`: what the title asks of the GPU over time, for finding where a title that runs
//! shows nothing. Off by default; when on, each counted call adds to a counter and a
//! `gpu.activity` thread logs what each counter gained every [`PERIOD`] and the host queues' load, and the host
//! descriptors the console's slots and the directory's raw views hold, by kind.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use xsemu_telemetry::thread::{Role, spawn};

/// What is counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Count {
    /// `PresentX` calls.
    Present,
    /// `WaitFrameEventX` calls that returned with their event (or an object) signalled.
    FrameEvent,
    /// `WaitFrameEventX` calls that timed out.
    FrameTimeout,
    /// `SetFrameIntervalX` calls.
    FrameInterval,
    /// `ExecuteCommandLists(2X)` calls.
    Submit,
    /// The lists those calls ran.
    SubmittedList,
    /// Fence signals and waits a queue was given.
    QueueSignal,
    QueueWait,
    /// `SetEventOnCompletion` calls on the title's fences.
    FenceEvent,
    /// Draws and dispatches recorded (direct or indirect), and those dropped.
    Draw,
    DrawDropped,
    Dispatch,
    DispatchDropped,
    /// Of the draws recorded, those of a mesh pipeline (`DispatchMesh`).
    MeshDraw,
    /// `ExecuteIndirect` calls dropped before they reach a draw or dispatch: an unknown or unbuilt command signature,
    /// or arguments or a count the Core couldn't read (not all mapped, past the buffer, no gather buffer).
    IndirectDropped,
    /// Draws and dispatches skipped while their pipeline compiles (`gpu.skip_compiling`).
    SkippedCompiling,
    /// Submits that filled placed textures from title memory: the textures filled, the written pages taken, the
    /// microseconds the submits spent taking those pages, untiling, and in all (logged as milliseconds).
    Filled,
    FillPages,
    FillTakeUs,
    FillUntileUs,
    FillUs,
    /// Presses and releases a `--input-script` gave the title.
    ScriptedInput,
    /// The microseconds submits spent bringing the mirrors of shader-visible heaps up to date (logged as
    /// milliseconds), and the slots they mirrored: again for a resource made or released where the slot points (or a
    /// clear that wrote its twin), retried for the host pool once a pair was given back, and from bytes the title wrote.
    SyncUs,
    SlotsForResource,
    SlotsRetried,
    SlotsWritten,
    /// Known runs in recorded `b1`s a submit rewrote because the directory's run over their range had changed.
    KnownRunsRewritten,
    /// Of the sync's time: waiting for another queue's sync, finding the host resource a slot names (and how many
    /// times), and making its host views. Then waiting for the binding state's lock, by anyone. In nanoseconds, logged as
    /// milliseconds.
    SyncWaitNs,
    LookupNs,
    Lookups,
    ViewNs,
    BindingWaitNs,
    /// Copies between depth targets shaders also write and their shadows, and the texel bytes they copied (logged as
    /// KiB).
    ShadowCopies,
    ShadowBytes,
    /// Title pages (64 KiB) left out of the address directory because the title gave none of them GPU access
    /// (`xsemu_memory::gpu_visible`): an allocation's when it is first reached and those it loses later, a section's
    /// as resources are placed on them.
    KeptFromGpu,
    /// Host commands refused because they would write title memory the title gave no GPU access.
    WritesRefused,
}

const COUNTS: usize = Count::WritesRefused as usize + 1;
/// The counters kept in microseconds and logged in milliseconds.
const MICROS: [Count; 4] = [Count::FillTakeUs, Count::FillUntileUs, Count::FillUs, Count::SyncUs];
/// The counters kept in nanoseconds and logged in milliseconds.
const NANOS: [Count; 4] = [Count::SyncWaitNs, Count::LookupNs, Count::ViewNs, Count::BindingWaitNs];
const NAMES: [&str; COUNTS] = [
    "presents",
    "frame events",
    "frame timeouts",
    "frame intervals",
    "submits",
    "lists",
    "queue signals",
    "queue waits",
    "fence events",
    "draws",
    "draws dropped",
    "dispatches",
    "dispatches dropped",
    "mesh draws",
    "indirect calls dropped",
    "skipped while compiling",
    "textures filled",
    "pages refilled",
    "ms taking written pages",
    "ms untiling",
    "ms filling",
    "scripted inputs",
    "ms syncing descriptors",
    "slots remirrored for their resource",
    "slots retried for the pool",
    "slots mirrored as written",
    "known runs rewritten at submit",
    "ms waiting for another sync",
    "ms finding resources",
    "resource lookups",
    "ms making views",
    "ms waiting for the binding state",
    "depth shadow copies",
    "KiB copied for depth shadows",
    "title pages kept from the GPU",
    "host writes refused outside GPU memory",
];
/// How often the counters are logged.
pub const PERIOD: Duration = Duration::from_secs(10);

static ON: AtomicBool = AtomicBool::new(false);
static TOTALS: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

/// Adds `n` to `count` while counting is on.
pub fn add(count: Count, n: u64) {
    if ON.load(Ordering::Relaxed) {
        TOTALS[count as usize].fetch_add(n, Ordering::Relaxed);
    }
}

/// Whether counting is on.
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Runs `f`, adding the nanoseconds it took to `count` while counting is on.
pub fn timed<R>(count: Count, f: impl FnOnce() -> R) -> R {
    if !on() {
        return f();
    }
    let started = std::time::Instant::now();
    let r = f();
    add(count, started.elapsed().as_nanos() as u64);
    r
}

/// The kinds of host descriptors a console slot holds: a read and a write view, a read view only or a write view
/// only, each of a buffer or of an image.
pub const SLOT_KINDS: usize = 6;
const SLOT_NAMES: [&str; SLOT_KINDS] =
    ["read and write buffers", "read and write images", "read-only buffers", "read-only images", "write-only buffers", "write-only images"];
static SLOTS: [AtomicI64; SLOT_KINDS] = [const { AtomicI64::new(0) }; SLOT_KINDS];
static RAW: AtomicI64 = AtomicI64::new(0);

/// The kind of a slot with these views, of a buffer or not.
pub fn slot_kind(read: bool, write: bool, buffer: bool) -> u8 {
    let views = match (read, write) {
        (true, true) => 0,
        (true, false) => 1,
        _ => 2,
    };
    views * 2 + u8::from(!buffer)
}

/// A slot's kind changed from `old` to `new` (`None`: it held no host views).
pub fn slot_changed(old: Option<u8>, new: Option<u8>) {
    if let Some(k) = old {
        SLOTS[k as usize].fetch_sub(1, Ordering::Relaxed);
    }
    if let Some(k) = new {
        SLOTS[k as usize].fetch_add(1, Ordering::Relaxed);
    }
}

/// Raw view pairs the directory holds went up or down by `n`, while counting is on.
pub fn raw_views(n: i64) {
    if on() {
        RAW.fetch_add(n, Ordering::Relaxed);
    }
}

/// The census line: the host descriptors held, by kind, since counting started.
pub fn descriptors_line(slots: &[i64; SLOT_KINDS], raw: i64) -> String {
    let kinds: Vec<String> = SLOT_NAMES.iter().zip(slots).map(|(name, n)| format!("{n} {name}")).collect();
    format!("host descriptors: console slots {} ({}), raw view pairs {raw}", slots.iter().sum::<i64>(), kinds.join(", "))
}

/// Every counter's total so far.
pub fn totals() -> [u64; COUNTS] {
    std::array::from_fn(|k| TOTALS[k].load(Ordering::Relaxed))
}

/// One log line: each counter's gain since `before` (its total in brackets where they differ), then
/// each queue's busy share of the last second.
pub fn line(elapsed: Duration, before: &[u64; COUNTS], now: &[u64; COUNTS], loads: &[(String, f32)]) -> String {
    let counts: Vec<String> = (0..COUNTS)
        .map(|k| {
            let scale = if MICROS.iter().any(|&c| c as usize == k) {
                1000
            } else if NANOS.iter().any(|&c| c as usize == k) {
                1_000_000
            } else if k == Count::ShadowBytes as usize {
                1024
            } else {
                1
            };
            let (gain, total) = ((now[k] - before[k]) / scale, now[k] / scale);
            if before[k] == 0 { format!("{} {gain}", NAMES[k]) } else { format!("{} {gain} ({total})", NAMES[k]) }
        })
        .collect();
    let loads: Vec<String> = loads.iter().map(|(name, load)| format!("{name} {:.0}%", load * 100.0)).collect();
    let loads = if loads.is_empty() { "no queues".to_string() } else { loads.join(", ") };
    format!("{:.0} s: {}; GPU busy over the last second: {loads}", elapsed.as_secs_f64(), counts.join(", "))
}

/// Turns counting on and starts the thread that logs it, once.
pub fn start() {
    if ON.swap(true, Ordering::SeqCst) {
        return;
    }
    xsemu_memory::watch::STATS.detail.store(true, Ordering::Relaxed);
    let started = Instant::now();
    let spawned = spawn("gpu.activity", Role::Telemetry, move || {
        let mut before = [0; COUNTS];
        let (mut faults_before, mut fault_ns_before, mut digests_before, mut take_ns_before) = (0, 0, 0, 0);
        let (mut opened_before, mut wait_ns_before) = (0, 0);
        loop {
            std::thread::sleep(PERIOD);
            let now = totals();
            let loads: Vec<(String, f32)> =
                xsemu_telemetry::gpu::queue_loads(Instant::now(), Duration::from_secs(1)).into_iter().map(|q| (q.name, q.load)).collect();
            eprintln!("xsemu-core: gpu activity: {}", line(started.elapsed(), &before, &now, &loads));
            before = now;
            let w = &xsemu_memory::watch::STATS;
            let faults = w.faults.load(Ordering::Relaxed);
            let fault_ns = w.fault_ns.load(Ordering::Relaxed);
            let digests = w.digests.load(Ordering::Relaxed);
            let take_ns = w.take_ns.load(Ordering::Relaxed);
            let opened = w.opened.load(Ordering::Relaxed);
            let wait_ns = w.fault_wait_ns.load(Ordering::Relaxed);
            eprintln!(
                "xsemu-core: gpu activity: write tracking: {} pages watched, {} armed, {} written, {} compared, {} logged; faults {} ({:.0} ms, {:.0} ms of it waiting, {} pages opened); taking {:.0} ms, {} pages read to compare",
                w.watched.load(Ordering::Relaxed),
                w.armed.load(Ordering::Relaxed),
                w.written.load(Ordering::Relaxed),
                w.compared.load(Ordering::Relaxed),
                w.logged.load(Ordering::Relaxed),
                faults - faults_before,
                (fault_ns - fault_ns_before) as f64 / 1e6,
                (wait_ns - wait_ns_before) as f64 / 1e6,
                opened - opened_before,
                (take_ns - take_ns_before) as f64 / 1e6,
                digests - digests_before,
            );
            (faults_before, fault_ns_before, digests_before, take_ns_before) = (faults, fault_ns, digests, take_ns);
            let dg: Vec<u64> = xsemu_memory::watch::DIAG.iter().map(|a| a.load(Ordering::Relaxed)).collect();
            eprintln!("xsemu-core: take diag: {dg:?}");
            let owners: Vec<String> = xsemu_telemetry::sampler::try_latest()
                .map(|s| {
                    s.owners
                        .iter()
                        .filter(|r| r.bytes > 64 << 20)
                        .map(|r| format!("{} {} {}", r.owner.label(), r.domain.label(), r.bytes >> 20))
                        .collect()
                })
                .unwrap_or_default();
            #[cfg(windows)]
            #[cfg(windows)]
            let a = |i: usize| super::allocator::DIAG_ALLOCATORS[i].load(Ordering::Relaxed);
            #[cfg(windows)]
            let gm = xsemu_telemetry::sampler::try_latest().and_then(|s| s.gpu_memory);
            #[cfg(windows)]
            let census = format!(
                "{}; allocators {} direct, {} compute, {} copy, host lists made {}; {}; {}; {}; GPU memory local {} MB, nonlocal {} MB",
                super::resource::diag_line(),
                a(0),
                a(1),
                a(2),
                a(3),
                xsemu_telemetry::driver_regions(),
                super::resource::diag_drv_line(),
                super::resource::diag_title_line(),
                gm.map_or(0, |m| m.local_usage >> 20),
                gm.map_or(0, |m| m.nonlocal_usage >> 20)
            );
            #[cfg(not(windows))]
            let census = String::new();
            eprintln!("xsemu-core: census diag: {census}; {}; owners MB: {}", super::compile::describe(), owners.join(", "));
            (opened_before, wait_ns_before) = (opened, wait_ns);
            let slots = std::array::from_fn(|k| SLOTS[k].load(Ordering::Relaxed));
            eprintln!("xsemu-core: gpu activity: {}", descriptors_line(&slots, RAW.load(Ordering::Relaxed)));
            if let Some(l) = super::call_times::take_line() {
                eprintln!("xsemu-core: gpu activity: call times: {l}");
            }
            if let Some(l) = super::call_times::take_dropped_line() {
                eprintln!("xsemu-core: gpu activity: call times: {l}");
            }
            if let Some(l) = crate::cpu_times::take_line() {
                eprintln!("xsemu-core: gpu activity: cpu times: {l}");
            }
            if let Some(l) = super::probe::take_line() {
                eprintln!("xsemu-core: gpu activity: probe {l}");
            }
        }
    });
    if let Err(e) = spawned {
        eprintln!("xsemu-core: gpu activity: no thread to log it ({e})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_census_line_names_each_kind() {
        assert_eq!(slot_kind(true, true, true), 0);
        assert_eq!(slot_kind(true, false, false), 3);
        assert_eq!(slot_kind(false, true, false), 5);
        let line = descriptors_line(&[1, 2, 3, 4, 5, 6], 7);
        assert!(line.starts_with("host descriptors: console slots 21 (1 read and write buffers, 2 read and write images,"), "{line}");
        assert!(line.ends_with("6 write-only images), raw view pairs 7"), "{line}");
    }

    #[test]
    fn a_line_gives_each_gain_with_its_total_and_each_queues_load() {
        let mut before = [0; COUNTS];
        let mut now = [0; COUNTS];
        now[Count::Present as usize] = 3;
        now[Count::Submit as usize] = 40;
        before[Count::Submit as usize] = 10;
        now[Count::FillUs as usize] = 5_400;
        before[Count::FillUs as usize] = 1_200;
        let line = line(Duration::from_secs(20), &before, &now, &[("direct0".into(), 0.25)]);
        assert!(line.starts_with("20 s: presents 3, frame events 0,"), "{line}");
        assert!(line.contains("submits 30 (40)"), "{line}");
        assert!(line.contains("dispatches dropped 0, mesh draws 0, indirect calls dropped 0, skipped while compiling 0"), "{line}");
        assert!(line.contains("ms filling 4 (5)"), "microseconds logged as milliseconds: {line}");
        assert!(line.ends_with("GPU busy over the last second: direct0 25%"), "{line}");
    }
}
