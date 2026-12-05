//! What making pipelines costs, for the overlay and the stop notes: the pipelines made and refused, each
//! program's translation (container to signed DXIL) and each host pipeline's driver compile, with their
//! totals, longest and spread, and the whole of each creation call, which runs on the title's thread that
//! asked for it. Always on: a few clock reads per pipeline. Plain Rust.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Upper bounds of the spread's buckets, in milliseconds; the last bucket is everything above.
pub const BUCKETS_MS: [u64; 4] = [1, 5, 20, 100];

/// A total, a count, the longest and the spread of a kind of work.
pub struct Timed {
    pub count: AtomicU64,
    pub ns: AtomicU64,
    pub max_ns: AtomicU64,
    pub spread: [AtomicU64; 5],
}

impl Timed {
    const fn new() -> Self {
        Timed {
            count: AtomicU64::new(0),
            ns: AtomicU64::new(0),
            max_ns: AtomicU64::new(0),
            spread: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
        }
    }

    pub fn add(&self, took: Duration) {
        let ns = took.as_nanos().min(u128::from(u64::MAX)) as u64;
        self.count.fetch_add(1, Ordering::Relaxed);
        self.ns.fetch_add(ns, Ordering::Relaxed);
        self.max_ns.fetch_max(ns, Ordering::Relaxed);
        let bucket = BUCKETS_MS.iter().position(|&b| ns <= b * 1_000_000).unwrap_or(BUCKETS_MS.len());
        self.spread[bucket].fetch_add(1, Ordering::Relaxed);
    }

    /// "n, total ms (longest ms; ≤1 a, ≤5 b, ≤20 c, ≤100 d, more e)".
    pub fn describe(&self) -> String {
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        let ms = |ns: u64| ns as f64 / 1e6;
        let mut spread: Vec<String> = BUCKETS_MS.iter().zip(&self.spread).map(|(b, n)| format!("<={b} ms {}", get(n))).collect();
        spread.push(format!("more {}", get(&self.spread[BUCKETS_MS.len()])));
        format!("{}, {:.1} ms (longest {:.1} ms; {})", get(&self.count), ms(get(&self.ns)), ms(get(&self.max_ns)), spread.join(", "))
    }
}

pub struct Stats {
    /// Pipelines made, creation calls that failed, and pipelines a draw or dispatch has bound.
    pub made: AtomicU64,
    pub refused: AtomicU64,
    pub bound: AtomicU64,
    /// Each creation call, on the title's thread that made it.
    pub calls: Timed,
    /// Of those calls' time: each shader container parsed into its program, each serialized pipeline's blocks parsed
    /// into its programs, each program shared with the ones alive ([`super::compute::shared_native`]), and each
    /// compute pipeline's origin looked up (`entry::from_bvh_builder`).
    pub parses: Timed,
    pub deserializes: Timed,
    pub shares: Timed,
    pub origins: Timed,
    /// Each program translated, from its container to signed DXIL.
    pub translations: Timed,
    /// Each host pipeline's driver compile.
    pub compiles: Timed,
    /// Each draw or dispatch that waited for its pipeline's compile, and pipelines refused after they were handed out
    /// (a compile the host refused, or a build at the first bind).
    pub waits: Timed,
    pub late_refused: AtomicU64,
    /// Draws and dispatches skipped because their pipeline was still compiling (`gpu.skip_compiling`).
    pub skipped: AtomicU64,
    /// Builds for the V# words a bind read (`gpu.specialize_buffers`), and binds of a shape past a pipeline's last,
    /// which took its build that reads each V# as it runs.
    pub shapes: AtomicU64,
    pub past_shapes: AtomicU64,
    /// Pipelines whose programs trace rays, built as nothing while `gpu.raytracing` is off, and the draws and
    /// dispatches that bound one and were skipped.
    pub rays_off: AtomicU64,
    pub rays_skipped: AtomicU64,
}

pub static STATS: Stats = Stats {
    made: AtomicU64::new(0),
    refused: AtomicU64::new(0),
    bound: AtomicU64::new(0),
    calls: Timed::new(),
    parses: Timed::new(),
    deserializes: Timed::new(),
    shares: Timed::new(),
    origins: Timed::new(),
    translations: Timed::new(),
    compiles: Timed::new(),
    waits: Timed::new(),
    late_refused: AtomicU64::new(0),
    skipped: AtomicU64::new(0),
    shapes: AtomicU64::new(0),
    past_shapes: AtomicU64::new(0),
    rays_off: AtomicU64::new(0),
    rays_skipped: AtomicU64::new(0),
};

/// The distinct shader containers creation calls parsed, by the hash each carries.
static CONTAINERS: Mutex<Option<HashSet<[u8; 16]>>> = Mutex::new(None);

/// `container` parsed into its program by `parse`, the time added to the parses and the container to those seen.
pub fn parse<T>(container: &[u8], parse: impl FnOnce() -> T) -> T {
    if let Some(id) = container.get(4..20).and_then(|h| <[u8; 16]>::try_from(h).ok()) {
        CONTAINERS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).insert(id);
    }
    time(&STATS.parses, parse)
}

/// One creation call, timed from `start` until it is dropped; counted as made once `made` is called, else refused.
pub struct Call {
    started: Instant,
    made: bool,
}

