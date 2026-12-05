//! Host pipelines compiled off the title's threads (docs/core/ARCHITECTURE.md section 7), under `gpu.async_pipelines`:
//! a creation call hands the title its pipeline at once while its driver compile runs on the `gpu.compile` pool, and
//! the first draw or dispatch that binds it waits for it, its wait timed. Under `gpu.skip_compiling` (on by default)
//! nothing waits: a draw or dispatch whose pipeline is still compiling is skipped and counted, so a slow driver compile
//! never holds the title's submitting thread. With `gpu.async_pipelines` off, each compile runs in its creation call.
//!
//! The pool has `gpu.compile_threads` threads, live: 0 is the PC's hardware threads less [`RESERVE`]. It runs the job
//! a draw or dispatch is blocked on first, then the ones a skipped draw bound, the one skipped most for its age first,
//! then the ones a creation call made ahead, first come first served. Beside them, [`SMALL_LANE`] threads take only
//! jobs judged small ([`small_code`], [`small_dxil`]) and are never held by the large compiles' memory gate, so a short
//! compile a draw needs never waits behind minutes-long ones. Plain Rust.

use std::collections::{BTreeMap, VecDeque};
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
    /// The most its job has been needed, as a [`Need`]: what it was submitted with, raised by [`Pending::try_get`]
    /// and [`Pending::get`] while it waits.
    need: AtomicU8,
    wanted: Arc<Wanted>,
}

/// How much a job bound by draws and dispatches is wanted among its peers: the calls it kept from running, and its age.
#[derive(Debug)]
struct Wanted {
    skips: AtomicU64,
    since: Instant,
}

/// The time waited that counts as much as one skipped draw or dispatch, so a job nothing skips much still comes up.
const AGING: std::time::Duration = std::time::Duration::from_millis(100);

impl Wanted {
    fn new() -> Arc<Wanted> {
        Arc::new(Wanted { skips: AtomicU64::new(0), since: Instant::now() })
    }

    fn score(&self, now: Instant) -> u64 {
        self.skips.load(Ordering::Relaxed) + (now.saturating_duration_since(self.since).as_millis() / AGING.as_millis()) as u64
    }
}

