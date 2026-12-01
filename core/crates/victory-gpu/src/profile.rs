//! `VICTORY_PROFILE_SUBMIT=1`: an in-process sampling profiler of the threads
//! that prepare submissions (`Host::submit`). It needs nothing installed and
//! no elevation. A thread of ours suspends each thread that has submitted
//! about a thousand times a second, copies its registers and the live part of
//! its stack, resumes it, and only then walks the copy by the images' unwind
//! data. While a thread is suspended the sampler takes no lock, allocates
//! nothing and calls nothing but the kernel's suspend, context and resume and
//! a copy of memory, so no lock the suspended thread holds is one it needs.
//!
//! Every ten seconds a writer thread resolves the addresses through the
//! images' PDBs (dbghelp, inline frames included) and rewrites, beside the
//! log file (`VICTORY_LOG_FILE`; else the working folder):
//! - `<log>.submit-profile.folded`: folded stacks, root first (`thread;in
//!   submissions|outside submissions;stage;outermost;..;innermost
//!   <microseconds>`), for flame graph tools;
//! - `<log>.submit-profile.txt`: ms per frame in submissions, by stage, and
//!   by function, inclusive and exclusive.
//!
//! `VICTORY_PROFILE_SUBMIT_FROM=<seconds>` leaves out what comes before that
//! many seconds after the first submission (loading). Unset: one cached load
//! at each submission and each frame-rate line, nothing else.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, CONTEXT_FULL_AMD64, GetThreadContext, RtlLookupFunctionEntry, RtlVirtualUnwind,
    SYMBOL_INFOW, SYMOPT_DEFERRED_LOADS, SYMOPT_FAIL_CRITICAL_ERRORS, SYMOPT_NO_PROMPTS,
    SYMOPT_UNDNAME, SymAddrIncludeInlineTrace, SymFromInlineContextW, SymInitializeW,
    SymQueryInlineTrace, SymRefreshModuleList, SymSetOptions, UNW_FLAG_NHANDLER,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetCurrentThreadId, GetCurrentThreadStackLimits,
    ResumeThread, SuspendThread,
};

/// Threads sampled at most.
const SLOTS: usize = 8;
/// Frames walked of one stack at most.
const DEPTH: usize = 96;
/// Bytes of a stack copied at most, from its pointer up.
const STACK_COPY: usize = 512 * 1024;
/// Zeroed bytes after the copy: an unwind near its end reads into them, not
/// past the buffer.
const SLACK: usize = 64 * 1024;
/// The sampling period.
const PERIOD: Duration = Duration::from_millis(1);
/// The most time one sample stands for (a sampler descheduled longer leaves
/// the rest out; the summary tells how much of the wall time was covered).
const LONGEST: Duration = Duration::from_millis(4);
/// How often the files are rewritten.
const WRITE_EVERY: Duration = Duration::from_secs(10);

pub(crate) fn on() -> bool {
    crate::asked_for!("VICTORY_PROFILE_SUBMIT")
}

/// DbgHelp's functions must not be called from two threads at once: every
/// user of them in this crate holds this, the timeline's report too. (The
/// standard library's backtraces hold a lock of their own.)
pub(crate) fn dbghelp() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A thread that submits, as the sampler sees it.
struct Slot {
    /// Its id; 0: free.
    id: AtomicU32,
    /// A handle to it with the rights to suspend it and read its context; 0
    /// until it is made.
    handle: AtomicUsize,
    /// Its stack: lowest and one past the highest address.
    low: AtomicUsize,
    high: AtomicUsize,
    /// Submissions it is inside.
    inside: AtomicU32,
    /// The stage of the submission it is in: a `&'static str` as address and
    /// length. Written length 0 first, then the address, then the length:
    /// a suspended thread shows either the old pair, the new one, or length 0.
    stage_at: AtomicUsize,
    stage_len: AtomicUsize,
}

impl Slot {
    const fn new() -> Self {
        Self {
            id: AtomicU32::new(0),
            handle: AtomicUsize::new(0),
            low: AtomicUsize::new(0),
            high: AtomicUsize::new(0),
            inside: AtomicU32::new(0),
            stage_at: AtomicUsize::new(0),
            stage_len: AtomicUsize::new(0),
        }
    }

