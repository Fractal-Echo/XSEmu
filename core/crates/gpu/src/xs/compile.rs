//! Host pipelines compiled off the title's threads (docs/core/ARCHITECTURE.md section 7), under `gpu.async_pipelines`:
//! a creation call hands the title its pipeline at once while its driver compile runs on the `gpu.compile` pool, and
//! the first draw or dispatch that binds it waits for it, its wait timed. Under `gpu.skip_compiling` (on by default)
//! nothing waits: a draw or dispatch whose pipeline is still compiling is skipped and counted, so a slow driver compile
//! never holds the title's submitting thread. With `gpu.async_pipelines` off, each compile runs in its creation call.
//!
//! The pool has `gpu.compile_threads` threads, live: 0 is the PC's hardware threads less [`RESERVE`]. It runs the job
//! a draw or dispatch is blocked on first, then the ones a skipped draw bound, then the ones a creation call made
//! ahead, each kind first come first served. Plain Rust.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

use xsemu_telemetry::thread::{Role, spawn};

use super::pipeline_stats::STATS;

static ASYNC: AtomicBool = AtomicBool::new(false);
static SKIP: AtomicBool = AtomicBool::new(true);
static LAZY: AtomicBool = AtomicBool::new(false);
static SPECIALIZE: AtomicBool = AtomicBool::new(true);

/// Builds each pipeline when a draw or dispatch first binds it from now on (`gpu.lazy_pipelines`), or in its creation
/// call.
pub fn set_lazy(on: bool) {
    LAZY.store(on, Ordering::Relaxed);
}

pub fn is_lazy() -> bool {
    LAZY.load(Ordering::Relaxed)
}

/// Builds each lazy pipeline made from now on for the V# words its binds read (`gpu.specialize_buffers`), or once
/// for any.
pub fn set_specialize(on: bool) {
    SPECIALIZE.store(on, Ordering::Relaxed);
}

pub fn specializes() -> bool {
    SPECIALIZE.load(Ordering::Relaxed)
}

/// What a pipeline whose programs trace rays is built as while `gpu.raytracing` is off, and what each draw or dispatch
/// that binds it fails with: it is skipped and counted (`pipeline_stats::STATS.rays_skipped`), not logged as a failure.
/// A customer HRESULT, so no host call answers with it.
pub const RAYS_OFF: super::com::Hresult = 0xA058_0001_u32 as i32;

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

/// How much a job on the pool is needed now; the pool runs the most needed first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Need {
    /// Made in a creation call, before anything binds it.
    Ahead,
    /// Bound by a draw or dispatch, skipped while it is made.
    Bound,
    /// A draw or dispatch waits for it.
    Blocking,
}

/// A value made on the pool, or already made.
pub struct Pending<T>(Arc<Slot<T>>);

struct Slot<T> {
    value: OnceLock<T>,
    then: Mutex<Vec<Then<T>>>,
    wanted: Arc<Wanted>,
}

/// How much a job is wanted, which the pool and the large compiles' memory gate take the most wanted first by.
struct Wanted {
    /// The most it has been needed, as a [`Need`]: what it was submitted with, raised by [`Pending::try_get`] and
    /// [`Pending::get`] while it waits.
    need: AtomicU8,
    /// The draws and dispatches skipped while it was made ([`Pending::try_get`]).
    skips: AtomicU64,
    since: Instant,
}

/// The time waited that counts as much as one skipped draw or dispatch, so a job nothing skips much still comes up.
const AGING: std::time::Duration = std::time::Duration::from_millis(100);

impl Wanted {
    fn new(need: Need) -> Wanted {
        Wanted { need: AtomicU8::new(need as u8), skips: AtomicU64::new(0), since: Instant::now() }
    }

    /// How much it is wanted among the jobs needed as much: the draws and dispatches it kept from running, and its age.
    fn score(&self, now: Instant) -> u64 {
        self.skips.load(Ordering::Relaxed) + (now.saturating_duration_since(self.since).as_millis() / AGING.as_millis()) as u64
    }
}