impl<T> Slot<T> {
    fn new(value: OnceLock<T>, need: Need) -> Self {
        Slot { value, then: Mutex::new(Vec::new()), need: AtomicU8::new(need as u8), wanted: Wanted::new() }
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
    /// A job judged `small` may also run on the small lane.
    pub fn make(need: Need, small: bool, make: impl FnOnce() -> T + Send + 'static) -> Self {
        Self::make_with(is_async(), need, small, make)
    }

    pub(super) fn make_with(on_pool: bool, need: Need, small: bool, make: impl FnOnce() -> T + Send + 'static) -> Self {
        if !on_pool {
            return Pending::ready(make());
        }
        let slot = Arc::new(Slot::new(OnceLock::new(), need));
        let queued = Instant::now();
        let job: Job = {
            let slot = slot.clone();
            Box::new(move || {
                let _need = Needed::enter(&slot.need);
                let _ = slot.value.set(make());
                if small { &STATS.small_made } else { &STATS.other_made }.add(queued.elapsed());
                let value = slot.value.get().expect("just set");
                for then in std::mem::take(&mut *slot.then.lock().unwrap_or_else(|e| e.into_inner())) {
                    then(value);
                }
            })
        };
        match pool() {
            Some(pool) => pool.submit_wanted(slot.id(), need, small, slot.wanted.clone(), job),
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

    /// The value once it's made, without waiting. While it isn't, its job goes ahead of the ones made ahead: a draw
    /// or dispatch bound it.
    pub fn try_get(&self) -> Option<&T> {
        let value = self.0.value.get();
        if value.is_none() {
            self.0.wanted.skips.fetch_add(1, Ordering::Relaxed);
            self.need(Need::Bound);
        }
        value
    }

    /// Moves the job behind the others needed as much, if it is still waiting and was needed less.
    fn need(&self, need: Need) {
        if self.0.need.fetch_max(need as u8, Ordering::Relaxed) < need as u8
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

/// The compile threads and the jobs waiting for one: `gpu.compile_threads` that take any job, and the small lane's.
struct Pool {
    queue: Mutex<Queue>,
    ready: Condvar,
    /// Threads running a job.
    busy: AtomicUsize,
    /// The threads it was last sized to.
    target: AtomicUsize,
}

/// A job waiting, with its slot's id, whether it is judged small and how much it is wanted.
type Queued = (usize, bool, Arc<Wanted>, Job);

#[derive(Default)]
struct Queue {
    /// The jobs waiting by [`Need`].
    jobs: [VecDeque<Queued>; 3],
    /// Threads running the pool, and how many should: one past it stops after its job.
    threads: usize,
    target: usize,
    /// Threads started so far, the next one's number.
    started: usize,
    /// The small lane's threads running.
    small_threads: usize,
}

impl Queue {
    /// The most needed job, or with `small_only`, the most needed of those judged small: of the jobs bound by draws
    /// and dispatches, the one they skipped most for its age ([`Wanted::score`]); of the others, the first come.
    fn next(&mut self, small_only: bool) -> Option<Job> {
        let now = Instant::now();
        self.jobs.iter_mut().enumerate().rev().find_map(|(level, jobs)| {
            let mut takes = jobs.iter().enumerate().filter(|(_, (_, small, ..))| *small || !small_only);
            let (at, _) = if level == Need::Bound as usize {
                takes.max_by_key(|&(i, (_, _, wanted, _))| (wanted.score(now), std::cmp::Reverse(i)))?
            } else {
                takes.next()?
            };
            jobs.remove(at).map(|(.., job)| job)
        })
    }

    /// The jobs waiting judged small.
    fn small(&self) -> usize {
        self.jobs.iter().map(|jobs| jobs.iter().filter(|(_, small, ..)| *small).count()).sum()
    }
}

impl Pool {
    fn new() -> Self {
        Pool { queue: Mutex::new(Queue::default()), ready: Condvar::new(), busy: AtomicUsize::new(0), target: AtomicUsize::new(0) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues `job`; every thread is woken, since only some may take it.
    #[cfg(test)]
    fn submit(&self, id: usize, need: Need, small: bool, job: Job) {
        self.submit_wanted(id, need, small, Wanted::new(), job);
    }

    fn submit_wanted(&self, id: usize, need: Need, small: bool, wanted: Arc<Wanted>, job: Job) {
        self.lock().jobs[need as usize].push_back((id, small, wanted, job));
        self.ready.notify_all();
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

    /// Runs jobs as one of `gpu.compile_threads`, or with `small_lane`, only those judged small.
    fn run(&self, small_lane: bool) {
        #[cfg(windows)]
        below_normal();
        SMALL_LANE_THREAD.set(small_lane);
        loop {
            let job = {
                let mut q = self.lock();
                loop {
                    if !small_lane && q.threads > q.target {
                        q.threads -= 1;
                        return;
                    }
                    match q.next(small_lane) {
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
        while q.threads < q.target {
            let k = q.started;
            q.started += 1;
            match spawn(&format!("gpu.compile-{k}"), Role::ShaderCompile, || self.run(false)) {
                Ok(_) => q.threads += 1,
                Err(e) => {
                    eprintln!("xsemu-core: gpu.compile_threads: a compile thread didn't start: {e}");
                    break;
                }
            }
        }
        let threads = q.threads.min(q.target);
        drop(q);
        self.ready.notify_all();
        threads
    }

    /// Starts the small lane's [`SMALL_LANE`] threads; how many run.
    fn start_small_lane(&'static self) -> usize {
        let mut q = self.lock();
        while q.small_threads < SMALL_LANE {
            let k = q.small_threads;
            match spawn(&format!("gpu.compile-small-{k}"), Role::ShaderCompile, || self.run(true)) {
                Ok(_) => q.small_threads += 1,
                Err(e) => {
                    eprintln!("xsemu-core: gpu.compile_threads: a small-lane compile thread didn't start: {e}");
                    break;
                }
            }
        }
        q.small_threads
    }
}

/// Threads beside `gpu.compile_threads` that take only jobs judged small, so a short compile a draw needs runs while
/// every other thread is in a long one or held for memory. Run 499 (CAPA-127, 600 s): 1,469 jobs queued at the end
/// behind driver compiles of 10–131 s, and a dispatch on a 464-byte compute program skipped all run.
pub const SMALL_LANE: usize = 2;

/// GFX10 code, in bytes over a pipeline's programs, up to which its job is judged small before its DXIL is known.
pub const SMALL_CODE: usize = 4 << 10;

/// DXIL below which a driver compile is judged small: most compiles under 40 KiB held less than 150 MB at their peak.
const SMALL_DXIL: usize = 40 << 10;

/// Whether a job building programs of `code` bytes of GFX10 code in all is judged small.
pub fn small_code(code: usize) -> bool {
    code <= SMALL_CODE
}

/// Whether a driver compile of `dxil` bytes is judged small.
pub fn small_dxil(dxil: usize) -> bool {
    dxil < SMALL_DXIL
}

thread_local! {
    /// Whether this thread is one of the small lane's.
    static SMALL_LANE_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Driver compiles on the small lane whose DXIL turned out not small ([`small_dxil`]): judged small by their code.
static MISJUDGED: AtomicUsize = AtomicUsize::new(0);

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
    /// Each waiting compile's [`Needed`]: the address of its job's need, 0 for one compiled where it's asked for.
    waiting: Vec<usize>,
}

thread_local! {
    /// The need of the job this thread runs ([`Needed`]), by address; 0 outside a job.
    static NEED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The job a thread runs, for [`admit`]: its need, as [`Pending::try_get`] and [`Pending::get`] raise it while it
/// waits.
struct Needed(usize);

impl Needed {
    /// The thread runs the job whose need is `need` until this is dropped.
    fn enter(need: &AtomicU8) -> Needed {
        Needed(NEED.replace(need as *const AtomicU8 as usize))
    }
}

impl Drop for Needed {
    fn drop(&mut self) {
        NEED.set(self.0);
    }
}

/// The need at `at`, a [`Needed`] address: as much as a blocked draw's where a compile isn't a job's.
fn need_at(at: usize) -> u8 {
    if at == 0 {
        return Need::Blocking as u8;
    }
    // SAFETY: the need of a job still running: a waiter's job runs until it leaves `Large::waiting`.
    unsafe { &*(at as *const AtomicU8) }.load(Ordering::Relaxed)
}

/// Whether a compile needed as much as `mine` goes before the `waiting` ones: none of them is needed more.
fn first(mine: u8, mut waiting: impl Iterator<Item = u8>) -> bool {
    waiting.all(|w| w <= mine)
}

/// The driver compiles running, by when each started, and how many large ones wait at the gate: told to the
/// telemetry as they change, for the verdict's background line.
static RUNNING: Mutex<Running> = Mutex::new(Running { next: 0, started: BTreeMap::new(), held: 0 });

struct Running {
    next: u64,
    started: BTreeMap<u64, Instant>,
    held: u32,
}

impl Running {
    fn publish(&self) {
        xsemu_telemetry::gpu::set_compiles(xsemu_telemetry::gpu::Compiles {
            running: self.started.len() as u32,
            held: self.held,
            oldest: self.started.values().next().copied(),
        });
    }

    fn start(&mut self) -> u64 {
        let id = self.next;
        self.next += 1;
        self.started.insert(id, Instant::now());
        self.publish();
        id
    }

    fn hold(&mut self, by: i32) {
        self.held = self.held.saturating_add_signed(by);
        self.publish();
    }
}

fn running() -> std::sync::MutexGuard<'static, Running> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// A driver compile let start: counted running until it is dropped, and with `large`, its place among the large ones
/// given back then.
pub struct Admitted {
    large: bool,
    id: u64,
}

impl Drop for Admitted {
    fn drop(&mut self) {
        let mut running = running();
        running.started.remove(&self.id);
        running.publish();
        drop(running);
        if self.large {
            LARGE.lock().unwrap_or_else(|e| e.into_inner()).running -= 1;
            LARGE_ENDED.notify_all();
        }
    }
}

/// Waits until a driver compile of `dxil` bytes may start: a small one at once, a large one ([`LARGE_DXIL`]) while the
/// PC's available memory, as the sampler last saw it, holds its peak beside the running ones' ([`room`]) and no large
/// one waiting is needed more ([`first`]), so a draw that comes to wait on a compile held back gets it next. On the
/// small lane nothing waits: one judged small by its code that turns out large is counted, and takes its place among
/// the large ones at once.
pub fn admit(dxil: usize) -> Admitted {
    let small_lane = SMALL_LANE_THREAD.get();
    if small_lane && !small_dxil(dxil) {
        MISJUDGED.fetch_add(1, Ordering::Relaxed);
    }
    if dxil < LARGE_DXIL {
        return Admitted { large: false, id: running().start() };
    }
    let mut large = LARGE.lock().unwrap_or_else(|e| e.into_inner());
    if small_lane {
        large.running += 1;
        return Admitted { large: true, id: running().start() };
    }
    let me = NEED.get();
    large.waiting.push(me);
    running().hold(1);
    loop {
        let go = first(need_at(me), large.waiting.iter().map(|&w| need_at(w)))
            && xsemu_telemetry::sampler::try_latest().is_none_or(|s| s.system.available == 0 || room(s.system.available, large.running));
        if go {
            break;
        }
        HELD.fetch_add(1, Ordering::Relaxed);
        large = LARGE_ENDED.wait_timeout(large, std::time::Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
    }
    let at = large.waiting.iter().position(|&w| w == me).expect("waiting");
    large.waiting.swap_remove(at);
    large.running += 1;
    drop(large);
    LARGE_ENDED.notify_all();
    let mut running = running();
    running.hold(-1);
    Admitted { large: true, id: running.start() }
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
        pool.start_small_lane();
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

/// The small lane as the overlay and the stop notes say it: its threads, the jobs judged small waiting, how long
/// those took from queued to made beside the rest, and the ones it misjudged.
fn small_lane() -> String {
    let (threads, queued) = match POOL.get() {
        Some(Some(pool)) => {
            let q = pool.lock();
            (q.small_threads, q.small())
        }
        _ => (SMALL_LANE, 0),
    };
    let mean_s = |t: &super::pipeline_stats::Timed| {
        let n = t.count.load(Ordering::Relaxed);
        if n == 0 { 0.0 } else { t.ns.load(Ordering::Relaxed) as f64 / n as f64 / 1e9 }
    };
    let longest_s = |t: &super::pipeline_stats::Timed| t.max_ns.load(Ordering::Relaxed) as f64 / 1e9;
    let (small, other) = (&STATS.small_made, &STATS.other_made);
    format!(
        "small lane {threads} threads, {queued} judged small queued; queued to made: small {} at {:.1} s mean (longest {:.1} s), others {} at {:.1} s (longest {:.1} s); {} on the small lane came out not small",
        small.count.load(Ordering::Relaxed),
        mean_s(small),
        longest_s(small),
        other.count.load(Ordering::Relaxed),
        mean_s(other),
        longest_s(other),
        MISJUDGED.load(Ordering::Relaxed)
    )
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
    let times = HELD.load(Ordering::Relaxed);
    let times = if times > 0 { format!("; large compiles held back for memory {times} times") } else { String::new() };
    format!(
        "{threads} threads ({size}), {busy} busy; {queued} queued: {blocking} a draw waits on, {bound} bound, {ahead} made ahead; {}{times}; {}",
        gate(),
        small_lane()
    )
}

/// The gate's state as the overlay says it: the driver compiles running and the longest, and the large ones it holds
/// and why.
fn gate() -> String {
    let (running, held, oldest) = {
        let r = running();
        (r.started.len(), r.held, r.started.values().next().copied())
    };
    let longest = oldest.map_or(String::new(), |t| format!(" (longest {:.0} s)", t.elapsed().as_secs_f32()));
    let large = LARGE.lock().unwrap_or_else(|e| e.into_inner()).running;
    let available = xsemu_telemetry::sampler::try_latest().map_or(0, |s| s.system.available);
    let gb = |b: u64| b as f64 / (1u64 << 30) as f64;
    let why = match (held, available) {
        (0, _) => String::new(),
        (_, 0) => ": free RAM not known yet".to_string(),
        (_, a) if !room(a, large) => format!(
            ": {:.1} GB free RAM, below the {:.0} GB left to the PC and {:.1} GB for each of {} large and one more",
            gb(a),
            gb(MEMORY_FLOOR),
            gb(LARGE_PEAK),
            large
        ),
        (_, a) => format!(": behind ones a draw needs more ({:.1} GB free RAM)", gb(a)),
    };
    format!("{running} compiling{longest}, {large} of them large; {held} large held by the memory gate{why}")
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
        let made = Pending::make_with(true, Need::Ahead, false, move || {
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
            let job = pool.lock().next(false);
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
    fn each_compile_admitted_counts_running_for_the_telemetry_until_it_ends() {
        let small = admit(LARGE_DXIL - 1);
        let id = small.id;
        assert!(running().started.contains_key(&id));
        let told = xsemu_telemetry::gpu::compiles();
        assert!(told.running >= 1 && told.oldest.is_some(), "told to the telemetry: {told:?}");
        assert!(gate().contains("compiling (longest"), "{}", gate());
        drop(small);
        assert!(!running().started.contains_key(&id), "and no longer once it ends");
    }

    #[test]
    fn a_large_compile_waits_for_the_waiting_ones_needed_more() {
        let (ahead, bound, blocking) = (Need::Ahead as u8, Need::Bound as u8, Need::Blocking as u8);
        assert!(first(ahead, [ahead, ahead].into_iter()), "as needed as the rest: any of them");
        assert!(!first(ahead, [ahead, bound].into_iter()), "one a skipped draw bound goes first");
        assert!(first(blocking, [ahead, bound, blocking].into_iter()));
    }

    #[test]
    fn a_job_says_its_need_as_it_is_raised_and_a_compile_outside_one_counts_as_blocking() {
        assert_eq!(need_at(NEED.get()), Need::Blocking as u8);
        let (tell, told) = mpsc::channel();
        let _pending = Pending::make_with(true, Need::Ahead, false, move || tell.send(need_at(NEED.get())).unwrap());
        assert_eq!(told.recv().unwrap(), Need::Ahead as u8, "nothing waits on it, so it's still needed ahead");
        let need = AtomicU8::new(Need::Ahead as u8);
        let entered = Needed::enter(&need);
        assert_eq!(need_at(NEED.get()), Need::Ahead as u8);
        need.fetch_max(Need::Bound as u8, Ordering::Relaxed);
        assert_eq!(need_at(NEED.get()), Need::Bound as u8, "raised while it waits");
        drop(entered);
        assert_eq!(NEED.get(), 0, "and none once the job is done");
    }

    #[test]
    fn a_promoted_job_runs_next() {
        let pool = Pool::new();
        let ran = Arc::new(Mutex::new(Vec::new()));
        for id in 1..=3 {
            let ran = ran.clone();
            pool.submit(id, Need::Ahead, false, Box::new(move || ran.lock().unwrap().push(id)));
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
            pool.submit(id, need, false, Box::new(move || ran.lock().unwrap().push(id)));
        }
        pool.promote(5, Need::Bound);
        pool.promote(4, Need::Blocking);
        pool.promote(6, Need::Bound);
        drain(&pool);
        assert_eq!(*ran.lock().unwrap(), [6, 4, 2, 5, 1, 3], "a job is never moved down, and each moves behind its peers");
    }

    #[test]
    fn the_small_lane_takes_only_jobs_judged_small_and_the_others_take_the_most_needed() {
        let pool = Pool::new();
        let ran = Arc::new(Mutex::new(Vec::new()));
        for (id, need, small) in [(1, Need::Blocking, false), (2, Need::Ahead, true), (3, Need::Bound, true), (4, Need::Bound, false)] {
            let ran = ran.clone();
            pool.submit(id, need, small, Box::new(move || ran.lock().unwrap().push(id)));
        }
        let take = |small_only: bool| pool.lock().next(small_only).map(|job| job()).is_some();
        assert!(take(true) && take(true));
        assert!(!take(true), "none judged small left");
        assert_eq!(pool.lock().small(), 0);
        assert!(take(false) && take(false));
        assert_eq!(*ran.lock().unwrap(), [3, 2, 1, 4]);
    }

    #[test]
    fn of_the_jobs_draws_bound_the_one_they_skipped_most_for_its_age_runs_first() {
        let pool = Pool::new();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let now = Instant::now();
        let wanted = |skips: u64, waited_ms: u64| {
            Arc::new(Wanted { skips: AtomicU64::new(skips), since: now - std::time::Duration::from_millis(waited_ms) })
        };
        for (id, need, small, w) in [
            (1, Need::Bound, true, wanted(5, 0)),
            (2, Need::Bound, false, wanted(50, 0)),
            (3, Need::Bound, true, wanted(0, 2_000)),
            (4, Need::Ahead, true, wanted(1_000, 0)),
        ] {
            let ran = ran.clone();
            pool.submit_wanted(id, need, small, w, Box::new(move || ran.lock().unwrap().push(id)));
        }
        let take = |small_only: bool| pool.lock().next(small_only).map(|job| job()).is_some();
        assert!(take(true), "the small lane takes the small one skipped most for its age");
        assert!(take(false) && take(false) && take(false));
        assert_eq!(
            *ran.lock().unwrap(),
            [3, 2, 1, 4],
            "the small lane took 3 (2 s waited counts 20) before 1 (5 skips); then 2 (50 skips), 1, and what was made ahead last"
        );
    }

    #[test]
    fn a_small_job_runs_while_every_other_thread_is_in_a_long_one() {
        let pool: &'static Pool = Box::leak(Box::new(Pool::new()));
        assert_eq!(pool.start_small_lane(), SMALL_LANE);
        assert_eq!(pool.resize(1), 1);
        let (go, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        pool.submit(1, Need::Blocking, false, Box::new(move || gate.lock().unwrap().recv().unwrap()));
        while pool.busy.load(Ordering::SeqCst) < 1 {
            std::thread::yield_now();
        }
        let (done, finished) = mpsc::channel::<()>();
        pool.submit(2, Need::Ahead, true, Box::new(move || done.send(()).unwrap()));
        assert!(finished.recv_timeout(std::time::Duration::from_secs(10)).is_ok(), "the small lane ran it");
        go.send(()).unwrap();
    }

    #[test]
    fn a_compile_on_the_small_lane_whose_dxil_is_not_small_is_counted() {
        let counted = spawn("gpu.compile-small-test", Role::ShaderCompile, || {
            SMALL_LANE_THREAD.set(true);
            let before = MISJUDGED.load(Ordering::Relaxed);
            drop(admit(SMALL_DXIL - 1));
            let small = MISJUDGED.load(Ordering::Relaxed) - before;
            drop(admit(SMALL_DXIL));
            (small, MISJUDGED.load(Ordering::Relaxed) - before)
        })
        .expect("the thread starts")
        .join()
        .unwrap();
        assert_eq!(counted, (0, 1));
        assert!(small_code(SMALL_CODE) && !small_code(SMALL_CODE + 1));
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
                false,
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
        let made = Pending::make_with(true, Need::Ahead, false, move || {
            gate.lock().unwrap().recv().unwrap();
            5
        });
        assert_eq!(made.try_get(), None, "still being made");
        assert_eq!(made.0.need.load(Ordering::Relaxed), Need::Bound as u8, "moved ahead of what was made ahead");
        go.send(()).unwrap();
        while made.try_get().is_none() {
            std::thread::yield_now();
        }
        assert_eq!(made.try_get(), Some(&5));
    }
}