    /// Made by the thread it stands for: its handle and stack.
    fn fill(&self) {
        let mut handle: HANDLE = std::ptr::null_mut();
        let (mut low, mut high) = (0usize, 0usize);
        // SAFETY: pseudo-handles of this process and thread, duplicated into a
        // real handle; out pointers to locals.
        let made = unsafe {
            GetCurrentThreadStackLimits(&mut low, &mut high);
            DuplicateHandle(
                GetCurrentProcess(),
                GetCurrentThread(),
                GetCurrentProcess(),
                &mut handle,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            ) != 0
        };
        self.low.store(low, Ordering::Relaxed);
        self.high.store(high, Ordering::Relaxed);
        if made {
            self.handle.store(handle as usize, Ordering::Release);
        }
    }

    fn stage(&self, name: &'static str) {
        self.stage_len.store(0, Ordering::Relaxed);
        self.stage_at
            .store(name.as_ptr() as usize, Ordering::Relaxed);
        self.stage_len.store(name.len(), Ordering::Relaxed);
    }
}

static THREADS: [Slot; SLOTS] = [const { Slot::new() }; SLOTS];

thread_local! {
    /// This thread's place in [`THREADS`], once it has submitted.
    static MINE: Cell<Option<usize>> = const { Cell::new(None) };
}

/// When profiling began: the first submission.
static BEGAN: OnceLock<Instant> = OnceLock::new();
/// Frames presented since `VICTORY_PROFILE_SUBMIT_FROM` seconds after it.
static FRAMES: AtomicU64 = AtomicU64::new(0);

fn from() -> Duration {
    static FROM: OnceLock<Duration> = OnceLock::new();
    *FROM.get_or_init(|| {
        std::env::var("VICTORY_PROFILE_SUBMIT_FROM")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|s| s.is_finite() && *s > 0.0)
            .map_or(Duration::ZERO, Duration::from_secs_f64)
    })
}

fn counting() -> bool {
    BEGAN.get().is_some_and(|began| began.elapsed() >= from())
}

/// Frames presented, from the frame-rate line.
pub(crate) fn frames(n: u64) {
    if on() && counting() {
        FRAMES.fetch_add(n, Ordering::Relaxed);
    }
}

/// The calling thread is inside a submission until this is dropped.
pub(crate) struct Inside(&'static Slot);

impl Inside {
    pub(crate) fn stage(&self, name: &'static str) {
        self.0.stage(name);
    }
}

impl Drop for Inside {
    fn drop(&mut self) {
        if self.0.inside.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.0.stage("");
        }
    }
}

/// At the start of a submission: with the switch on, the thread is sampled
/// from now on (the sampler starts with the first), and what it does until
/// the result is dropped counts as in submissions, in stage `stage` until
/// [`Inside::stage`] names another.
pub(crate) fn submitting(stage: &'static str) -> Option<Inside> {
    if !on() {
        return None;
    }
    let slot = MINE.with(|mine| {
        if let Some(i) = mine.get() {
            return Some(i);
        }
        // SAFETY: no arguments.
        let id = unsafe { GetCurrentThreadId() };
        let i = THREADS.iter().position(|slot| {
            slot.id
                .compare_exchange(0, id, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        })?;
        THREADS[i].fill();
        mine.set(Some(i));
        Some(i)
    })?;
    let slot = &THREADS[slot];
    slot.stage(stage);
    slot.inside.fetch_add(1, Ordering::Relaxed);
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        BEGAN.get_or_init(Instant::now);
        start(&THREADS);
    });
    Some(Inside(slot))
}

fn start(slots: &'static [Slot]) {
    let (deltas, taken) = std::sync::mpsc::channel::<Tally>();
    let sampler = std::thread::Builder::new()
        .name("victory-profile-sampler".to_owned())
        .spawn(move || {
            raise_priority();
            let mut sampler = Sampler::new();
            let mut written = Instant::now();
            let timer = Timer::new();
            loop {
                timer.wait();
                if counting() {
                    sampler.tick(slots);
                } else {
                    sampler.last = None;
                }
                if written.elapsed() >= WRITE_EVERY {
                    written = Instant::now();
                    if deltas.send(std::mem::take(&mut sampler.tally)).is_err() {
                        return;
                    }
                }
            }
        });
    if let Err(error) = sampler {
        tracing::warn!(%error, "VICTORY_PROFILE_SUBMIT: no sampler thread");
        return;
    }
    let _ = std::thread::Builder::new().name("victory-profile-writer".to_owned()).spawn(move || {
        let mut all = Tally::default();
        let mut symbols = Symbols::new();
        let (folded, text) = paths();
        let mut told = false;
        for delta in taken {
            all.merge(delta);
            let frames = FRAMES.load(Ordering::Relaxed);
            let (f, t) = report(&all, &mut |at| symbols.names(at), frames, from());
            let wrote = std::fs::write(&folded, f).and_then(|()| std::fs::write(&text, t));
            if !told {
                told = true;
                match wrote {
                    Ok(()) => tracing::info!(
                        folded = %folded.display(),
                        summary = %text.display(),
                        "VICTORY_PROFILE_SUBMIT: the submitting threads' profile is written every ten seconds"
                    ),
                    Err(error) => tracing::warn!(%error, "VICTORY_PROFILE_SUBMIT: the profile could not be written"),
                }
            }
        }
    });
}

