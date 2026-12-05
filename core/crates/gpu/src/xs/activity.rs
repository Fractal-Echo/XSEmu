//! `gpu.activity`: what the title asks of the GPU over time, for finding where a title that runs
//! shows nothing. Off by default; when on, each counted call adds to a counter and a
//! `gpu.activity` thread logs what each counter gained every [`PERIOD`] and the host queues' load, and the host
//! descriptors the console's slots and the directory's raw views hold, by kind.

use std::collections::HashSet;
use std::sync::Mutex;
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
    /// Slots of mirrored heaps a sync found written with a T#, and of them those whose bytes some slot was written
    /// with before: a cache of host views by descriptor bytes would have them made already.
    ImageSlotsWritten,
    ImageSlotsRepeated,
    /// Of the sync's time: finding the heaps' written pages, and reading, comparing and mirroring the slots on them.
    /// In nanoseconds, logged as milliseconds.
    SyncTakeNs,
    SyncPagesNs,
    /// And sweeping the shared small-texture heaps, mirroring the slots whose resource changed again, and releasing
    /// the raw-view textures the GPU is past. In nanoseconds, logged as milliseconds.
    SyncSweepNs,
    SyncStaleNs,
    SyncRetireNs,
    /// And waiting for the raw views' lock at the sync's start and at the release, and going through the heaps in
    /// all. In nanoseconds, logged as milliseconds.
    SyncRawLockNs,
    SyncHeapsNs,
}

const COUNTS: usize = Count::SyncHeapsNs as usize + 1;
/// The counters kept in microseconds and logged in milliseconds.
const MICROS: [Count; 4] = [Count::FillTakeUs, Count::FillUntileUs, Count::FillUs, Count::SyncUs];
/// The counters kept in nanoseconds and logged in milliseconds.
const NANOS: [Count; 11] = [
    Count::SyncRawLockNs,
    Count::SyncHeapsNs,
    Count::SyncWaitNs,
    Count::LookupNs,
    Count::ViewNs,
    Count::BindingWaitNs,
    Count::SyncTakeNs,
    Count::SyncPagesNs,
    Count::SyncSweepNs,
    Count::SyncStaleNs,
    Count::SyncRetireNs,
];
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
    "slots written with a T#",
    "of them with bytes written before",
    "ms finding written descriptor pages",
    "ms on written descriptor pages",
    "ms sweeping small-texture heaps",
    "ms remirroring slots for their resource",
    "ms releasing raw-view textures",
    "ms waiting for the raw views",
    "ms on descriptor heaps",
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

/// Hashes of the T#s slots were written with since counting started, forgotten when there are this many.
static IMAGE_VALUES: Mutex<Option<HashSet<u64>>> = Mutex::new(None);
const IMAGE_VALUES_HELD: usize = 1 << 22;

/// A sync found a mirrored slot written with the T# `words`, while counting is on: counted, and counted as a repeat
/// when some slot was written with the same bytes before.
pub fn image_slot_written(words: &[u32; 8]) {
    if !on() {
        return;
    }
    add(Count::ImageSlotsWritten, 1);
    let mut values = IMAGE_VALUES.lock().unwrap_or_else(|e| e.into_inner());
    if written_before(values.get_or_insert_with(HashSet::new), words, IMAGE_VALUES_HELD) {
        add(Count::ImageSlotsRepeated, 1);
    }
}

/// Whether `words` are in `values`, the hashes of the slot bytes written so far, which they join; past `held` hashes
/// the earlier ones are forgotten.
fn written_before(values: &mut HashSet<u64>, words: &[u32; 8], held: usize) -> bool {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in words.iter().flat_map(|w| w.to_le_bytes()) {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    if values.len() >= held {
        values.clear();
    }
    !values.insert(hash)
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
            eprintln!(
                "xsemu-core: gpu activity: write tracking: {} pages watched, {} armed, {} written, {} compared, {} logged; faults {} ({:.0} ms); taking {:.0} ms, {} pages read to compare",
                w.watched.load(Ordering::Relaxed),
                w.armed.load(Ordering::Relaxed),
                w.written.load(Ordering::Relaxed),
                w.compared.load(Ordering::Relaxed),
                w.logged.load(Ordering::Relaxed),
                faults - faults_before,
                (fault_ns - fault_ns_before) as f64 / 1e6,
                (take_ns - take_ns_before) as f64 / 1e6,
                digests - digests_before,
            );
            (faults_before, fault_ns_before, digests_before, take_ns_before) = (faults, fault_ns, digests, take_ns);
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
    fn a_slot_value_is_a_repeat_once_written_before() {
        let mut values = HashSet::new();
        let (a, b) = ([1, 2, 3, 4, 5, 6, 7, 8], [1, 2, 3, 4, 5, 6, 7, 9]);
        assert!(!written_before(&mut values, &a, 4));
        assert!(!written_before(&mut values, &b, 4));
        assert!(written_before(&mut values, &a, 4));
        assert!(written_before(&mut values, &b, 3), "both held");
        assert!(!written_before(&mut values, &a, 2), "past two held, the earlier ones are forgotten");
    }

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
