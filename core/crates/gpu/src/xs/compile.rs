//! Host pipelines compiled off the title's threads (docs/core/ARCHITECTURE.md section 7), under `gpu.async_pipelines`:
//! a creation call hands the title its pipeline at once while its driver compile runs on the `gpu.compile` pool, and
//! the first draw or dispatch that binds it waits for it, its wait timed. Under `gpu.skip_compiling` (on by default)
//! nothing waits: a draw or dispatch whose pipeline is still compiling is skipped and counted, so a slow driver compile
//! never holds the title's submitting thread. With `gpu.async_pipelines` off, each compile runs in its creation call.
//! Plain Rust.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

use xsemu_telemetry::thread::{Role, spawn};

use super::pipeline_stats::STATS;

static ASYNC: AtomicBool = AtomicBool::new(false);
static SKIP: AtomicBool = AtomicBool::new(true);

/// What a draw or dispatch whose pipeline is still compiling fails with, under [`skips`]: it is skipped, and
/// counted rather than logged as a failure.
pub const COMPILING: super::com::Hresult = 0x8000_000a_u32 as i32;

/// Skips draws and dispatches whose pipeline is still compiling from now on, or waits for the compile.
pub fn set_skip(on: bool) {
    SKIP.store(on, Ordering::Relaxed);
}

pub fn skips() -> bool {
    SKIP.load(Ordering::Relaxed)
}

/// Compiles on the pool from now on, or in each creation call.
pub fn set_async(on: bool) {
    ASYNC.store(on, Ordering::Relaxed);
}

/// Whether compiles run on the pool.
pub fn is_async() -> bool {
    ASYNC.load(Ordering::Relaxed)
}

type Then<T> = Box<dyn FnOnce(&T) + Send>;

/// A value made on the pool, or already made.
pub struct Pending<T>(Arc<Slot<T>>);

struct Slot<T> {
    value: OnceLock<T>,
    then: Mutex<Vec<Then<T>>>,
}

impl<T: Send + Sync + 'static> Pending<T> {
    pub fn ready(value: T) -> Self {
        Pending(Arc::new(Slot { value: OnceLock::from(value), then: Mutex::new(Vec::new()) }))
    }

    /// `make`'s value, made on the pool, or now when compiles don't run there or the pool can't start.
    pub fn make(make: impl FnOnce() -> T + Send + 'static) -> Self {
        Self::make_with(is_async(), make)
    }

    fn make_with(on_pool: bool, make: impl FnOnce() -> T + Send + 'static) -> Self {
        if !on_pool {
            return Pending::ready(make());
        }
        let slot = Arc::new(Slot { value: OnceLock::new(), then: Mutex::new(Vec::new()) });
        let job: Job = {
            let slot = slot.clone();
            Box::new(move || {
                let _ = slot.value.set(make());
                let value = slot.value.get().expect("just set");
                for then in std::mem::take(&mut *slot.then.lock().unwrap_or_else(|e| e.into_inner())) {
                    then(value);
                }
            })
        };
        match pool() {
            Some(pool) => pool.submit(job),
            None => job(),
        }
        Pending(slot)
    }

    /// The value, waiting for it while it's being made; a wait is timed.
    pub fn get(&self) -> &T {
        if let Some(v) = self.0.value.get() {
            return v;
        }
        let started = Instant::now();
        let v = self.0.value.wait();
        STATS.waits.add(started.elapsed());
        v
    }

    /// The value once it's made, without waiting.
    pub fn try_get(&self) -> Option<&T> {
        self.0.value.get()
    }

    /// Runs `f` on the value once it's made: now if it is.
    pub fn then(&self, f: impl FnOnce(&T) + Send + 'static) {
        let mut then = self.0.then.lock().unwrap_or_else(|e| e.into_inner());
        match self.0.value.get() {
            Some(v) => {
                drop(then);
                f(v);
            }
            None => then.push(Box::new(f)),
        }
    }
}

type Job = Box<dyn FnOnce() + Send>;

struct Pool {
    jobs: Mutex<VecDeque<Job>>,
    ready: Condvar,
}

impl Pool {
    fn submit(&self, job: Job) {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner()).push_back(job);
        self.ready.notify_one();
    }

    fn run(&self) {
        loop {
            let job = {
                let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    match jobs.pop_front() {
                        Some(job) => break job,
                        None => jobs = self.ready.wait(jobs).unwrap_or_else(|e| e.into_inner()),
                    }
                }
            };
            job();
        }
    }
}

/// How many threads compile: a quarter of the PC's, one to four, leaving the rest to the title.
pub fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get() / 4).clamp(1, 4)
}

/// The pool, its threads started the first time; `None` when none would start.
fn pool() -> Option<&'static Pool> {
    static POOL: OnceLock<Option<&'static Pool>> = OnceLock::new();
    *POOL.get_or_init(|| {
        let pool: &'static Pool = Box::leak(Box::new(Pool { jobs: Mutex::new(VecDeque::new()), ready: Condvar::new() }));
        let started = (0..threads()).filter(|k| {
            spawn(&format!("gpu.compile-{k}"), Role::ShaderCompile, || pool.run())
                .inspect_err(|e| eprintln!("xsemu-core: gpu.async_pipelines: a compile thread didn't start: {e}"))
                .is_ok()
        });
        (started.count() > 0).then_some(pool)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::sync::mpsc;

    #[test]
    fn a_value_is_made_on_the_pool_waited_for_and_handed_to_what_waits_on_it() {
        let (go, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let made = Pending::make_with(true, move || {
            gate.lock().unwrap().recv().unwrap();
            41 + 1
        });
        let seen = Arc::new(AtomicU32::new(0));
        let s = seen.clone();
        made.then(move |&v| s.store(v, Ordering::SeqCst));
        assert_eq!(seen.load(Ordering::SeqCst), 0, "not made yet");
        let waits = STATS.waits.count.load(Ordering::Relaxed);
        go.send(()).unwrap();
        assert_eq!(*made.get(), 42);
        assert!(STATS.waits.count.load(Ordering::Relaxed) <= waits + 1);
        while seen.load(Ordering::SeqCst) == 0 {
            std::thread::yield_now();
        }
        assert_eq!(seen.load(Ordering::SeqCst), 42);
        let s = seen.clone();
        made.then(move |&v| s.store(v + 1, Ordering::SeqCst));
        assert_eq!(seen.load(Ordering::SeqCst), 43, "run at once once made");
        assert_eq!(*Pending::ready(7).get(), 7);
    }

    #[test]
    fn try_get_never_waits() {
        let (go, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let made = Pending::make_with(true, move || {
            gate.lock().unwrap().recv().unwrap();
            5
        });
        assert_eq!(made.try_get(), None, "still being made");
        go.send(()).unwrap();
        assert_eq!(*made.get(), 5);
        assert_eq!(made.try_get(), Some(&5));
    }
}