fn paths() -> (std::path::PathBuf, std::path::PathBuf) {
    let base = std::env::var_os("VICTORY_LOG_FILE")
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("victory"));
    let with = |end: &str| {
        let mut name = base.clone();
        name.push(end);
        std::path::PathBuf::from(name)
    };
    (with(".submit-profile.folded"), with(".submit-profile.txt"))
}

fn raise_priority() {
    use windows_sys::Win32::System::Threading::{SetThreadPriority, THREAD_PRIORITY_HIGHEST};
    // SAFETY: this thread's pseudo-handle.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
}

/// A high-resolution waitable timer, or a sleep where there is none.
struct Timer(HANDLE);

impl Timer {
    fn new() -> Self {
        use windows_sys::Win32::System::Threading::{
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, TIMER_ALL_ACCESS,
        };
        // SAFETY: an unnamed timer with default security.
        let timer = unsafe {
            CreateWaitableTimerExW(
                std::ptr::null(),
                std::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        Self(timer)
    }

    fn wait(&self) {
        use windows_sys::Win32::System::Threading::{
            INFINITE, SetWaitableTimer, WaitForSingleObject,
        };
        if !self.0.is_null() {
            // Relative, in 100 ns units.
            let due = -(PERIOD.as_nanos() as i64 / 100);
            // SAFETY: the timer made in `new`.
            if unsafe { SetWaitableTimer(self.0, &due, 0, None, std::ptr::null(), 0) } != 0 {
                // SAFETY: as above.
                unsafe { WaitForSingleObject(self.0, INFINITE) };
                return;
            }
        }
        std::thread::sleep(PERIOD);
    }
}

/// `GetThreadContext` wants a 16-byte aligned context.
#[repr(C, align(16))]
struct Aligned(CONTEXT);

/// A stack walked (the instruction, then each return address less one: the
/// call), with the thread, whether it was in a submission, and its stage.
type Key = (u32, bool, &'static str, Box<[u64]>);

/// Time sampled, by stack.
#[derive(Default)]
struct Tally {
    /// Nanoseconds and samples.
    stacks: HashMap<Key, (u64, u64)>,
    /// Samples, and those whose stack could not be walked.
    samples: u64,
    unread: u64,
    /// Nanoseconds the sampler ran and those its samples stand for.
    wall_ns: u64,
    covered_ns: u64,
    /// Nanoseconds the sampled threads stood suspended for it.
    suspended_ns: u64,
}

impl Tally {
    fn merge(&mut self, other: Tally) {
        for (key, (ns, n)) in other.stacks {
            let e = self.stacks.entry(key).or_default();
            e.0 += ns;
            e.1 += n;
        }
        self.samples += other.samples;
        self.unread += other.unread;
        self.wall_ns += other.wall_ns;
        self.covered_ns += other.covered_ns;
        self.suspended_ns += other.suspended_ns;
    }
}

/// What was taken of a thread while it stood suspended.
struct Taken {
    context: CONTEXT,
    /// Its stack pointer, and the bytes copied from it.
    sp: usize,
    bytes: usize,
    inside: bool,
    stage: &'static str,
}

struct Sampler {
    /// The stack copy, `STACK_COPY + SLACK` bytes.
    copy: Vec<u64>,
    tally: Tally,
    last: Option<Instant>,
}

impl Sampler {
    fn new() -> Self {
        Self {
            copy: vec![0; (STACK_COPY + SLACK) / 8],
            tally: Tally::default(),
            last: None,
        }
    }

    /// Samples every thread of `slots` once.
    fn tick(&mut self, slots: &[Slot]) {
        let now = Instant::now();
        let Some(last) = self.last.replace(now) else {
            return;
        };
        let weight = now - last;
        self.tally.wall_ns += weight.as_nanos() as u64;
        let weight = weight.min(LONGEST).as_nanos() as u64;
        self.tally.covered_ns += weight;
        // SAFETY: no arguments.
        let me = unsafe { GetCurrentThreadId() };
        for slot in slots {
            let id = slot.id.load(Ordering::Acquire);
            let handle = slot.handle.load(Ordering::Acquire);
            if id == 0 || id == me || handle == 0 {
                continue;
            }
            let began = Instant::now();
            // SAFETY: a handle of another thread of this process with the
            // rights to suspend it, and `slot` stands for it.
            let taken = unsafe { take(handle as HANDLE, slot, &mut self.copy) };
            self.tally.suspended_ns += began.elapsed().as_nanos() as u64;
            let Some(taken) = taken else {
                continue;
            };
            self.tally.samples += 1;
            let end = (taken.bytes + SLACK).min(self.copy.len() * 8) / 8;
            self.copy[taken.bytes / 8..end].fill(0);
            let mut frames = [0u64; DEPTH];
            let depth = walk(
                taken.context,
                taken.sp,
                taken.bytes,
                &self.copy,
                &mut frames,
            );
            if depth <= 1 {
                self.tally.unread += 1;
            }
            let key: Key = (id, taken.inside, taken.stage, frames[..depth].into());
            let e = self.tally.stacks.entry(key).or_default();
            e.0 += weight;
            e.1 += 1;
        }
    }
}

/// Suspends the thread, copies its context and the live part of its stack
/// into `copy`, and resumes it. Between the suspend and the resume nothing
/// here locks, allocates or can panic.
///
/// # Safety
/// `handle` is a thread of this process other than the calling one, with
/// `THREAD_SUSPEND_RESUME` and `THREAD_GET_CONTEXT`; `slot` stands for it.
unsafe fn take(handle: HANDLE, slot: &Slot, copy: &mut [u64]) -> Option<Taken> {
    // SAFETY: zeroed is a valid CONTEXT.
    let mut context = Aligned(unsafe { std::mem::zeroed() });
    context.0.ContextFlags = CONTEXT_FULL_AMD64;
    let room = (copy.len() * 8).saturating_sub(SLACK).min(STACK_COPY);
    let (low, high) = (
        slot.low.load(Ordering::Relaxed),
        slot.high.load(Ordering::Relaxed),
    );
    let into = copy.as_mut_ptr().cast::<u8>();
    // SAFETY: per the contract.
    if unsafe { SuspendThread(handle) } == u32::MAX {
        return None;
    }
    // The suspension is complete once the context is read.
    // SAFETY: the suspended thread and an aligned context.
    let known = unsafe { GetThreadContext(handle, &mut context.0) } != 0;
    let sp = context.0.Rsp as usize;
    let bytes = if known && sp >= low && sp < high && sp.is_multiple_of(8) {
        (high - sp).min(room) & !7
    } else {
        0
    };
    if bytes > 0 {
        // SAFETY: from the stack pointer up to the stack's end the thread's
        // stack is committed memory, and the thread stands still; `copy`
        // holds `room` bytes and more.
        unsafe { std::ptr::copy_nonoverlapping(sp as *const u8, into, bytes) };
    }
    let inside = slot.inside.load(Ordering::Relaxed) > 0;
    let (at, len) = (
        slot.stage_at.load(Ordering::Relaxed),
        slot.stage_len.load(Ordering::Relaxed),
    );
    // SAFETY: suspended above.
    unsafe { ResumeThread(handle) };
    if !known {
        return None;
    }
    let stage = if at == 0 || len == 0 {
        ""
    } else {
        // SAFETY: the address and length of a `&'static str` stored together
        // (see [`Slot::stage_at`]).
        unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(at as *const u8, len)) }
    };
    Some(Taken {
        context: context.0,
        sp,
        bytes,
        inside,
        stage,
    })
}

/// Walks a stack copied from `sp` (`bytes` of it, zeroes after) by the
/// images' unwind data into `frames`: the instruction, then each return
/// address less one. Registers that point into the copied stack are moved
/// to point into the copy, before the walk and after each frame (a register
/// restored from the stack holds an address of the thread's own). The walk
/// stops at `DEPTH` frames, an address of 0, a stack pointer that leaves the
/// copy, or a frame register that points outside it: the unwinder is only
/// ever given addresses inside the copy.
fn walk(
    context: CONTEXT,
    sp: usize,
    bytes: usize,
    copy: &[u64],
    frames: &mut [u64; DEPTH],
) -> usize {
    // `RtlVirtualUnwind` stores the context aligned.
    let mut aligned = Aligned(context);
    let context = &mut aligned.0;
    if bytes == 0 {
        frames[0] = context.Rip;
        return 1;
    }
    let (low, high) = (copy.as_ptr() as usize, copy.as_ptr() as usize + bytes);
    let moved = |w: u64| -> u64 {
        let w = w as usize;
        (if w >= sp && w < sp + bytes {
            w - sp + low
        } else {
            w
        }) as u64
    };
    let move_all = |c: &mut CONTEXT| {
        for r in [
            &mut c.Rbx, &mut c.Rbp, &mut c.Rsi, &mut c.Rdi, &mut c.R12, &mut c.R13, &mut c.R14,
            &mut c.R15,
        ] {
            *r = moved(*r);
        }
    };
    context.Rsp = moved(context.Rsp);
    move_all(context);
    let mut depth = 0;
    while depth < DEPTH && context.Rip != 0 {
        frames[depth] = if depth == 0 {
            context.Rip
        } else {
            context.Rip - 1
        };
        depth += 1;
        let rsp = context.Rsp as usize;
        if rsp < low || rsp + 8 > high {
            break;
        }
        let mut image = 0u64;
        // SAFETY: a lookup in the loaded images' tables (the sampled thread
        // runs again: whatever lock this takes, it does not hold it waiting).
        let entry =
            unsafe { RtlLookupFunctionEntry(context.Rip, &mut image, std::ptr::null_mut()) };
        if entry.is_null() {
            // A leaf: the return address is at the stack pointer.
            context.Rip = copy[(rsp - low) / 8];
            context.Rsp += 8;
            continue;
        }
        // SAFETY: the entry's unwind information lies in its image: its
        // fourth byte holds the frame register in the low four bits.
        let frame_register = unsafe {
            let info = image as usize + (*entry).Anonymous.UnwindInfoAddress as usize;
            (info as *const u8).add(3).read() & 0x0F
        };
        if frame_register != 0 {
            let register = match frame_register {
                1 => &mut context.Rcx,
                2 => &mut context.Rdx,
                3 => &mut context.Rbx,
                5 => &mut context.Rbp,
                6 => &mut context.Rsi,
                7 => &mut context.Rdi,
                8 => &mut context.R8,
                9 => &mut context.R9,
                10 => &mut context.R10,
                11 => &mut context.R11,
                12 => &mut context.R12,
                13 => &mut context.R13,
                14 => &mut context.R14,
                15 => &mut context.R15,
                _ => break,
            };
            *register = moved(*register);
            let at = *register as usize;
            if at < low || at >= high {
                break;
            }
        }
        let (mut data, mut frame) = (std::ptr::null_mut(), 0u64);
        // SAFETY: the function's own unwind data over an aligned context
        // whose stack pointer and frame register point into the copy (and
        // its zeroed slack after it).
        unsafe {
            RtlVirtualUnwind(
                UNW_FLAG_NHANDLER,
                image,
                context.Rip,
                entry,
                context,
                &mut data,
                &mut frame,
                std::ptr::null_mut(),
            )
        };
        move_all(context);
    }
    depth
}

/// Names of addresses through dbghelp, on a process handle of its own, so
/// another user of dbghelp in the process keeps its own session.
struct Symbols {
    process: HANDLE,
    names: HashMap<u64, Rc<[String]>>,
    refreshed: Option<Instant>,
}

impl Symbols {
    fn new() -> Self {
        let mut process: HANDLE = std::ptr::null_mut();
        let folder: Vec<u16> = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|p| p.as_os_str().to_owned()))
            .map(|p| {
                std::os::windows::ffi::OsStrExt::encode_wide(p.as_os_str())
                    .chain([0])
                    .collect()
            })
            .unwrap_or_else(|| vec![0]);
        let _dbghelp = dbghelp();
        // SAFETY: the process's pseudo-handle duplicated into a real one;
        // the search path is the executable's folder, so no symbol server is
        // asked (an image's own PDB path is tried all the same).
        unsafe {
            let made = DuplicateHandle(
                GetCurrentProcess(),
                GetCurrentProcess(),
                GetCurrentProcess(),
                &mut process,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            ) != 0;
            if !made {
                process = std::ptr::null_mut();
            } else {
                SymSetOptions(
                    SYMOPT_UNDNAME
                        | SYMOPT_DEFERRED_LOADS
                        | SYMOPT_FAIL_CRITICAL_ERRORS
                        | SYMOPT_NO_PROMPTS,
                );
                if SymInitializeW(process, folder.as_ptr(), 1) == 0 {
                    CloseHandle(process);
                    process = std::ptr::null_mut();
                }
            }
        }
        Self {
            process,
            names: HashMap::new(),
            refreshed: None,
        }
    }

    /// The names at `at`, innermost (inlined) first.
    fn names(&mut self, at: u64) -> Rc<[String]> {
        if let Some(names) = self.names.get(&at) {
            return names.clone();
        }
        let _dbghelp = dbghelp();
        if !self.process.is_null() && self.refreshed.is_none_or(|r| r.elapsed() >= WRITE_EVERY) {
            // Images loaded since.
            // SAFETY: the session made in `new`.
            unsafe { SymRefreshModuleList(self.process) };
            self.refreshed = Some(Instant::now());
        }
        let mut names = self.resolve(at);
        if names.is_empty() {
            names.push(module_of(at));
        }
        let names: Rc<[String]> = names.into();
        self.names.insert(at, names.clone());
        names
    }

    fn resolve(&self, at: u64) -> Vec<String> {
        const NAME: usize = 1024;
        let mut out: Vec<String> = Vec::new();
        if self.process.is_null() {
            return out;
        }
        let (mut context, mut index) = (0u32, 0u32);
        // SAFETY: the session made in `new`.
        let mut inlined = unsafe { SymAddrIncludeInlineTrace(self.process, at) };
        // SAFETY: as above; out pointers to locals.
        if inlined > 0
            && unsafe { SymQueryInlineTrace(self.process, at, 0, at, at, &mut context, &mut index) }
                == 0
        {
            inlined = 0;
            context = 0;
        }
        // A SYMBOL_INFOW with room for the name after it, 8-byte aligned.
        let mut buffer = vec![0u64; (std::mem::size_of::<SYMBOL_INFOW>() + NAME * 2).div_ceil(8)];
        for c in context..=context.saturating_add(inlined) {
            buffer.fill(0);
            let info = buffer.as_mut_ptr().cast::<SYMBOL_INFOW>();
            let mut displacement = 0u64;
            // SAFETY: `info` heads a zeroed buffer of the struct and NAME more
            // characters.
            let name = unsafe {
                (*info).SizeOfStruct = std::mem::size_of::<SYMBOL_INFOW>() as u32;
                (*info).MaxNameLen = NAME as u32;
                if SymFromInlineContextW(self.process, at, c, &mut displacement, info) == 0 {
                    continue;
                }
                let len = ((*info).NameLen as usize).min(NAME);
                String::from_utf16_lossy(std::slice::from_raw_parts(
                    (&raw const (*info).Name).cast::<u16>(),
                    len,
                ))
            };
            let name = readable(&name);
            if out.last() != Some(&name) {
                out.push(name);
            }
        }
        out
    }
}

