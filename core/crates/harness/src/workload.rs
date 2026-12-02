//! The CPU and RAM side of the workload; it runs anywhere, so its tests run in CI.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use xsemu_settings::{Key, Store};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::thread::{self, Role};

pub const CHUNK: usize = 64 << 20;
/// At most this much title RAM is added or dropped per frame, so a big change doesn't stall.
const RAM_STEP_PER_FRAME: usize = 4;
const WORKER_PERIOD: Duration = Duration::from_millis(10);

struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub struct Keys {
    pub threads: Key<i64>,
    pub busy: Key<i64>,
    pub present_ms: Key<f64>,
    pub hitch_ms: Key<i64>,
    pub hitch_every: Key<i64>,
    pub ram_mb: Key<i64>,
}

impl Keys {
    pub fn new(store: &Store) -> Result<Keys, xsemu_settings::Error> {
        Ok(Keys {
            threads: store.key("harness.cpu_threads")?,
            busy: store.key("harness.cpu_busy")?,
            present_ms: store.key("harness.present_cpu_ms")?,
            hitch_ms: store.key("harness.hitch_ms")?,
            hitch_every: store.key("harness.hitch_every")?,
            ram_mb: store.key("harness.title_ram_mb")?,
        })
    }
}

pub struct Workload {
    store: Arc<Store>,
    keys: Keys,
    workers: Vec<Worker>,
    busy_percent: Arc<AtomicU32>,
    ram: Vec<Vec<u8>>,
    frame: u64,
}

impl Workload {
    pub fn new(store: Arc<Store>) -> Result<Workload, xsemu_settings::Error> {
        let keys = Keys::new(&store)?;
        Ok(Workload { store, keys, workers: Vec::new(), busy_percent: Arc::new(AtomicU32::new(0)), ram: Vec::new(), frame: 0 })
    }

    /// Applies the live settings and does this frame's present-thread work. Called once a frame on
    /// the present thread, before recording.
    pub fn frame(&mut self) {
        self.frame += 1;
        let s = self.store.clone();
        self.busy_percent.store(s.get(self.keys.busy).clamp(0, 100) as u32, Ordering::Relaxed);
        self.set_threads(s.get(self.keys.threads).max(0) as usize);
        self.step_ram(s.get(self.keys.ram_mb).max(0) as usize);
        let mut work = Duration::from_secs_f64(s.get(self.keys.present_ms).max(0.0) / 1000.0);
        let (hitch, every) = (s.get(self.keys.hitch_ms), s.get(self.keys.hitch_every).max(1) as u64);
        if hitch > 0 && self.frame.is_multiple_of(every) {
            work += Duration::from_millis(hitch as u64);
        }
        spin(work);
    }

    /// Idles the workers until the next [`Workload::frame`], which restores their configured load.
    pub fn pause(&self) {
        self.busy_percent.store(0, Ordering::Relaxed);
    }

    pub fn threads(&self) -> usize {
        self.workers.len()
    }

    pub fn ram_bytes(&self) -> usize {
        self.ram.len() * CHUNK
    }

    fn set_threads(&mut self, n: usize) {
        while self.workers.len() > n {
            self.workers.pop();
        }
        while self.workers.len() < n {
            let stop = Arc::new(AtomicBool::new(false));
            let flag = stop.clone();
            let busy = self.busy_percent.clone();
            let name = format!("title-sim/{}", self.workers.len());
            let Ok(t) = thread::spawn(&name, Role::Harness, move || worker(&flag, &busy)) else { return };
            self.workers.push(Worker { stop, thread: Some(t) });
        }
    }

    fn step_ram(&mut self, target_mb: usize) {
        let want = (target_mb << 20).div_ceil(CHUNK);
        for _ in 0..RAM_STEP_PER_FRAME {
            if self.ram.len() > want {
                self.ram.pop();
            } else if self.ram.len() < want {
                let chunk = {
                    let _scope = owner_scope(Owner::TitleGraphics);
                    vec![0x5a; CHUNK]
                };
                self.ram.push(chunk);
            } else {
                break;
            }
        }
    }
}

fn worker(stop: &AtomicBool, busy: &AtomicU32) {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    while !stop.load(Ordering::Relaxed) {
        let start = Instant::now();
        let on = WORKER_PERIOD.mul_f64(f64::from(busy.load(Ordering::Relaxed)) / 100.0);
        while start.elapsed() < on {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
        }
        std::hint::black_box(seed);
        if let Some(rest) = WORKER_PERIOD.checked_sub(start.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

fn spin(d: Duration) {
    let start = Instant::now();
    while start.elapsed() < d {
        std::hint::spin_loop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xsemu_settings::{Source, Value};
    use xsemu_telemetry::Domain;
    use xsemu_telemetry::ledger::LEDGER;

    #[global_allocator]
    static A: xsemu_telemetry::alloc::TaggedAlloc<std::alloc::System> = xsemu_telemetry::alloc::TaggedAlloc::new(std::alloc::System);

    fn workload() -> Workload {
        let store = Arc::new(Store::new(crate::SETTINGS.to_vec()).unwrap());
        Workload::new(store).unwrap()
    }

    #[test]
    fn threads_and_ram_follow_their_settings_live() {
        let mut w = workload();
        w.store.set("harness.present_cpu_ms", Value::Float(0.0), Source::Overlay).unwrap();
        w.store.set("harness.title_ram_mb", Value::Int(128), Source::Overlay).unwrap();
        w.store.set("harness.cpu_threads", Value::Int(3), Source::Overlay).unwrap();
        let before = LEDGER.bytes(Owner::TitleGraphics, Domain::Ram);
        w.frame();
        assert_eq!(w.threads(), 3);
        assert_eq!(w.ram_bytes(), 2 * CHUNK);
        assert_eq!(LEDGER.bytes(Owner::TitleGraphics, Domain::Ram) - before, (2 * CHUNK) as i64, "the tagged allocator charges title RAM");
        // A thread registers itself once it runs, which can be after `frame` returns.
        let harness_names = || thread::registered().into_iter().filter(|n| n.role == Role::Harness).map(|n| n.name).collect::<Vec<_>>();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !harness_names().iter().any(|n| n == "title-sim/2") && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let names = harness_names();
        assert!(names.iter().any(|n| n == "title-sim/2"), "{names:?}");
        w.store.set("harness.cpu_threads", Value::Int(1), Source::Overlay).unwrap();
        w.store.set("harness.title_ram_mb", Value::Int(0), Source::Overlay).unwrap();
        w.frame();
        assert_eq!(w.threads(), 1);
        assert_eq!(w.ram_bytes(), 0);
        assert_eq!(LEDGER.bytes(Owner::TitleGraphics, Domain::Ram), before);
    }

    #[test]
    fn a_hitch_lands_on_its_interval() {
        let mut w = workload();
        for (id, v) in [
            ("harness.present_cpu_ms", 0),
            ("harness.cpu_threads", 0),
            ("harness.title_ram_mb", 0),
            ("harness.hitch_ms", 30),
            ("harness.hitch_every", 2),
        ] {
            w.store.set(id, Value::Int(v), Source::Overlay).unwrap();
        }
        let t = Instant::now();
        w.frame();
        assert!(t.elapsed() < Duration::from_millis(25));
        let t = Instant::now();
        w.frame();
        assert!(t.elapsed() >= Duration::from_millis(30));
    }
}
