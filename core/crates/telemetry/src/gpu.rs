//! What the GPU side reports: the adapter, its memory as DXGI sees it, busy time per frame from
//! timestamp pairs, and busy time per queue. The gpu crate registers a [`GpuProbe`] and its queues,
//! and the sampler reads them.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AdapterInfo {
    pub name: String,
    pub vendor_id: u32,
    pub dedicated_vram: u64,
}

impl AdapterInfo {
    pub fn vendor(&self) -> &'static str {
        match self.vendor_id {
            0x10de => "NVIDIA",
            0x1002 => "AMD",
            0x8086 => "Intel",
            0x1414 => "Microsoft",
            _ => "unknown",
        }
    }
}

/// DXGI's view of the adapter's memory: "local" is VRAM, "non-local" is system memory the GPU maps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuMemory {
    pub local_usage: u64,
    pub local_budget: u64,
    pub nonlocal_usage: u64,
    pub nonlocal_budget: u64,
}

/// The GPU module's background shader compiles, as it last said ([`set_compiles`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Compiles {
    /// Driver compiles running now.
    pub running: u32,
    /// Large ones waiting for the memory gate to let them start.
    pub held: u32,
    /// When the oldest one running started.
    pub oldest: Option<Instant>,
}

static COMPILES: Mutex<Compiles> = Mutex::new(Compiles { running: 0, held: 0, oldest: None });

pub fn set_compiles(compiles: Compiles) {
    *COMPILES.lock().unwrap_or_else(|e| e.into_inner()) = compiles;
}

pub fn compiles() -> Compiles {
    *COMPILES.lock().unwrap_or_else(|e| e.into_inner())
}

pub trait GpuProbe: Send + Sync {
    fn adapter(&self) -> AdapterInfo;
    fn memory(&self) -> GpuMemory;
}

static PROBE: Mutex<Option<Arc<dyn GpuProbe>>> = Mutex::new(None);

pub fn register_probe(probe: Arc<dyn GpuProbe>) {
    *PROBE.lock().unwrap_or_else(|e| e.into_inner()) = Some(probe);
}

pub fn probe() -> Option<Arc<dyn GpuProbe>> {
    PROBE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// GPU busy time from timestamp spans (ticks): the length of their union, so work overlapping on
/// two queues counts once.
pub fn busy_ticks(spans: &mut [(u64, u64)]) -> u64 {
    spans.sort_unstable();
    let mut busy = 0;
    let mut current: Option<(u64, u64)> = None;
    for &(begin, end) in spans.iter() {
        if end <= begin {
            continue;
        }
        current = match current {
            Some((b, e)) if begin <= e => Some((b, e.max(end))),
            Some((b, e)) => {
                busy += e - b;
                Some((begin, end))
            }
            None => Some((begin, end)),
        };
    }
    busy + current.map_or(0, |(b, e)| e - b)
}

pub fn ticks_to_ms(ticks: u64, frequency: u64) -> f32 {
    if frequency == 0 { 0.0 } else { (ticks as f64 * 1000.0 / frequency as f64) as f32 }
}

/// A queue's GPU time over the sampler's window.
#[derive(Clone, Debug, PartialEq)]
pub struct QueueLoad {
    pub name: String,
    /// Busy share of wall time.
    pub load: f32,
}

struct Queue {
    id: u64,
    name: String,
    /// Busy nanoseconds, by when they were read back.
    busy: VecDeque<(Instant, u64)>,
}

static QUEUES: Mutex<Vec<Queue>> = Mutex::new(Vec::new());

/// A queue's place in the books while it lives; its row goes when this drops.
pub struct QueueBook(u64);

impl QueueBook {
    pub fn register(name: &str) -> QueueBook {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        QUEUES.lock().unwrap_or_else(|e| e.into_inner()).push(Queue { id, name: name.to_owned(), busy: VecDeque::new() });
        QueueBook(id)
    }

    /// GPU time the queue spent on work just read back.
    pub fn busy(&self, ns: u64) {
        self.busy_at(Instant::now(), ns);
    }

    fn busy_at(&self, at: Instant, ns: u64) {
        let mut q = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(q) = q.iter_mut().find(|q| q.id == self.0) {
            q.busy.push_back((at, ns));
        }
    }
}

impl Drop for QueueBook {
    fn drop(&mut self) {
        QUEUES.lock().unwrap_or_else(|e| e.into_inner()).retain(|q| q.id != self.0);
    }
}

/// Every live queue's busy share over the `window` before `now`, in the order they were made.
pub fn queue_loads(now: Instant, window: Duration) -> Vec<QueueLoad> {
    let mut q = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
    q.iter_mut()
        .map(|q| {
            while q.busy.front().is_some_and(|(t, _)| now.saturating_duration_since(*t) > window) {
                q.busy.pop_front();
            }
            let ns: u64 = q.busy.iter().map(|(_, ns)| ns).sum();
            QueueLoad { name: q.name.clone(), load: (ns as f64 / window.as_nanos().max(1) as f64).min(1.0) as f32 }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_time_is_the_union_of_spans() {
        let mut spans = vec![(10, 20), (15, 30), (40, 50), (45, 46), (60, 60)];
        assert_eq!(busy_ticks(&mut spans), 30);
        assert_eq!(busy_ticks(&mut []), 0);
    }

    #[test]
    fn queue_time_is_the_busy_share_of_the_window_and_leaves_with_the_queue() {
        let start = Instant::now();
        let a = QueueBook::register("test/direct0");
        let b = QueueBook::register("test/copy0");
        a.busy_at(start, 400_000_000);
        a.busy_at(start + Duration::from_millis(900), 100_000_000);
        b.busy_at(start + Duration::from_millis(500), 50_000_000);
        let mine = |at| queue_loads(at, Duration::from_secs(1)).into_iter().filter(|q| q.name.starts_with("test/")).collect::<Vec<_>>();
        let now = mine(start + Duration::from_millis(1000));
        assert_eq!(
            now.iter().map(|q| (q.name.as_str(), (q.load * 100.0).round())).collect::<Vec<_>>(),
            [("test/direct0", 50.0), ("test/copy0", 5.0)]
        );
        let later = mine(start + Duration::from_millis(1600));
        assert_eq!(later[0].load, 0.1, "the first span left the window");
        drop(b);
        assert_eq!(mine(start + Duration::from_millis(1600)).len(), 1);
    }

    #[test]
    fn ticks_convert_with_the_queue_frequency() {
        assert_eq!(ticks_to_ms(1_000_000, 1_000_000_000), 1.0);
        assert_eq!(ticks_to_ms(5, 0), 0.0);
    }
}