/// The image an address lies in, as `image+offset`, for an address with no
/// name.
fn module_of(at: u64) -> String {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleFileNameW, GetModuleHandleExW,
    };
    let mut module = std::ptr::null_mut();
    // SAFETY: an address looked up, not read; the module's count unchanged.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            at as usize as *const u16,
            &mut module,
        )
    } != 0;
    if !found {
        return format!("0x{at:x}");
    }
    let mut path = [0u16; 520];
    // SAFETY: a loaded module and a buffer of its length.
    let n = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) } as usize;
    let path = String::from_utf16_lossy(&path[..n.min(path.len())]);
    let name = path.rsplit(['\\', '/']).next().unwrap_or("?");
    format!("{name}+0x{:x}", at.wrapping_sub(module as u64))
}

/// A symbol as read: Rust's legacy mangling (`_ZN..E`) taken apart, the hash
/// at the end of a path left out, and no `;` (the folded format's separator).
fn readable(name: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(mut rest) = name
        .strip_prefix("_ZN")
        .or_else(|| name.strip_prefix("__ZN"))
    {
        while let Some(digits) = rest.find(|c: char| !c.is_ascii_digit()).filter(|&d| d > 0) {
            let Ok(len) = rest[..digits].parse::<usize>() else {
                break;
            };
            let Some(part) = rest.get(digits..digits + len) else {
                break;
            };
            parts.push(part);
            rest = &rest[digits + len..];
        }
        if parts.is_empty() {
            return name.replace(';', ":");
        }
    } else {
        parts = name.split("::").collect();
    }
    if parts.len() > 1
        && let Some(last) = parts.last()
        && last.len() == 17
        && last.starts_with('h')
        && last[1..].bytes().all(|b| b.is_ascii_hexdigit())
    {
        parts.pop();
    }
    parts.join("::").replace(';', ":")
}

