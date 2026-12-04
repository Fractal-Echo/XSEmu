//! The sampler thread: 4 times a second by default, it reads per-core and per-thread CPU time,
//! process and system memory, the GPU probe and the frame ring, closes the memory books, judges
//! the bottleneck, and publishes one [`Snapshot`]. Readers take an `Arc` of the latest one.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::frames::{FrameStats, Frames};
use crate::gpu::{AdapterInfo, GpuMemory};
use crate::ledger::LEDGER;
use crate::owner::{Domain, Owner};
use crate::thread::{self, Role};
use crate::verdict::{self, ThreadLoad, Verdict};

/// An owner row of the census, or one of the derived rows (no owner).
#[derive(Clone, Debug, PartialEq)]
pub struct OwnerRow {
    pub owner: Owner,
    pub domain: Domain,
    pub bytes: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessMemory {
    pub private_bytes: u64,
    pub working_set: u64,
    /// Pagefile-backed sections the process holds ([`crate::ledger::section_bytes`]).
    pub sections: u64,
    /// Private bytes in allocations outside the Core's ranges ([`crate::ranges`]).
    pub outside: u64,
    /// The committed bytes of the process heaps among them.
    pub heaps: u64,
}

impl ProcessMemory {
    /// Committed RAM the process holds: its private bytes and its sections.
    pub fn committed(&self) -> u64 {
        self.private_bytes + self.sections
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SystemMemory {
    pub total: u64,
    pub available: u64,
    /// The system's commit charge and its limit: on Windows what RAM and the page files can back; on Linux
    /// `Committed_AS` and `CommitLimit`, a limit enforced only under strict overcommit.
    pub commit_total: u64,
    pub commit_limit: u64,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub cores: Vec<f32>,
    pub threads: Vec<ThreadLoad>,
    pub process: ProcessMemory,
    pub system: SystemMemory,
    pub adapter: Option<AdapterInfo>,
    pub gpu_memory: Option<GpuMemory>,
    /// GPU busy share of wall time over the last second, from timestamps (NaN when unknown).
    pub gpu_load: f32,
    /// GPU time per queue of the title's, over the last second.
    pub queues: Vec<crate::gpu::QueueLoad>,
    pub owners: Vec<OwnerRow>,
    /// Process private bytes the ledger doesn't name: driver, runtime and anything uncharged.
    pub unattributed_ram: i64,
    /// DXGI local usage the ledger doesn't name.
    pub unattributed_vram: i64,
    pub frame: FrameStats,
    pub pipeline_waits: u64,
    pub verdict: Verdict,
    /// What this sample cost the sampler thread.
    pub sample_ms: f32,
}

impl Default for Snapshot {
    fn default() -> Self {
        Snapshot {
            cores: Vec::new(),
            threads: Vec::new(),
            process: ProcessMemory::default(),
            system: SystemMemory::default(),
            adapter: None,
            gpu_memory: None,
            gpu_load: f32::NAN,
            queues: Vec::new(),
            owners: Vec::new(),
            unattributed_ram: 0,
            unattributed_vram: 0,
            frame: FrameStats::default(),
            pipeline_waits: 0,
            verdict: verdict::judge(&verdict::Inputs::default()),
            sample_ms: 0.0,
        }
    }
}

impl Snapshot {
    /// The share of a domain's total the ledger can't name. The total is the process's committed
    /// RAM (private bytes and sections) for RAM and DXGI's local usage for VRAM.
    pub fn unattributed_share(&self, domain: Domain) -> f32 {
        let (unnamed, total) = match domain {
            Domain::Ram => (self.unattributed_ram, self.process.committed()),
            Domain::Vram => (self.unattributed_vram, self.gpu_memory.map_or(0, |m| m.local_usage)),
        };
        if total == 0 { 0.0 } else { unnamed.max(0) as f32 / total as f32 }
    }

    /// The memory books as log lines, one per domain: its total, each owner holding bytes, biggest
    /// first, and what no owner names.
    pub fn memory_lines(&self) -> Vec<String> {
        const MB: f64 = 1024.0 * 1024.0;
        const GB: f64 = 1024.0 * MB;
        Domain::ALL
            .iter()
            .map(|&domain| {
                let (total, unnamed) = match domain {
                    Domain::Ram => (
                        format!(
                            "{:.0} MB committed ({:.0} MB private, {:.0} MB in sections), {:.0} MB working set; system commit {:.1} of {:.1} GB, {:.1} of {:.1} GB RAM free",
                            self.process.committed() as f64 / MB,
                            self.process.private_bytes as f64 / MB,
                            self.process.sections as f64 / MB,
                            self.process.working_set as f64 / MB,
                            self.system.commit_total as f64 / GB,
                            self.system.commit_limit as f64 / GB,
                            self.system.available as f64 / GB,
                            self.system.total as f64 / GB
                        ),
                        self.unattributed_ram,
                    ),
                    Domain::Vram => (
                        self.gpu_memory.map_or("no adapter".into(), |m| {
                            format!("{:.0} MB local of a {:.0} MB budget", m.local_usage as f64 / MB, m.local_budget as f64 / MB)
                        }),
                        self.unattributed_vram,
                    ),
                };
                let mut rows: Vec<&OwnerRow> = self.owners.iter().filter(|r| r.domain == domain && r.bytes > 0).collect();
                rows.sort_by_key(|r| std::cmp::Reverse(r.bytes));
                let named: Vec<String> = rows.iter().map(|r| format!("{} {:.1} MB", r.owner.label(), r.bytes as f64 / MB)).collect();
                format!(
                    "memory {}: {total}; {}; unnamed {:.1} MB ({:.0}%)",
                    domain.label(),
                    if named.is_empty() { "no owner holds any".to_owned() } else { named.join(", ") },
                    unnamed as f64 / MB,
                    self.unattributed_share(domain) * 100.0
                )
            })
            .collect()
    }
}

static FRAMES: Mutex<Option<Frames>> = Mutex::new(None);
static LATEST: Mutex<Option<Arc<Snapshot>>> = Mutex::new(None);
static PACE_MS_BITS: AtomicU32 = AtomicU32::new(0);

/// Draws that found their pipeline not ready. The shader module adds to it; the sampler takes it.
pub static PIPELINE_WAITS: AtomicU64 = AtomicU64::new(0);

pub struct FramesGuard(MutexGuard<'static, Option<Frames>>);

impl std::ops::Deref for FramesGuard {
    type Target = Frames;
    fn deref(&self) -> &Frames {
        self.0.as_ref().unwrap_or_else(|| unreachable!("frames() fills the slot"))
    }
}

impl std::ops::DerefMut for FramesGuard {
    fn deref_mut(&mut self) -> &mut Frames {
        self.0.as_mut().unwrap_or_else(|| unreachable!("frames() fills the slot"))
    }
}

/// The process's frame ring. The present thread writes it; the sampler and overlay read it.
pub fn frames() -> FramesGuard {
    let mut g = FRAMES.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(Frames::new);
    FramesGuard(g)
}

/// The interval presents are paced to (refresh or cap), or None when unpaced.
pub fn set_pace_ms(pace: Option<f32>) {
    PACE_MS_BITS.store(pace.unwrap_or(0.0).to_bits(), Ordering::Relaxed);
}

fn pace_ms() -> Option<f32> {
    Some(f32::from_bits(PACE_MS_BITS.load(Ordering::Relaxed))).filter(|p| *p > 0.0)
}

pub fn latest() -> Arc<Snapshot> {
    LATEST.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).clone()
}

/// The latest snapshot without waiting for its lock (the crash handler asks): `None` while it is
/// held.
pub fn try_latest() -> Option<Arc<Snapshot>> {
    LATEST.try_lock().ok()?.clone()
}

fn publish(s: Snapshot) {
    *LATEST.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(s));
}

pub struct Sampler {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Sampler {
    /// Starts the sampler thread; `period` is read before each sleep, so a live setting changes it.
    pub fn start(period: impl Fn() -> Duration + Send + 'static) -> std::io::Result<Sampler> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::spawn("telemetry/sampler", Role::Telemetry, move || {
            let _scope = crate::alloc::owner_scope(Owner::Telemetry);
            let mut probe = crate::sys::Probe::new();
            let mut waits = Waits::default();
            let mut places = Places::default();
            while !flag.load(Ordering::Relaxed) {
                publish(sample(&mut probe, &mut waits, &mut places));
                sleep_unless(&flag, period());
            }
        })?;
        Ok(Sampler { stop, thread: Some(thread) })
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn sleep_unless(stop: &AtomicBool, total: Duration) {
    let end = Instant::now() + total;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= end {
            break;
        }
        std::thread::sleep((end - now).min(Duration::from_millis(50)));
    }
}

/// Pipeline waits over a sliding second.
#[derive(Default)]
struct Waits {
    history: std::collections::VecDeque<(Instant, u64)>,
}

impl Waits {
    fn last_second(&mut self, now: Instant) -> u64 {
        let total = PIPELINE_WAITS.load(Ordering::Relaxed);
        self.history.push_back((now, total));
        while self.history.len() > 1 && self.history.front().is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(1)) {
            self.history.pop_front();
        }
        total - self.history.front().map_or(total, |(_, v)| *v)
    }
}

/// Start addresses named so far ([`thread::place`]): each is looked up once.
#[derive(Default)]
struct Places(std::collections::HashMap<u64, String>);

impl Places {
    fn name(&mut self, at: u64) -> String {
        self.0.entry(at).or_insert_with(|| thread::place(at)).clone()
    }
}

/// A thread's name: the Core's for its own threads; for the title's, the title's own name for it,
/// else the registered name and what it runs; for the rest (the PC runtime's, the driver's), the
/// OS name, else where it started. Threads named by where they run carry their id, since many
/// may start at one place.
fn thread_name(t: &crate::sys::RawThread, named: Option<&thread::Named>, places: &mut Places) -> String {
    match named {
        Some(n) if n.role == Role::Title => match &t.os_name {
            Some(own) => own.clone(),
            None if n.start != 0 => format!("{} {} · {}", n.name, places.name(n.start), t.tid),
            None => format!("{} · {}", n.name, t.tid),
        },
        Some(n) => n.name.clone(),
        None => t
            .os_name
            .clone()
            .unwrap_or_else(|| if t.start != 0 { format!("{} · {}", places.name(t.start), t.tid) } else { format!("tid {}", t.tid) }),
    }
}

fn sample(probe: &mut crate::sys::Probe, waits: &mut Waits, places: &mut Places) -> Snapshot {
    let started = Instant::now();
    let raw = probe.sample();
    let names = thread::registered();
    let mut threads: Vec<ThreadLoad> = raw
        .threads
        .iter()
        .map(|t| {
            let named = names.iter().find(|n| n.tid == t.tid);
            let name = thread_name(t, named, places);
            ThreadLoad { tid: t.tid, name, role: named.map_or(Role::Other, |n| n.role), load: t.load }
        })
        .collect();
    threads.sort_by(|a, b| b.load.total_cmp(&a.load));

    let gpu = crate::gpu::probe();
    let adapter = gpu.as_ref().map(|g| g.adapter());
    let gpu_memory = gpu.as_ref().map(|g| g.memory());

    let (frame, gpu_load) = {
        let frames = frames();
        let stats = frames.stats(1000.0);
        let recent = frames.recent(stats.frames);
        let wall: f32 = recent.iter().map(|f| f.interval_ms).sum();
        let gpu: Vec<f32> = recent.iter().map(|f| f.gpu_ms).filter(|g| g.is_finite()).collect();
        let load = if gpu.is_empty() || wall <= 0.0 {
            f32::NAN
        } else {
            (gpu.iter().sum::<f32>() / gpu.len() as f32 * stats.frames as f32 / wall).min(1.0)
        };
        (stats, load)
    };

    let mut owners = Vec::new();
    for owner in Owner::ALL {
        for domain in Domain::ALL {
            let bytes = LEDGER.bytes(owner, domain);
            if bytes != 0 {
                owners.push(OwnerRow { owner, domain, bytes });
            }
        }
    }
    let process = ProcessMemory { sections: crate::ledger::section_bytes(), ..raw.process };
    let host = [
        (Owner::HostHeaps, process.heaps.saturating_sub(crate::alloc::heap_bytes())),
        (Owner::HostDriver, process.outside.saturating_sub(process.heaps)),
    ];
    owners.extend(host.into_iter().filter(|(_, b)| *b > 0).map(|(owner, b)| OwnerRow { owner, domain: Domain::Ram, bytes: b as i64 }));
    owners.sort_by_key(|r| std::cmp::Reverse(r.bytes));
    let named = |domain| owners.iter().filter(|r| r.domain == domain).map(|r| r.bytes).sum::<i64>();
    let unattributed_ram = process.committed() as i64 - named(Domain::Ram);
    let unattributed_vram = gpu_memory.map_or(0, |m| m.local_usage as i64 - named(Domain::Vram));

    let pipeline_waits = waits.last_second(started);
    let verdict = verdict::judge(&verdict::Inputs {
        frame,
        pace_ms: pace_ms(),
        gpu_ms: frame.gpu_mean_ms,
        cores: raw.cores.clone(),
        threads: threads.clone(),
        gpu_memory,
        ram_total: raw.system.total,
        ram_available: raw.system.available,
        commit_total: raw.system.commit_total,
        commit_limit: raw.system.commit_limit,
        pipeline_waits,
    });

    Snapshot {
        cores: raw.cores,
        threads,
        process,
        system: raw.system,
        adapter,
        gpu_memory,
        gpu_load,
        queues: crate::gpu::queue_loads(started, Duration::from_secs(1)),
        owners,
        unattributed_ram,
        unattributed_vram,
        frame,
        pipeline_waits,
        verdict,
        sample_ms: started.elapsed().as_secs_f32() * 1000.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sample_closes_the_books_and_sees_this_thread() {
        let _r = thread::register_current("test/sampler", Role::Io);
        let mut probe = crate::sys::Probe::new();
        let mut waits = Waits::default();
        let mut places = Places::default();
        let _first = sample(&mut probe, &mut waits, &mut places);
        let spin = Instant::now();
        while spin.elapsed() < Duration::from_millis(60) {
            std::hint::black_box(0u64);
        }
        let s = sample(&mut probe, &mut waits, &mut places);
        if cfg!(any(windows, target_os = "linux")) {
            assert!(!s.cores.is_empty());
            assert!(s.process.private_bytes > 0);
            assert!(s.system.total > 0);
            assert!(s.threads.iter().any(|t| t.name == "test/sampler" && t.role == Role::Io));
            let named: i64 = s.owners.iter().filter(|r| r.domain == Domain::Ram).map(|r| r.bytes).sum();
            assert_eq!(s.unattributed_ram, s.process.committed() as i64 - named);
        }
        assert!(s.sample_ms >= 0.0);
    }

    #[test]
    fn threads_are_named_by_their_own_name_else_by_where_they_run() {
        let raw = |os_name: Option<&str>, start| crate::sys::RawThread { tid: 7, os_name: os_name.map(str::to_owned), start, load: 0.0 };
        let named =
            |role, start| thread::Named { tid: 7, name: if role == Role::Title { "title" } else { "gpu.compile-0" }.into(), role, start };
        let mut places = Places::default();
        let title = named(Role::Title, 0x1000);
        assert_eq!(thread_name(&raw(Some("Render"), 0x50), Some(&title), &mut places), "Render", "the title's own name wins");
        let at = thread::place(0x1000);
        assert_eq!(thread_name(&raw(None, 0x50), Some(&title), &mut places), format!("title {at} · 7"), "else what it runs");
        let core = named(Role::ShaderCompile, 0);
        assert_eq!(thread_name(&raw(Some("gpu.compile-0"), 0x50), Some(&core), &mut places), "gpu.compile-0");
        let host = thread::place(0x2000);
        assert_eq!(thread_name(&raw(None, 0x2000), None, &mut places), format!("{host} · 7"), "a host thread by its start");
        assert_eq!(thread_name(&raw(Some("worker"), 0x2000), None, &mut places), "worker");
        assert_eq!(thread_name(&raw(None, 0), None, &mut places), "tid 7");
    }

    #[test]
    fn the_memory_lines_name_each_owner_biggest_first_and_the_unnamed_rest() {
        const MB: i64 = 1024 * 1024;
        let s = Snapshot {
            process: ProcessMemory {
                private_bytes: 600 * MB as u64,
                sections: 400 * MB as u64,
                working_set: 300 * MB as u64,
                ..Default::default()
            },
            system: SystemMemory {
                total: 16384 * MB as u64,
                available: 8192 * MB as u64,
                commit_total: 20480 * MB as u64,
                commit_limit: 32768 * MB as u64,
            },
            gpu_memory: Some(GpuMemory {
                local_usage: 400 * MB as u64,
                local_budget: 8000 * MB as u64,
                nonlocal_usage: 0,
                nonlocal_budget: 0,
            }),
            owners: vec![
                OwnerRow { owner: Owner::Storage, domain: Domain::Ram, bytes: 50 * MB },
                OwnerRow { owner: Owner::TitleHeap, domain: Domain::Ram, bytes: 700 * MB },
                OwnerRow { owner: Owner::Audio, domain: Domain::Ram, bytes: 0 },
                OwnerRow { owner: Owner::GpuTextures, domain: Domain::Vram, bytes: 300 * MB },
            ],
            unattributed_ram: 250 * MB,
            unattributed_vram: 100 * MB,
            ..Snapshot::default()
        };
        assert_eq!(
            s.memory_lines(),
            [
                "memory RAM: 1000 MB committed (600 MB private, 400 MB in sections), 300 MB working set; system commit 20.0 of 32.0 GB, 8.0 of 16.0 GB RAM free; title.heap 700.0 MB, storage 50.0 MB; unnamed 250.0 MB (25%)",
                "memory VRAM: 400 MB local of a 8000 MB budget; gpu.textures 300.0 MB; unnamed 100.0 MB (25%)",
            ]
        );
        assert_eq!(Snapshot::default().memory_lines()[1], "memory VRAM: no adapter; no owner holds any; unnamed 0.0 MB (0%)");
    }

    #[test]
    fn waits_count_the_last_second_only() {
        let mut w = Waits::default();
        let t = Instant::now();
        PIPELINE_WAITS.fetch_add(5, Ordering::Relaxed);
        assert_eq!(w.last_second(t), 0);
        PIPELINE_WAITS.fetch_add(3, Ordering::Relaxed);
        assert_eq!(w.last_second(t + Duration::from_millis(500)), 3);
        assert_eq!(w.last_second(t + Duration::from_millis(2600)), 0);
    }
}