impl<T> Slot<T> {
    fn new(value: OnceLock<T>, need: Need) -> Self {
        Slot { value, then: Mutex::new(Vec::new()), wanted: Arc::new(Wanted::new(need)) }
    }

    /// The job's name in the pool's queue.
    fn id(self: &Arc<Self>) -> usize {
        Arc::as_ptr(self) as usize
    }
}

impl<T: Send + Sync + 'static> Pending<T> {
    pub fn ready(value: T) -> Self {
        Pending(Arc::new(Slot::new(OnceLock::from(value), Need::Blocking)))
    }

    /// `make`'s value, made on the pool as `need`s it, or now when compiles don't run there or the pool can't start.
    pub fn make(need: Need, make: impl FnOnce() -> T + Send + 'static) -> Self {
        Self::make_with(is_async(), need, make)
    }

    pub(super) fn make_with(on_pool: bool, need: Need, make: impl FnOnce() -> T + Send + 'static) -> Self {
        if !on_pool {
            return Pending::ready(make());
        }
        let slot = Arc::new(Slot::new(OnceLock::new(), need));
        let job: Job = {
            let slot = slot.clone();
            Box::new(move || {
                let _need = Needed::enter(&slot.wanted);
                let _ = slot.value.set(make());
                let value = slot.value.get().expect("just set");
                for then in std::mem::take(&mut *slot.then.lock().unwrap_or_else(|e| e.into_inner())) {
                    then(value);
                }
            })
        };
        match pool() {
            Some(pool) => pool.submit(slot.id(), need, slot.wanted.clone(), job),
            None => job(),
        }
        Pending(slot)
    }

    /// The value, waiting for it while it's being made, its job first in the pool's queue; a wait is timed.
    pub fn get(&self) -> &T {
        if let Some(v) = self.0.value.get() {
            return v;
        }
        self.need(Need::Blocking);
        let started = Instant::now();
        let v = self.0.value.wait();
        STATS.waits.add(started.elapsed());
        v
    }

    /// The value once it's made, without waiting. While it isn't, its job goes ahead of the ones made ahead and is
    /// counted as one more draw or dispatch skipped for it: a draw or dispatch bound it.
    pub fn try_get(&self) -> Option<&T> {
        let value = self.0.value.get();
        if value.is_none() {
            self.0.wanted.skips.fetch_add(1, Ordering::Relaxed);
            self.need(Need::Bound);
        }
        value
    }

    /// The value once it's made, changing nothing about its job.
    pub fn peek(&self) -> Option<&T> {
        self.0.value.get()
    }

    /// Moves the job behind the others needed as much, if it is still waiting and was needed less.
    fn need(&self, need: Need) {
        if self.0.wanted.need.fetch_max(need as u8, Ordering::Relaxed) < need as u8
            && let Some(pool) = pool()
        {
            pool.promote(self.0.id(), need);
        }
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

/// The compile threads and the jobs waiting for one.
struct Pool {
    queue: Mutex<Queue>,
    ready: Condvar,
    /// Threads running a job.
    busy: AtomicUsize,
    /// The threads it was last sized to.
    target: AtomicUsize,
}

#[derive(Default)]
struct Queue {
    /// The jobs waiting, each with its slot's id and how much it is wanted, by [`Need`].
    jobs: [VecDeque<(usize, Arc<Wanted>, Job)>; 3],
    /// Threads running the pool, and how many should: one past it stops after its job.
    threads: usize,
    target: usize,
    /// Threads lent to the pool for those held in [`admit`] waiting for memory, at most `target`.
    lent: usize,
    /// Threads started so far, the next one's number.
    started: usize,
}

impl Queue {
    /// The most needed job: of the jobs bound by draws and dispatches, the one they skipped most for its age
    /// ([`Wanted::score`]); of the others, the first come.
    fn next(&mut self) -> Option<Job> {
        let level = self.jobs.iter().rposition(|jobs| !jobs.is_empty())?;
        let jobs = &mut self.jobs[level];
        let at = if level == Need::Bound as usize {
            let now = Instant::now();
            (0..jobs.len()).max_by_key(|&i| (jobs[i].1.score(now), std::cmp::Reverse(i)))?
        } else {
            0
        };
        jobs.remove(at).map(|(_, _, job)| job)
    }

    /// Threads the pool runs now: its size and the threads lent to it.
    fn wanted_threads(&self) -> usize {
        self.target + self.lent
    }
}

impl Pool {
    fn new() -> Self {
        Pool { queue: Mutex::new(Queue::default()), ready: Condvar::new(), busy: AtomicUsize::new(0), target: AtomicUsize::new(0) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn submit(&self, id: usize, need: Need, wanted: Arc<Wanted>, job: Job) {
        self.lock().jobs[need as usize].push_back((id, wanted, job));
        self.ready.notify_one();
    }

    /// Moves the job of slot `id` behind the jobs needed as much as `need`, if it is still waiting as one needed
    /// less.
    fn promote(&self, id: usize, need: Need) {
        let mut q = self.lock();
        let (lower, higher) = q.jobs.split_at_mut(need as usize);
        for jobs in lower {
            if let Some(i) = jobs.iter().position(|(j, ..)| *j == id)
                && let Some(job) = jobs.remove(i)
            {
                higher[0].push_back(job);
                return;
            }
        }
    }

    fn run(&self) {
        #[cfg(windows)]
        below_normal();
        loop {
            let job = {
                let mut q = self.lock();
                loop {
                    if q.threads > q.wanted_threads() {
                        q.threads -= 1;
                        return;
                    }
                    match q.next() {
                        Some(job) => {
                            self.busy.fetch_add(1, Ordering::Relaxed);
                            break job;
                        }
                        None => q = self.ready.wait(q).unwrap_or_else(|e| e.into_inner()),
                    }
                }
            };
            job();
            self.busy.fetch_sub(1, Ordering::Relaxed);
            self.ready.notify_one();
        }
    }

    /// Starts threads, or has the extra ones stop after their job, until `target` run; how many run.
    fn resize(&'static self, target: usize) -> usize {
        let mut q = self.lock();
        q.target = target;
        self.target.store(target, Ordering::Relaxed);
        let threads = self.start(q);
        self.ready.notify_all();
        threads
    }

    /// Lends the pool a thread while one of its threads is held waiting for memory, so the jobs behind it still run, or
    /// takes one back once that thread goes on; at most as many as the pool's size are lent.
    fn lend(&'static self, more: bool) -> bool {
        let mut q = self.lock();
        if more {
            if q.lent >= q.target {
                return false;
            }
            q.lent += 1;
            self.start(q);
        } else {
            q.lent -= 1;
            drop(q);
            self.ready.notify_all();
        }
        true
    }

    /// Starts threads until [`Queue::wanted_threads`] run; how many of the pool's size run.
    fn start(&'static self, mut q: std::sync::MutexGuard<'_, Queue>) -> usize {
        while q.threads < q.wanted_threads() {
            let k = q.started;
            q.started += 1;
            match spawn(&format!("gpu.compile-{k}"), Role::ShaderCompile, || self.run()) {
                Ok(_) => q.threads += 1,
                Err(e) => {
                    eprintln!("xsemu-core: gpu.compile_threads: a compile thread didn't start: {e}");
                    break;
                }
            }
        }
        q.threads.min(q.target)
    }
}

/// Hardware threads `gpu.compile_threads` 0 leaves to the title and the Core's other threads. Measured in a title run on
/// a 24-thread PC (`telemetry.busy_cores`): everything but the compiles kept 0.9 cores busy on average and 2.75 at the
/// 95th percentile, with loading peaks near 9 that the compile threads, below normal priority, give way to. Cold
/// compiles of 24 large pipelines on an RTX 3080 took 498 s on 4 threads, 222 s on 12, 196 s on 18 and 150 s on 24.
pub const RESERVE: usize = 4;

/// DXIL from which a pipeline's driver compile is large. Measured one compile at a time in a title run on an RTX 3080:
/// pipelines of 150 KiB of DXIL or more took 10–47 s each and held 0.6–0.8 GB more private memory at their peak, most
/// under 40 KiB held less than 150 MB.
const LARGE_DXIL: usize = 150 << 10;

/// What a large driver compile is taken to hold at its peak.
const LARGE_PEAK: u64 = 800 << 20;

/// Available physical memory the large compiles leave to the title and the rest of the PC.
const MEMORY_FLOOR: u64 = 3 << 30;

/// The large driver compiles running and the ones waiting for memory to start, and times one waited.
static LARGE: Mutex<Large> = Mutex::new(Large { running: 0, waiting: Vec::new() });
static LARGE_ENDED: Condvar = Condvar::new();
static HELD: AtomicUsize = AtomicUsize::new(0);

struct Large {
    running: usize,
    /// Each waiting compile's [`Needed`]: the address of how much its job is wanted, 0 for one compiled where it's
    /// asked for.
    waiting: Vec<usize>,
}

thread_local! {
    /// How much the job this thread runs is wanted ([`Needed`]), by address; 0 outside a job.
    static NEED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The job a thread runs, for [`admit`]: how much it is wanted, as [`Pending::try_get`] and [`Pending::get`] raise it
/// while it waits.
struct Needed(usize);

impl Needed {
    /// The thread runs the job `wanted` this much until this is dropped.
    fn enter(wanted: &Wanted) -> Needed {
        Needed(NEED.replace(wanted as *const Wanted as usize))
    }
}

impl Drop for Needed {
    fn drop(&mut self) {
        NEED.set(self.0);
    }
}

/// How much the job at `at`, a [`Needed`] address, is wanted: its need and its score; as much as a blocked draw's,
/// and before any, where a compile isn't a job's.
fn wanted_at(at: usize, now: Instant) -> (u8, u64) {
    if at == 0 {
        return (Need::Blocking as u8, u64::MAX);
    }
    // SAFETY: how much a job still running is wanted: a waiter's job runs until it leaves `Large::waiting`.
    let w = unsafe { &*(at as *const Wanted) };
    (w.need.load(Ordering::Relaxed), w.score(now))
}

/// Whether a compile wanted as much as `mine` goes before the `waiting` ones: none of them is wanted more.
fn first(mine: (u8, u64), mut waiting: impl Iterator<Item = (u8, u64)>) -> bool {
    waiting.all(|w| w <= mine)
}

/// A driver compile let start, its place among the large ones given back when it is dropped.
pub struct Admitted(bool);

impl Drop for Admitted {
    fn drop(&mut self) {
        if self.0 {
            LARGE.lock().unwrap_or_else(|e| e.into_inner()).running -= 1;
            LARGE_ENDED.notify_all();
        }
    }
}

/// Waits until a driver compile of `dxil` bytes may start: a small one at once, a large one ([`LARGE_DXIL`]) while the
/// PC's available memory, as the sampler last saw it, holds its peak beside the running ones' ([`room`]) and no large
/// one waiting is wanted more ([`first`]): a draw that comes to wait on a compile held back gets it next, and the one
/// skipped most for its age goes before the rest. While a pool thread is held here, the pool is lent another, so
/// the small compiles behind it still run.
pub fn admit(dxil: usize) -> Admitted {
    if dxil < LARGE_DXIL {
        return Admitted(false);
    }
    let me = NEED.get();
    let mut large = LARGE.lock().unwrap_or_else(|e| e.into_inner());
    large.waiting.push(me);
    let (mut asked, mut lent) = (false, false);
    loop {
        let now = Instant::now();
        let go = first(wanted_at(me, now), large.waiting.iter().map(|&w| wanted_at(w, now)))
            && xsemu_telemetry::sampler::try_latest().is_none_or(|s| s.system.available == 0 || room(s.system.available, large.running));
        if go {
            break;
        }
        HELD.fetch_add(1, Ordering::Relaxed);
        if !asked && me != 0 {
            asked = true;
            drop(large);
            lent = pool().is_some_and(|p| p.lend(true));
            large = LARGE.lock().unwrap_or_else(|e| e.into_inner());
            continue;
        }
        large = LARGE_ENDED.wait_timeout(large, std::time::Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
    }
    let at = large.waiting.iter().position(|&w| w == me).expect("waiting");
    large.waiting.swap_remove(at);
    large.running += 1;
    drop(large);
    LARGE_ENDED.notify_all();
    if lent && let Some(p) = pool() {
        p.lend(false);
    }
    Admitted(true)
}

/// Whether `available` bytes, less [`MEMORY_FLOOR`], hold the peak of each of `running` large compiles and one more.
/// Part of what the running ones hold is already gone from `available`, so this errs low; one always runs.
fn room(available: u64, running: usize) -> bool {
    running == 0 || available.saturating_sub(MEMORY_FLOOR) >= (running as u64 + 1) * LARGE_PEAK
}

/// Runs the calling thread below normal priority, so the title's threads take a core before a compile does.
#[cfg(windows)]
fn below_normal() {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
    // SAFETY: the calling thread's own pseudo-handle.
    if let Err(e) = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) } {
        eprintln!("xsemu-core: gpu.compile_threads: a compile thread kept its priority: {e}");
    }
}

static CONFIGURED: AtomicUsize = AtomicUsize::new(0);
static POOL: OnceLock<Option<&'static Pool>> = OnceLock::new();

/// The PC's hardware threads.
pub fn hardware_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// How many threads compile: `gpu.compile_threads`, or with it 0 the PC's hardware threads less [`RESERVE`], at least
/// one.
pub fn threads() -> usize {
    match CONFIGURED.load(Ordering::Relaxed) {
        0 => hardware_threads().saturating_sub(RESERVE).max(1),
        n => n,
    }
}

/// Sets `gpu.compile_threads` (0 for the PC's hardware threads less [`RESERVE`]), resizing the pool if it runs and
/// was sized otherwise; called each frame, it also catches a pool that started as the setting changed.
pub fn set_threads(n: usize) {
    CONFIGURED.store(n, Ordering::Relaxed);
    if let Some(Some(pool)) = POOL.get()
        && pool.target.load(Ordering::Relaxed) != threads()
    {
        pool.resize(threads());
    }
}

/// The pool, its threads started the first time; `None` when none would start.
fn pool() -> Option<&'static Pool> {
    *POOL.get_or_init(|| {
        let pool: &'static Pool = Box::leak(Box::new(Pool::new()));
        let _ = spawn("diag.compile-queue", Role::Telemetry, || loop {
            std::thread::sleep(std::time::Duration::from_secs(10));
            eprintln!("xsemu-core: queue diag: {}; driver compiles {}", describe(), STATS.compiles.count.load(Ordering::Relaxed));
        });
        (pool.resize(threads()) > 0).then_some(pool)
    })
}

/// The pool's threads, how many run a job, and the jobs waiting by [`Need`] (`Need as usize`); before it starts, the
/// threads it would start and nothing else.
pub fn load() -> (usize, usize, [usize; 3]) {
    match POOL.get() {
        Some(Some(pool)) => {
            let q = pool.lock();
            (q.threads.min(q.target), pool.busy.load(Ordering::Relaxed), q.jobs.each_ref().map(VecDeque::len))
        }
        _ => (threads(), 0, [0; 3]),
    }
}

/// The pool as the overlay and the stop notes say it: its size and where that comes from, its threads busy and the
/// jobs waiting.
pub fn describe() -> String {
    let (threads, busy, [ahead, bound, blocking]) = load();
    let size = match CONFIGURED.load(Ordering::Relaxed) {
        0 => format!("{} hardware less {RESERVE}", hardware_threads()),
        _ => "gpu.compile_threads".to_string(),
    };
    let queued = ahead + bound + blocking;
    let held = HELD.load(Ordering::Relaxed);
    let held = if held > 0 { format!("; large compiles held back for memory {held} times") } else { String::new() };
    format!("{threads} threads ({size}), {busy} busy; {queued} queued: {blocking} a draw waits on, {bound} bound, {ahead} made ahead{held}")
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
        let made = Pending::make_with(true, Need::Ahead, move || {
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

    fn drain(pool: &Pool) {
        loop {
            let job = pool.lock().next();
            match job {
                Some(job) => job(),
                None => break,
            }
        }
    }

    #[test]
    fn a_large_compile_starts_while_available_memory_holds_each_running_ones_peak_and_its_own() {
        assert!(room(0, 0), "one always runs");
        assert!(!room(MEMORY_FLOOR, 1));
        assert!(room(MEMORY_FLOOR + 2 * LARGE_PEAK, 1), "two peaks above the floor");
        assert!(!room(MEMORY_FLOOR + 2 * LARGE_PEAK, 2));
        assert!(!room(MEMORY_FLOOR + 10 * LARGE_PEAK - 1, 9), "below by a byte");
    }

    #[test]
    fn only_a_large_compile_takes_a_place_among_the_large_ones() {
        let large = || LARGE.lock().unwrap().running;
        let small = admit(LARGE_DXIL - 1);
        assert_eq!(large(), 0);
        let big = admit(LARGE_DXIL);
        assert_eq!(large(), 1);
        drop((small, big));
        assert_eq!(large(), 0);
    }

    #[test]
    fn a_large_compile_waits_for_the_waiting_ones_wanted_more() {
        let (ahead, bound, blocking) = (Need::Ahead as u8, Need::Bound as u8, Need::Blocking as u8);
        assert!(first((ahead, 0), [(ahead, 0), (ahead, 0)].into_iter()), "as wanted as the rest: any of them");
        assert!(!first((ahead, 9), [(ahead, 0), (bound, 0)].into_iter()), "one a skipped draw bound goes first");
        assert!(!first((bound, 3), [(bound, 5)].into_iter()), "then the one skipped more for its age");
        assert!(first((blocking, 0), [(ahead, 0), (bound, 99), (blocking, 0)].into_iter()));
    }

    #[test]
    fn a_job_says_how_much_it_is_wanted_as_that_rises_and_a_compile_outside_one_comes_first() {
        let now = Instant::now();
        assert_eq!(wanted_at(NEED.get(), now), (Need::Blocking as u8, u64::MAX));
        let (tell, told) = mpsc::channel();
        let _pending = Pending::make_with(true, Need::Ahead, move || tell.send(wanted_at(NEED.get(), Instant::now()).0).unwrap());
        assert_eq!(told.recv().unwrap(), Need::Ahead as u8, "nothing waits on it, so it's still needed ahead");
        let wanted = Wanted::new(Need::Ahead);
        let entered = Needed::enter(&wanted);
        assert_eq!(wanted_at(NEED.get(), wanted.since).0, Need::Ahead as u8);
        wanted.need.fetch_max(Need::Bound as u8, Ordering::Relaxed);
        wanted.skips.fetch_add(7, Ordering::Relaxed);
        assert_eq!(wanted_at(NEED.get(), wanted.since), (Need::Bound as u8, 7), "raised while it waits");
        drop(entered);
        assert_eq!(NEED.get(), 0, "and none once the job is done");
    }

    #[test]
    fn a_job_scores_one_for_each_skip_and_each_tenth_of_a_second_waited() {
        let wanted = Wanted::new(Need::Bound);
        wanted.skips.fetch_add(5, Ordering::Relaxed);
        assert_eq!(wanted.score(wanted.since), 5);
        assert_eq!(wanted.score(wanted.since + AGING * 30), 35);
    }

    #[test]
    fn of_the_bound_jobs_the_one_skipped_most_for_its_age_runs_first() {
        let mut q = Queue::default();
        let order = Arc::new(Mutex::new(Vec::new()));
        for (name, skips) in [("cold", 0u64), ("hot", 50), ("warm", 10)] {
            let wanted = Arc::new(Wanted::new(Need::Bound));
            wanted.skips.store(skips, Ordering::Relaxed);
            let order = order.clone();
            q.jobs[Need::Bound as usize].push_back((0, wanted, Box::new(move || order.lock().unwrap().push(name))));
        }
        let ahead = order.clone();
        q.jobs[Need::Ahead as usize].push_back((
            0,
            Arc::new(Wanted::new(Need::Ahead)),
            Box::new(move || ahead.lock().unwrap().push("ahead")),
        ));
        while let Some(job) = q.next() {
            job();
        }
        assert_eq!(*order.lock().unwrap(), ["hot", "warm", "cold", "ahead"]);
    }

    #[test]
    fn a_promoted_job_runs_next() {
        let pool = Pool::new();
        let ran = Arc::new(Mutex::new(Vec::new()));
        for id in 1..=3 {
            let ran = ran.clone();
            pool.submit(id, Need::Ahead, Arc::new(Wanted::new(Need::Ahead)), Box::new(move || ran.lock().unwrap().push(id)));
        }
        pool.promote(3, Need::Bound);
        pool.promote(9, Need::Bound);
        drain(&pool);
        assert_eq!(*ran.lock().unwrap(), [3, 1, 2]);
    }

    #[test]
    fn what_a_draw_blocks_on_runs_first_then_what_it_bound_then_what_was_made_ahead_each_in_order() {
        let pool = Pool::new();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let needs = [(1, Need::Ahead), (2, Need::Bound), (3, Need::Ahead), (4, Need::Bound), (5, Need::Ahead), (6, Need::Blocking)];
        for (id, need) in needs {
            let ran = ran.clone();
            pool.submit(id, need, Arc::new(Wanted::new(need)), Box::new(move || ran.lock().unwrap().push(id)));
        }
        pool.promote(5, Need::Bound);
        pool.promote(4, Need::Blocking);
        pool.promote(6, Need::Bound);
        drain(&pool);
        assert_eq!(*ran.lock().unwrap(), [6, 4, 2, 5, 1, 3], "a job is never moved down, and each moves behind its peers");
    }

    #[test]
    fn a_thread_held_for_memory_is_lent_a_stand_in_that_goes_once_it_is_back() {
        let pool: &'static Pool = Box::leak(Box::new(Pool::new()));
        assert_eq!(pool.resize(1), 1);
        assert!(pool.lend(true));
        assert_eq!(pool.lock().threads, 2);
        assert!(!pool.lend(true), "never more lent than the pool's size");
        assert!(pool.lend(false));
        while pool.lock().threads > 1 {
            std::thread::yield_now();
        }
        assert_eq!(pool.resize(0), 0);
    }

    #[test]
    fn the_pool_grows_and_shrinks_between_jobs() {
        let pool: &'static Pool = Box::leak(Box::new(Pool::new()));
        assert_eq!(pool.resize(3), 3);
        let (go, gate) = mpsc::channel::<()>();
        let gate = Arc::new(Mutex::new(gate));
        let (done, finished) = mpsc::channel::<()>();
        for id in 0..3 {
            let (gate, done) = (gate.clone(), done.clone());
            pool.submit(
                id,
                Need::Ahead,
                Arc::new(Wanted::new(Need::Ahead)),
                Box::new(move || {
                    gate.lock().unwrap().recv().unwrap();
                    done.send(()).unwrap();
                }),
            );
        }
        while pool.busy.load(Ordering::SeqCst) < 1 {
            std::thread::yield_now();
        }
        assert_eq!(pool.resize(1), 1, "the extra threads stop once their job is done");
        for _ in 0..3 {
            go.send(()).unwrap();
            finished.recv().unwrap();
        }
        while pool.lock().threads > 1 || pool.busy.load(Ordering::SeqCst) > 0 {
            std::thread::yield_now();
        }
        assert_eq!(pool.resize(4), 4);
        assert_eq!(pool.lock().started, 6, "each thread started has a number of its own");
    }

    #[test]
    fn the_setting_names_the_reserve() {
        let def = crate::SETTINGS.iter().find(|d| d.id == "gpu.compile_threads").expect("the setting");
        assert!(def.help.contains(&format!("less {RESERVE} ")), "{}", def.help);
    }

    #[test]
    fn try_get_never_waits() {
        let (go, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let made = Pending::make_with(true, Need::Ahead, move || {
            gate.lock().unwrap().recv().unwrap();
            5
        });
        assert_eq!(made.try_get(), None, "still being made");
        assert_eq!(made.0.wanted.need.load(Ordering::Relaxed), Need::Bound as u8, "moved ahead of what was made ahead");
        go.send(()).unwrap();
        while made.try_get().is_none() {
            std::thread::yield_now();
        }
        assert_eq!(made.try_get(), Some(&5));
    }
}