/// The folded stacks and the summary of `tally`, over `frames` frames.
fn report(
    tally: &Tally,
    names: &mut dyn FnMut(u64) -> Rc<[String]>,
    frames: u64,
    from: Duration,
) -> (String, String) {
    use std::fmt::Write;
    let per_frame = |ns: u64| ns as f64 / 1e6 / frames.max(1) as f64;
    let mut folded = String::new();
    // By function (outside, in submissions), by stage, by thread.
    let mut inclusive: [HashMap<String, u64>; 2] = Default::default();
    let mut exclusive: [HashMap<String, u64>; 2] = Default::default();
    let mut stages: HashMap<&str, u64> = HashMap::new();
    let mut threads: HashMap<u32, [u64; 2]> = HashMap::new();
    let mut keys: Vec<(&Key, &(u64, u64))> = tally.stacks.iter().collect();
    keys.sort_by_key(|a| std::cmp::Reverse(a.1.0));
    for ((thread, inside, stage, stack), &(ns, _)) in keys {
        let side = usize::from(*inside);
        threads.entry(*thread).or_default()[side] += ns;
        if *inside {
            *stages
                .entry(if stage.is_empty() {
                    "(between stages)"
                } else {
                    stage
                })
                .or_default() += ns;
        }
        let _ = write!(
            folded,
            "thread {thread};{};{}",
            if *inside {
                "in submissions"
            } else {
                "outside submissions"
            },
            if stage.is_empty() { "-" } else { stage }
        );
        let mut seen: HashSet<String> = HashSet::new();
        // Root first: the outermost frame's outermost name.
        for &at in stack.iter().rev() {
            for name in names(at).iter().rev() {
                let _ = write!(folded, ";{name}");
                if seen.insert(name.clone()) {
                    *inclusive[side].entry(name.clone()).or_default() += ns;
                }
            }
        }
        let _ = writeln!(folded, " {}", ns / 1000);
        if let Some(&at) = stack.first()
            && let Some(name) = names(at).first()
        {
            *exclusive[side].entry(name.clone()).or_default() += ns;
        }
    }
    let mut text = String::new();
    let inside: u64 = threads.values().map(|t| t[1]).sum();
    let _ = writeln!(
        text,
        "the submitting threads, sampled (VICTORY_PROFILE_SUBMIT=1): {frames} frames from {:.0} s after the first submission on, \
         {:.1} s sampled about every {} ms, {} samples ({} with no stack walked), {:.1}% of the wall time covered; the sampled \
         threads stood suspended {:.3} ms a frame for it",
        from.as_secs_f64(),
        tally.wall_ns as f64 / 1e9,
        PERIOD.as_millis(),
        tally.samples,
        tally.unread,
        if tally.wall_ns > 0 {
            100.0 * tally.covered_ns as f64 / tally.wall_ns as f64
        } else {
            0.0
        },
        per_frame(tally.suspended_ns),
    );
    let _ = writeln!(
        text,
        "in submissions, all threads: {:.2} ms per frame (beside `preparing per frame`)",
        per_frame(inside)
    );
    let mut by_thread: Vec<(u32, [u64; 2])> = threads.into_iter().collect();
    by_thread.sort_by_key(|t| std::cmp::Reverse(t.1[1]));
    for (thread, [outside, inside]) in by_thread {
        let _ = writeln!(
            text,
            "  thread {thread}: {:.2} ms per frame in submissions, {:.2} outside them",
            per_frame(inside),
            per_frame(outside)
        );
    }
    let _ = writeln!(text, "\nby stage, in submissions (ms per frame):");
    let mut by_stage: Vec<(&str, u64)> = stages.into_iter().collect();
    by_stage.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    for (stage, ns) in by_stage {
        let _ = writeln!(text, "  {:8.2}  {stage}", per_frame(ns));
    }
    let mut table = |title: &str, side: usize, by_inclusive: bool, most: usize| {
        let mut rows: Vec<(&String, u64, u64)> = inclusive[side]
            .iter()
            .map(|(name, &ns)| (name, ns, exclusive[side].get(name).copied().unwrap_or(0)))
            .collect();
        rows.sort_by(|a, b| {
            let (x, y) = if by_inclusive { (a.1, b.1) } else { (a.2, b.2) };
            y.cmp(&x).then(a.0.cmp(b.0))
        });
        let _ = writeln!(
            text,
            "\n{title} (ms per frame: inclusive, exclusive, function):"
        );
        for (name, incl, excl) in rows.into_iter().take(most) {
            let _ = writeln!(
                text,
                "  {:8.2} {:8.2}  {name}",
                per_frame(incl),
                per_frame(excl)
            );
        }
    };
    table("in submissions, by exclusive time", 1, false, 150);
    table("in submissions, by inclusive time", 1, true, 400);
    table("outside submissions, by exclusive time", 0, false, 60);
    (folded, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    #[inline(never)]
    fn profiled_hot_loop(stop: &AtomicBool) -> u64 {
        // Shifts and xors alone: no call that an unoptimised build would
        // make, so the time is this function's own.
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        while !stop.load(Ordering::Relaxed) {
            let mut i = 0u32;
            while i < 100_000 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                i += 1;
            }
        }
        std::hint::black_box(x)
    }

    #[inline(never)]
    fn profiled_busy_caller(stop: &AtomicBool) -> u64 {
        std::hint::black_box(profiled_hot_loop(stop)).wrapping_add(1)
    }

    /// A busy thread sampled for a while: it is resumed every time (it
    /// finishes), its hot function leads the exclusive times, and its stacks
    /// are walked from the hot function out to its caller.
    #[test]
    fn sampling_a_busy_thread_finds_its_hot_function() {
        static SLOT: Slot = Slot::new();
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let busy = {
            let (stop, ready) = (stop.clone(), ready.clone());
            std::thread::spawn(move || {
                SLOT.fill();
                // SAFETY: no arguments.
                SLOT.id
                    .store(unsafe { GetCurrentThreadId() }, Ordering::Release);
                SLOT.inside.fetch_add(1, Ordering::Relaxed);
                let inside = Inside(&SLOT);
                inside.stage("test: the hot loop");
                ready.store(true, Ordering::Release);
                let x = profiled_busy_caller(&stop);
                drop(inside);
                x
            })
        };
        while !ready.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        let mut sampler = Sampler::new();
        let began = Instant::now();
        while began.elapsed() < Duration::from_millis(600) {
            sampler.tick(std::slice::from_ref(&SLOT));
            std::thread::sleep(Duration::from_micros(500));
        }
        stop.store(true, Ordering::Relaxed);
        busy.join().unwrap();
        assert!(
            sampler.tally.samples > 50,
            "{} samples",
            sampler.tally.samples
        );
        assert!(
            sampler
                .tally
                .stacks
                .keys()
                .all(|k| k.1 && k.2 == "test: the hot loop")
        );
        let mut symbols = Symbols::new();
        let (folded, text) = report(
            &sampler.tally,
            &mut |at| symbols.names(at),
            10,
            Duration::ZERO,
        );
        let first = text
            .split("in submissions, by exclusive time")
            .nth(1)
            .and_then(|t| t.lines().nth(1))
            .unwrap_or_default()
            .to_owned();
        assert!(
            first.contains("profiled_hot_loop"),
            "the top exclusive row is {first:?}\n{text}"
        );
        assert!(
            folded
                .lines()
                .any(|l| l.contains("profiled_busy_caller;") && l.contains("profiled_hot_loop")),
            "no stack walked from the hot loop out to its caller:\n{folded}"
        );
    }

    #[test]
    fn mangled_names_read_as_paths() {
        assert_eq!(
            readable("_ZN11victory_gpu4host4Host6submit17h0123456789abcdefE"),
            "victory_gpu::host::Host::submit"
        );
        assert_eq!(
            readable("victory_gpu::host::Host::submit::h0123456789abcdef"),
            "victory_gpu::host::Host::submit"
        );
        assert_eq!(
            readable("core::ptr::drop_in_place<a;b>"),
            "core::ptr::drop_in_place<a:b>"
        );
        assert_eq!(readable("RtlUserThreadStart"), "RtlUserThreadStart");
    }

    #[test]
    fn a_stage_is_read_whole() {
        let slot = Slot::new();
        slot.stage("submit: the lists' steps");
        let (at, len) = (
            slot.stage_at.load(Ordering::Relaxed),
            slot.stage_len.load(Ordering::Relaxed),
        );
        // SAFETY: stored from a `&'static str` just above.
        let read = unsafe {
            std::str::from_utf8_unchecked(std::slice::from_raw_parts(at as *const u8, len))
        };
        assert_eq!(read, "submit: the lists' steps");
    }
}