impl Call {
    pub fn start() -> Self {
        Call { started: Instant::now(), made: false }
    }

    pub fn made(&mut self) {
        self.made = true;
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        STATS.calls.add(self.started.elapsed());
        let counter = if self.made { &STATS.made } else { &STATS.refused };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// `work`'s result, its time added to `timed`.
pub fn time<T>(timed: &Timed, work: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let out = work();
    timed.add(started.elapsed());
    out
}

/// Driver compiles at least this long are logged (`gpu.slow_compiles`), in milliseconds; 0 logs none.
static SLOW_COMPILE_MS: AtomicU64 = AtomicU64::new(0);

/// Logs each driver compile that takes at least `secs` seconds from now on, naming its programs; 0 logs none.
pub fn set_slow_compiles(secs: u64) {
    SLOW_COMPILE_MS.store(secs.saturating_mul(1000), Ordering::Relaxed);
}

/// A driver compile of `programs`: `work`'s result, its time added to the driver compiles and logged when slow.
pub fn compile<T>(programs: &str, work: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let out = work();
    let took = started.elapsed();
    STATS.compiles.add(took);
    if let Some(line) = slow_compile(took, programs) {
        eprintln!("{line}");
    }
    out
}

/// The line logged for a driver compile of `programs` that took `took`, if `gpu.slow_compiles` asks for it.
fn slow_compile(took: Duration, programs: &str) -> Option<String> {
    let at_least = SLOW_COMPILE_MS.load(Ordering::Relaxed);
    (at_least != 0 && took.as_millis() >= u128::from(at_least))
        .then(|| format!("xsemu-core: d3d12_xs: a driver compile took {:.1} s: {programs}", took.as_secs_f64()))
}

/// The stop notes' lines.
pub fn status() -> Vec<String> {
    let s = &STATS;
    vec![
        format!(
            "pipelines: {} made, {} bound, {} refused; creation calls {}",
            s.made.load(Ordering::Relaxed),
            s.bound.load(Ordering::Relaxed),
            s.refused.load(Ordering::Relaxed),
            s.calls.describe()
        ),
        format!(
            "pipelines: container parses in creation calls {}, {} distinct containers",
            s.parses.describe(),
            CONTAINERS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, HashSet::len)
        ),
        format!(
            "pipelines: serialized pipelines parsed {}; programs shared {}; origins looked up {}",
            s.deserializes.describe(),
            s.shares.describe(),
            s.origins.describe()
        ),
        format!("pipelines: translations {}", s.translations.describe()),
        format!("pipelines: driver compiles {}", s.compiles.describe()),
        format!("pipelines: compiles {}", compiles()),
        format!(
            "pipelines: tracing rays with gpu.raytracing off {}, their draws and dispatches skipped {}",
            s.rays_off.load(Ordering::Relaxed),
            s.rays_skipped.load(Ordering::Relaxed)
        ),
        format!(
            "pipelines: builds for the V# words bound {}; binds past a pipeline's last shape {}",
            s.shapes.load(Ordering::Relaxed),
            s.past_shapes.load(Ordering::Relaxed)
        ),
        format!("pipelines: translation cache {}", xsemu_shader::cache::describe()),
        format!("pipelines: compiled-pipeline cache {}", super::pipeline_cache::describe()),
        format!("pipelines: record {}", super::record::describe()),
    ]
}

/// Where driver compiles run, how long draws and dispatches waited for them, and how many the host refused late.
fn compiles() -> String {
    if !super::compile::is_async() {
        return "in each creation call".into();
    }
    let s = &STATS;
    format!(
        "on {}; waited for {}; refused after creation {}",
        super::compile::describe(),
        s.waits.describe(),
        s.late_refused.load(Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_is_totalled_with_its_longest_and_spread() {
        let t = Timed::new();
        for ms in [0, 1, 3, 30, 250] {
            t.add(Duration::from_millis(ms));
        }
        assert_eq!(t.count.load(Ordering::Relaxed), 5);
        assert_eq!(t.ns.load(Ordering::Relaxed), 284_000_000);
        assert_eq!(t.max_ns.load(Ordering::Relaxed), 250_000_000);
        let spread: Vec<u64> = t.spread.iter().map(|n| n.load(Ordering::Relaxed)).collect();
        assert_eq!(spread, [2, 1, 0, 1, 1]);
        assert_eq!(t.describe(), "5, 284.0 ms (longest 250.0 ms; <=1 ms 2, <=5 ms 1, <=20 ms 0, <=100 ms 1, more 1)");
    }

    #[test]
    fn slow_compiles_are_logged_from_the_setting_on() {
        let programs = "compute 0123456789abcdef/224 (3 KiB of DXIL, 12 VGPRs), built for any buffer, read as it runs";
        assert_eq!(slow_compile(Duration::from_secs(600), programs), None);
        set_slow_compiles(5);
        assert_eq!(slow_compile(Duration::from_millis(4999), programs), None);
        assert_eq!(
            slow_compile(Duration::from_millis(12_340), programs).as_deref(),
            Some(
                "xsemu-core: d3d12_xs: a driver compile took 12.3 s: compute 0123456789abcdef/224 (3 KiB of DXIL, 12 VGPRs), built for any buffer, read as it runs"
            )
        );
        set_slow_compiles(0);
        assert_eq!(slow_compile(Duration::from_secs(600), programs), None);
    }
}
