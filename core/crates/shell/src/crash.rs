//! The crash handler. When a thread of the Core or the title faults with nothing to catch it, or
//! a Core thread panics, the launcher gets one last line, `{"ev":"exit","reason":"crash",...}`,
//! whose message names the exception, the module and offset it happened at, and the thread. Then
//! the process ends at once with `TerminateProcess`, its exit code the exception's code
//! ([`ABORT_CODE`] for a panic).
//!
//! No crash ever opens a window ([`no_crash_ui`]): Windows' fault and critical-error boxes and
//! Windows Error Reporting's UI are off for the process, and the C runtime's `abort` neither shows
//! its message nor asks for a fault report. A stack overflow usually leaves no room to run the
//! handler; the process still ends with no window, and the launcher sees the exit code
//! (`0xC00000FD`) without an exit line, as docs/launcher-protocol.md describes.

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Execute,
}

/// What the handler knows about a fault, read from the exception record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fault {
    pub code: u32,
    /// Where the faulting instruction is, as a module's file name and the offset into it.
    pub at: Option<(String, u64)>,
    pub address: u64,
    /// For an access violation: what was attempted, and at which address.
    pub access: Option<(Access, u64)>,
    pub thread: Option<String>,
}

/// The NTSTATUS a Rust abort ends the process with on Windows (fail-fast).
pub const ABORT_CODE: u32 = 0xC000_0409;

pub fn exception_name(code: u32) -> Option<&'static str> {
    Some(match code {
        0x8000_0002 => "misaligned data",
        0x8000_0003 => "breakpoint",
        0x8000_0004 => "single step",
        0xC000_0005 => "access violation",
        0xC000_0006 => "in-page error",
        0xC000_001D => "illegal instruction",
        0xC000_0025 => "non-continuable exception",
        0xC000_008C => "array bounds exceeded",
        0xC000_008D => "float denormal operand",
        0xC000_008E => "float divide by zero",
        0xC000_008F => "float inexact result",
        0xC000_0090 => "float invalid operation",
        0xC000_0091 => "float overflow",
        0xC000_0092 => "float stack check",
        0xC000_0093 => "float underflow",
        0xC000_0094 => "integer divide by zero",
        0xC000_0095 => "integer overflow",
        0xC000_0096 => "privileged instruction",
        0xC000_00FD => "stack overflow",
        0xC000_0374 => "heap corruption",
        ABORT_CODE => "fail-fast",
        0xE06D_7363 => "C++ exception",
        _ => return None,
    })
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match exception_name(self.code) {
            Some(name) => f.write_str(name)?,
            None => write!(f, "exception 0x{:08X}", self.code)?,
        }
        match self.access {
            Some((Access::Read, a)) => write!(f, " reading 0x{a:x}")?,
            Some((Access::Write, a)) => write!(f, " writing 0x{a:x}")?,
            Some((Access::Execute, a)) => write!(f, " executing 0x{a:x}")?,
            None => {}
        }
        match &self.at {
            Some((module, offset)) => write!(f, " at {module}+0x{offset:x}")?,
            None => write!(f, " at 0x{:x}", self.address)?,
        }
        if let Some(t) = &self.thread {
            write!(f, " on thread {t}")?;
        }
        Ok(())
    }
}

/// The message for a panic: what it said, where, and on which thread.
pub fn panic_message(payload: &str, location: Option<(&str, u32)>, thread: Option<&str>) -> String {
    let mut s = format!("panic: {payload}");
    if let Some((file, line)) = location {
        s.push_str(&format!(" at {file}:{line}"));
    }
    if let Some(t) = thread {
        s.push_str(&format!(" on thread {t}"));
    }
    s
}

/// The access-violation details from an exception record's parameters: the kind of access
/// (0 read, 1 write, 8 execute) and the address.
pub fn access(code: u32, params: &[usize]) -> Option<(Access, u64)> {
    if code != 0xC000_0005 && code != 0xC000_0006 {
        return None;
    }
    let kind = match params.first()? {
        0 => Access::Read,
        1 => Access::Write,
        8 => Access::Execute,
        _ => return None,
    };
    Some((kind, *params.get(1)? as u64))
}

/// A file name without its folders, so a message never carries a user's paths.
/// A return address as a line shows it: by module and offset in a module the host loaded, else
/// as it is (the title's images, which the Core maps itself).
pub fn frame_text(address: u64, at: Option<(&str, u64)>) -> String {
    match at {
        Some((module, offset)) => format!("{module}+0x{offset:x}"),
        None => format!("0x{address:x}"),
    }
}

pub fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// How long each thread has stayed at the same stack, from samples of every thread: the stall
/// watch ([`watch_stalls`], off unless `XSEMU_STALL_WATCH` names its period in seconds). A
/// thread waiting at one place for minutes stands out from the threads that keep moving, and a
/// crash names each thread's time there beside its stack.
#[derive(Default)]
pub struct Stalls {
    threads: std::collections::HashMap<u64, Still>,
}

struct Still {
    frames: Vec<u64>,
    since: std::time::Instant,
    seen: std::time::Instant,
}

impl Stalls {
    /// The time a stall is first logged; it is logged again each time it doubles.
    pub const FIRST: std::time::Duration = std::time::Duration::from_secs(60);

    /// Records thread `tid` at `frames` at `now`: how long it has been there, and whether that
    /// time just passed a mark worth logging (one minute, then each doubling).
    pub fn observe(&mut self, now: std::time::Instant, tid: u64, frames: &[u64]) -> (std::time::Duration, bool) {
        let still = self.threads.entry(tid).or_insert_with(|| Still { frames: frames.to_vec(), since: now, seen: now });
        let before = still.seen.saturating_duration_since(still.since);
        if still.frames != frames {
            still.frames = frames.to_vec();
            still.since = now;
        }
        still.seen = now;
        let after = now.saturating_duration_since(still.since);
        let passed = std::iter::successors(Some(Self::FIRST), |m| m.checked_mul(2)).take_while(|&m| m <= after).any(|m| before < m);
        (after, passed)
    }

    /// Forgets the threads the sample taken at `now` didn't see: they have ended.
    pub fn forget_unseen(&mut self, now: std::time::Instant) {
        self.threads.retain(|_, s| s.seen == now);
    }

    /// How long thread `tid` had stayed at `frames` when last sampled, if it was sampled there.
    pub fn still_at(&self, tid: u64, frames: &[u64]) -> Option<std::time::Duration> {
        self.threads.get(&tid).filter(|s| s.frames == frames).map(|s| s.seen.saturating_duration_since(s.since))
    }
}

#[cfg(windows)]
pub use self::win::{Installed, install, no_crash_ui, set_notes, watch_stalls};

#[cfg(windows)]
mod win {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, HANDLE, HLOCAL, HMODULE, LocalFree, WAIT_OBJECT_0};
    use windows::Win32::Storage::FileSystem::WriteFile;
    use windows::Win32::System::Diagnostics::Debug::{
        CONTEXT, CONTEXT_FULL_AMD64, EXCEPTION_POINTERS, GetThreadContext, RtlLookupFunctionEntry, RtlVirtualUnwind,
        SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode, SetUnhandledExceptionFilter,
        UNW_FLAG_NHANDLER,
    };
    use windows::Win32::System::ErrorReporting::{WER_FAULT_REPORTING, WER_FAULT_REPORTING_NO_UI, WerSetFlags};
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW,
    };
    use windows::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualQuery};
    use windows::Win32::System::Threading::{
        CreateEventW, ExitProcess, GetCurrentProcess, GetCurrentThreadId, GetCurrentThreadStackLimits, GetThreadDescription, ResumeThread,
        SuspendThread, TerminateProcess, WaitForSingleObject,
    };
    use windows::core::PCWSTR;
    use xsemu_telemetry::thread::Role;

    use super::{ABORT_CODE, Fault, Stalls, access, file_name, frame_text, panic_message};
    use crate::pipe::Pipe;
    use crate::protocol::{self, ExitReason};

    const CONTINUE_SEARCH: i32 = 0;

    /// Keeps every crash of the process windowless: no fault, critical-error or missing-file box, no Windows Error
    /// Reporting UI, and a C runtime `abort` that ends the process without its message box or a fault report.
    /// Called first thing in `main`, and again by [`install`].
    pub fn no_crash_ui() {
        unsafe extern "C" {
            fn _set_abort_behavior(flags: u32, mask: u32) -> u32;
        }
        const WRITE_ABORT_MSG: u32 = 0x1;
        const CALL_REPORTFAULT: u32 = 0x2;
        // SAFETY: process-wide flags, set before anything can crash.
        unsafe {
            SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
            let _ = WerSetFlags(WER_FAULT_REPORTING(WER_FAULT_REPORTING_NO_UI));
            _set_abort_behavior(0, WRITE_ABORT_MSG | CALL_REPORTFAULT);
        }
    }

    /// Ends the process now with `code`, once the crash is reported: no unwinding, no exit handlers, no window.
    fn end(code: u32) -> ! {
        use std::io::Write;
        let _ = std::io::stderr().flush();
        // SAFETY: ends this process.
        let _ = unsafe { TerminateProcess(GetCurrentProcess(), code) };
        // SAFETY: as above, should terminating fail.
        unsafe { ExitProcess(code) }
    }

    pub(super) static PIPE: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());
    static STALLS: Mutex<Option<Stalls>> = Mutex::new(None);
    /// The stall watch's thread id, which a crash leaves out of its sample: the two never suspend each other.
    static WATCHER: AtomicU64 = AtomicU64::new(0);
    static REPORTED: AtomicBool = AtomicBool::new(false);
    static NOTES: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());
    static NOTED: AtomicBool = AtomicBool::new(false);

    /// What the executable logs once when the process crashes, before the crash line: its
    /// modules' counters for the stop.
    pub fn set_notes(notes: fn()) {
        NOTES.store(notes as *mut (), Ordering::SeqCst);
    }

    /// While it lives, a crash is reported on the pipe. Drop it before the pipe.
    pub struct Installed(());

    impl Drop for Installed {
        fn drop(&mut self) {
            PIPE.store(std::ptr::null_mut(), Ordering::SeqCst);
        }
    }

    /// Installs the unhandled-exception filter and the panic hook for the whole process.
    pub fn install(pipe: Option<&Pipe>) -> Installed {
        no_crash_ui();
        if let Some(p) = pipe {
            PIPE.store(p.raw().0, Ordering::SeqCst);
        }
        // SAFETY: `on_exception` has the filter's signature and stays valid for the process.
        unsafe { SetUnhandledExceptionFilter(Some(on_exception)) };
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            previous(info);
            let payload = info
                .payload()
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
                .unwrap_or("(no message)");
            let thread = thread_name();
            let location = info.location().map(|l| (l.file(), l.line()));
            report(ABORT_CODE, &panic_message(payload, location, thread.as_deref()));
            end(ABORT_CODE);
        }));
        Installed(())
    }

    /// Starts the stall watch: every `every`, each other thread's stack is sampled as a crash
    /// samples it; a thread still at the same stack after a minute is logged, and again each time
    /// that time doubles, and a crash logs each thread's time at its stack beside it. With
    /// `dump_title`, every sample also logs each title thread's stack, with the time since the watch
    /// started: where the title's threads are at each moment, moving or not.
    pub fn watch_stalls(every: Duration, dump_title: bool) -> std::io::Result<()> {
        *STALLS.lock().unwrap_or_else(|e| e.into_inner()) = Some(Stalls::default());
        xsemu_telemetry::thread::spawn("crash.stall-watch", Role::Telemetry, move || {
            let _scope = xsemu_telemetry::alloc::owner_scope(xsemu_telemetry::owner::Owner::Telemetry);
            // SAFETY: no preconditions.
            WATCHER.store(u64::from(unsafe { GetCurrentThreadId() }), Ordering::SeqCst);
            let started = Instant::now();
            loop {
                std::thread::sleep(every);
                let mut sampled = Vec::new();
                if each_other_thread(16, |thread| sampled.push(thread)).is_none() {
                    continue;
                }
                let now = Instant::now();
                if dump_title {
                    let at = now.duration_since(started).as_secs();
                    for thread in sampled.iter().filter(|t| t.role == Role::Title) {
                        let name = thread.name.as_deref().unwrap_or("");
                        eprintln!("xsemu-core: stacks at {at}s: thread {} \"{name}\": {}", thread.id, frames_text(&thread.frames));
                    }
                }
                let mut guard = STALLS.lock().unwrap_or_else(|e| e.into_inner());
                let Some(stalls) = guard.as_mut() else { return };
                for thread in &sampled {
                    let (still, passed) = stalls.observe(now, thread.id, &thread.frames);
                    if passed {
                        eprintln!(
                            "xsemu-core: stall: thread {} {} \"{}\" at the same stack for {}s: {}",
                            thread.id,
                            thread.role.label(),
                            thread.name.as_deref().unwrap_or(""),
                            still.as_secs(),
                            frames_text(&thread.frames)
                        );
                    }
                }
                stalls.forget_unseen(now);
            }
        })
        .map(drop)
    }

    fn frames_text(frames: &[u64]) -> String {
        let texts: Vec<String> = frames.iter().map(|&f| frame_text(f, module_at(f).as_ref().map(|(m, o)| (m.as_str(), *o)))).collect();
        texts.join(" ")
    }

    fn thread_name() -> Option<String> {
        xsemu_telemetry::thread::current_name().or_else(|| std::thread::current().name().map(str::to_owned))
    }

    /// The unhandled-exception filter: reports the fault, then ends the process with its code.
    unsafe extern "system" fn on_exception(info: *const EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system's pointers, valid for the call.
        match unsafe { report_fault(info) } {
            Some(code) => end(code),
            None => CONTINUE_SEARCH,
        }
    }

    /// Reports the fault `info` describes, its stack and every other thread's: its code, or `None` with no record.
    pub(super) unsafe fn report_fault(info: *const EXCEPTION_POINTERS) -> Option<u32> {
        // SAFETY: the system passes a valid record for the duration of the call.
        let record = unsafe { info.as_ref().and_then(|i| i.ExceptionRecord.as_ref()) }?;
        let code = record.ExceptionCode.0 as u32;
        let count = (record.NumberParameters as usize).min(record.ExceptionInformation.len());
        let address = record.ExceptionAddress as u64;
        let fault = Fault {
            code,
            at: module_at(address),
            address,
            access: access(code, &record.ExceptionInformation[..count]),
            thread: thread_name(),
        };
        report(code, &fault.to_string());
        // SAFETY: the context the system passed, valid for the call.
        if let Some(context) = unsafe { info.as_ref().and_then(|i| i.ContextRecord.as_ref()) } {
            let frames: Vec<String> = stack(*context, 24).iter().map(|f| format!("0x{f:x}")).collect();
            eprintln!("xsemu-core: crash stack: {}", frames.join(" "));
        }
        let stalls = STALLS.try_lock().ok();
        let count = each_other_thread(16, |thread| {
            let name = thread.name.as_deref().unwrap_or("");
            let still = match stalls.as_ref().and_then(|s| s.as_ref()).and_then(|s| s.still_at(thread.id, &thread.frames)) {
                Some(d) => format!(" (same stack {}s)", d.as_secs()),
                None => String::new(),
            };
            eprintln!("xsemu-core: thread {} {} \"{name}\"{still}: {}", thread.id, thread.role.label(), frames_text(&thread.frames));
        });
        eprintln!("xsemu-core: crash: {} other threads", count.unwrap_or(0));
        Some(code)
    }

    /// A thread context where the host's functions store it: they save and restore the vector
    /// registers with aligned moves, and the bindings' `CONTEXT` is only 8-byte aligned.
    #[repr(C, align(16))]
    pub(super) struct Aligned(pub(super) CONTEXT);

    /// The return addresses above the fault, at most `depth`, unwound with each image's own unwind
    /// table (a title image registers its own when mapped). The filter runs on the faulting thread,
    /// so the walk stays in the committed part of that thread's stack above the fault, and stops at
    /// a stack pointer outside it or one that doesn't move up: a damaged frame ends the list instead
    /// of faulting again.
    pub(super) fn stack(context: CONTEXT, depth: usize) -> Vec<u64> {
        committed_stack(context.Rsp).map_or_else(Vec::new, |bounds| walk(context, depth, bounds))
    }

    /// [`stack`] within the stack bounds `(low, high)`.
    fn walk(context: CONTEXT, depth: usize, bounds: (u64, u64)) -> Vec<u64> {
        let mut frames = Vec::with_capacity(depth);
        walk_into(context, depth, bounds, None, &mut frames);
        frames
    }

    /// [`walk`] into `frames` until it holds `depth`. With `moved`, `(from, to, len)`, the stack
    /// is a copy: the `len` bytes at `from` are at `to` now, and every register pointing into
    /// them is pointed at the copy before each step, since the frames saved in it point at the
    /// original.
    fn walk_into(context: CONTEXT, depth: usize, (low, high): (u64, u64), moved: Option<(u64, u64, u64)>, frames: &mut Vec<u64>) {
        let mut context = Aligned(context);
        let context = &mut context.0;
        let on_stack = |sp: u64| sp >= low && sp.checked_add(8).is_some_and(|end| end <= high) && sp.is_multiple_of(8);
        loop {
            if let Some((from, to, len)) = moved {
                for r in [
                    &mut context.Rsp,
                    &mut context.Rbp,
                    &mut context.Rbx,
                    &mut context.Rsi,
                    &mut context.Rdi,
                    &mut context.R12,
                    &mut context.R13,
                    &mut context.R14,
                    &mut context.R15,
                ] {
                    if (from..from + len).contains(r) {
                        *r = *r - from + to;
                    }
                }
            }
            if frames.len() >= depth || context.Rip == 0 || !on_stack(context.Rsp) {
                break;
            }
            let below = context.Rsp;
            let mut base = 0u64;
            // SAFETY: looks up the unwind entry of a code address of this process.
            let entry = unsafe { RtlLookupFunctionEntry(context.Rip, &mut base, None) };
            if entry.is_null() {
                // A leaf function: its return address is at the top of the stack.
                // SAFETY: reads the faulting thread's stack, which is still there.
                let Some(ret) = (unsafe { (context.Rsp as *const u64).as_ref() }).copied() else { break };
                context.Rip = ret;
                context.Rsp += 8;
            } else {
                let (mut handler, mut frame) = (std::ptr::null_mut(), 0u64);
                // SAFETY: unwinds one frame of a copy of the context with its function's own entry.
                unsafe { RtlVirtualUnwind(UNW_FLAG_NHANDLER, base, context.Rip, entry, context, &mut handler, &mut frame, None) };
            }
            if context.Rsp <= below {
                break;
            }
            frames.push(context.Rip);
        }
    }

    /// The readable, committed part of the calling thread's stack that holds `sp`, up to the
    /// stack's top. A stack commits downwards from its top in one block, so everything between a
    /// committed `sp` and the top is readable; the reserve below it isn't.
    fn committed_stack(sp: u64) -> Option<(u64, u64)> {
        let (mut low, mut high) = (0usize, 0usize);
        // SAFETY: writes the calling thread's stack bounds.
        unsafe { GetCurrentThreadStackLimits(&mut low, &mut high) };
        if sp < low as u64 || sp >= high as u64 {
            return None;
        }
        let (base, end) = committed_at(sp)?;
        (end >= high as u64).then_some((base, high as u64))
    }

    /// The committed read-write region holding `sp`, which on a stack runs up to its top.
    fn committed_at(sp: u64) -> Option<(u64, u64)> {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: describes the pages at an address of this process into `info`.
        let n = unsafe { VirtualQuery(Some(sp as *const core::ffi::c_void), &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        let readable = info.State == MEM_COMMIT && info.Protect == PAGE_READWRITE;
        (n != 0 && readable).then(|| (info.BaseAddress as u64, (info.BaseAddress as u64).saturating_add(info.RegionSize as u64)))
    }

    /// Another thread of the process as the crash found it.
    pub(super) struct Thread {
        pub(super) id: u64,
        pub(super) role: Role,
        /// What the OS calls it, which may be the title's own name for it.
        pub(super) name: Option<String>,
        pub(super) frames: Vec<u64>,
    }

    /// Every other registered thread (the title's and the Core's own; `xsemu_telemetry::thread`)
    /// with its role, OS name and up to `depth` return addresses, handed to `f` one at a time:
    /// what each was waiting on when the process crashed. It uses handles duplicated from the
    /// threads' registrations, since a confined process can't open its threads by id. Each
    /// thread is suspended only while its registers and its whole committed stack above its stack
    /// pointer are copied, into room allocated before, with no call that takes a lock (where the
    /// room turns out too small, the thread runs again, more is allocated and it is tried
    /// again); the stack is walked from the copy once the thread runs again, so neither a thread
    /// holding the heap's lock nor one holding the unwinder's can stop this, and the walk can't
    /// read past what the thread's own walk could. The stall watch's thread is left out of
    /// every sample but its own, so it and a crash never suspend each other. Returns how many
    /// threads there were, or `None` when the registrations were busy and nothing was sampled.
    pub(super) fn each_other_thread(depth: usize, mut f: impl FnMut(Thread)) -> Option<usize> {
        // SAFETY: no preconditions.
        let me = u64::from(unsafe { GetCurrentThreadId() });
        let watcher = WATCHER.load(Ordering::SeqCst);
        let held: Vec<_> =
            xsemu_telemetry::thread::try_held()?.into_iter().filter(|h| h.named.tid != me && h.named.tid != watcher).collect();
        let count = held.len();
        /// Zeroed room past the copy, for an unwind that reads just above the stack's top.
        const SLACK: usize = 512;
        for h in held {
            let handle = HANDLE(h.handle() as *mut core::ffi::c_void);
            let name = if h.handle() != 0 { description(handle) } else { None };
            let mut copy: Vec<u64> = vec![0; (64 << 10) / 8 + SLACK];
            let mut frames = Vec::with_capacity(depth);
            let mut context = Aligned(CONTEXT { ContextFlags: CONTEXT_FULL_AMD64, ..Default::default() });
            let mut copied = None;
            for _ in 0..4 {
                let mut wanted = None;
                // SAFETY: a handle of our own to a thread of this process, resumed whatever
                // happens in between. While it is suspended its stack can't change or go away,
                // so its committed bytes from its stack pointer up are read as they are; the copy
                // has room for them, checked first.
                unsafe {
                    if h.handle() == 0 || SuspendThread(handle) == u32::MAX {
                        break;
                    }
                    if GetThreadContext(handle, &mut context.0).is_ok() {
                        let sp = context.0.Rsp;
                        if let Some((_, top)) = committed_at(sp).filter(|_| sp.is_multiple_of(8)) {
                            let len = (top - sp) as usize;
                            if len <= (copy.len() - SLACK) * 8 {
                                std::ptr::copy_nonoverlapping(sp as *const u8, copy.as_mut_ptr().cast::<u8>(), len);
                                copied = Some((sp, len as u64));
                            } else {
                                wanted = Some(len);
                            }
                        }
                    }
                    ResumeThread(handle);
                }
                match wanted {
                    Some(len) => copy = vec![0; len.div_ceil(8) + (64 << 10) / 8 + SLACK],
                    None => break,
                }
            }
            let context = context.0;
            if context.Rip != 0 {
                frames.push(context.Rip);
            }
            if let Some((sp, len)) = copied {
                let to = copy.as_ptr() as u64;
                walk_into(context, depth, (to, to + len), Some((sp, to, len)), &mut frames);
            }
            f(Thread { id: h.named.tid, role: h.named.role, name, frames });
        }
        Some(count)
    }

    fn description(handle: HANDLE) -> Option<String> {
        // SAFETY: the description is the system's own allocation, read then freed once.
        unsafe {
            let p = GetThreadDescription(handle).ok()?;
            let text = p.to_string().ok();
            let _ = LocalFree(Some(HLOCAL(p.0.cast())));
            text.filter(|s| !s.is_empty())
        }
    }

    /// The module holding `address`, by file name, and the offset into it.
    pub(super) fn module_at(address: u64) -> Option<(String, u64)> {
        let mut module = HMODULE::default();
        let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
        // SAFETY: with FROM_ADDRESS the name argument is read as an address; no reference is taken.
        unsafe { GetModuleHandleExW(flags, PCWSTR(address as *const u16), &mut module) }.ok()?;
        let mut buf = [0u16; 520];
        // SAFETY: writes at most buf.len() characters.
        let len = unsafe { GetModuleFileNameW(Some(module), &mut buf) } as usize;
        let path = String::from_utf16_lossy(&buf[..len.min(buf.len())]);
        Some((file_name(&path).to_owned(), address.wrapping_sub(module.0 as u64)))
    }

    /// Prints the message and, once per process, sends the exit line on the pipe.
    fn report(code: u32, message: &str) {
        let notes = NOTES.load(Ordering::SeqCst);
        if !notes.is_null() && !NOTED.swap(true, Ordering::SeqCst) {
            // SAFETY: only `set_notes` stores here, always a `fn()`.
            let notes = unsafe { std::mem::transmute::<*mut (), fn()>(notes) };
            notes();
        }
        eprintln!("xsemu-core: crash: {message}");
        if REPORTED.swap(true, Ordering::SeqCst) {
            return;
        }
        let pipe = HANDLE(PIPE.load(Ordering::SeqCst));
        if !pipe.is_invalid() && !pipe.0.is_null() {
            send(pipe, &protocol::exit(code as i32, ExitReason::Crash, message));
        }
    }

    /// One overlapped write with its own event and a 2 s limit. The pipe's own writer may be held
    /// by the thread that crashed, so it isn't used.
    pub(super) fn send(pipe: HANDLE, line: &str) -> bool {
        // SAFETY: a manual-reset event, closed below.
        let Ok(event) = (unsafe { CreateEventW(None, true, false, None) }) else { return false };
        let mut ov = OVERLAPPED { hEvent: event, ..Default::default() };
        let mut written = 0u32;
        // SAFETY: the buffer and OVERLAPPED outlive the write: it completes, or is cancelled and
        // waited for, before they go.
        let ok = unsafe {
            let started = match WriteFile(pipe, Some(line.as_bytes()), None, Some(&mut ov)) {
                Ok(()) => true,
                Err(e) => e.code() == ERROR_IO_PENDING.to_hresult(),
            };
            started && {
                if WaitForSingleObject(event, 2000) != WAIT_OBJECT_0 {
                    let _ = CancelIoEx(pipe, Some(&ov));
                }
                GetOverlappedResult(pipe, &ov, &mut written, true).is_ok() && written as usize == line.len()
            }
        };
        // SAFETY: owned event, closed once.
        let _ = unsafe { CloseHandle(event) };
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn the_stack_walk_finds_its_callers_and_stops_at_a_damaged_frame() {
        use windows::Win32::System::Diagnostics::Debug::{CONTEXT, RtlCaptureContext};
        #[inline(never)]
        fn walk_from_here() -> Vec<u64> {
            let mut context = super::win::Aligned(CONTEXT::default());
            // SAFETY: captures the calling thread's own registers into a 16-byte aligned record.
            unsafe { RtlCaptureContext(&mut context.0) };
            super::win::stack(context.0, 24)
        }
        let frames = walk_from_here();
        assert!(frames.len() >= 2, "the callers above: {frames:x?}");
        let test = the_stack_walk_finds_its_callers_and_stops_at_a_damaged_frame as *const () as u64;
        assert!(frames.iter().any(|&f| f > test && f < test + 0x1000), "this test among them: {frames:x?} (test at {test:x})");

        let damaged = CONTEXT { Rip: 0x1234, Rsp: 0x10, ..Default::default() };
        assert!(super::win::stack(damaged, 24).is_empty(), "a stack pointer off the thread's stack ends the walk");

        let (mut low, mut high) = (0usize, 0usize);
        // SAFETY: writes this thread's stack bounds.
        unsafe { windows::Win32::System::Threading::GetCurrentThreadStackLimits(&mut low, &mut high) };
        let reserve = CONTEXT { Rip: 0x1234, Rsp: low as u64, ..Default::default() };
        assert!(super::win::stack(reserve, 24).is_empty(), "the stack's uncommitted reserve is never read");
    }

    #[test]
    fn an_access_violation_names_the_access_the_module_and_the_thread() {
        let f = Fault {
            code: 0xC000_0005,
            at: Some(("Title.exe".into(), 0x1234)),
            address: 0x1_4000_1234,
            access: access(0xC000_0005, &[1, 0x10]),
            thread: Some("title/3".into()),
        };
        assert_eq!(f.to_string(), "access violation writing 0x10 at Title.exe+0x1234 on thread title/3");
    }

    #[test]
    fn an_unknown_exception_in_no_module_keeps_its_code_and_address() {
        let f = Fault { code: 0xE000_0001, at: None, address: 0xdead, access: access(0xE000_0001, &[1, 2]), thread: None };
        assert_eq!(f.to_string(), "exception 0xE0000001 at 0xdead");
    }

    #[test]
    fn access_kinds_are_read_from_the_record() {
        assert_eq!(access(0xC000_0005, &[0, 8]), Some((Access::Read, 8)));
        assert_eq!(access(0xC000_0005, &[8, 9]), Some((Access::Execute, 9)));
        assert_eq!(access(0xC000_0005, &[3, 9]), None);
        assert_eq!(access(0xC000_0005, &[1]), None);
    }

    #[test]
    fn a_thread_at_one_stack_is_logged_at_a_minute_and_each_doubling() {
        let start = std::time::Instant::now();
        let at = |s: u64| start + std::time::Duration::from_secs(s);
        let mut stalls = Stalls::default();
        let waiting = [0x1000, 0x2000];
        let logged: Vec<u64> = (0..=300).step_by(5).filter(|&s| stalls.observe(at(s), 7, &waiting).1).collect();
        assert_eq!(logged, [60, 120, 240]);
        assert_eq!(stalls.still_at(7, &waiting), Some(std::time::Duration::from_secs(300)));
        assert_eq!(stalls.still_at(7, &[0x1000]), None, "a crash at another stack isn't given the old time");
        let (still, logged) = stalls.observe(at(305), 7, &[0x1000, 0x3000]);
        assert_eq!((still.as_secs(), logged), (0, false), "a thread that moves starts again");
        stalls.observe(at(310), 8, &waiting);
        stalls.forget_unseen(at(310));
        assert_eq!(stalls.still_at(7, &[0x1000, 0x3000]), None, "a thread no sample sees any more is forgotten");
        assert_eq!(stalls.still_at(8, &waiting), Some(std::time::Duration::ZERO));
    }

    #[test]
    fn a_sample_that_skips_a_mark_logs_once() {
        let start = std::time::Instant::now();
        let mut stalls = Stalls::default();
        stalls.observe(start, 1, &[1]);
        let (_, logged) = stalls.observe(start + std::time::Duration::from_secs(500), 1, &[1]);
        assert!(logged);
        assert!(!stalls.observe(start + std::time::Duration::from_secs(501), 1, &[1]).1);
    }

    #[test]
    fn frames_in_host_modules_are_named_by_module_and_offset() {
        assert_eq!(frame_text(0x7ffa_0000_1234, Some(("ntdll.dll", 0x1234))), "ntdll.dll+0x1234");
        assert_eq!(frame_text(0x1_4221_5c35, None), "0x142215c35");
    }

    #[cfg(windows)]
    #[test]
    fn a_crash_finds_every_other_thread_and_where_it_waits() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let sleeper = xsemu_telemetry::thread::spawn("crash-test-sleeper", xsemu_telemetry::thread::Role::Io, move || {
            ready_tx.send(()).unwrap();
            rx.recv().unwrap();
        })
        .unwrap();
        ready_rx.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let mut threads = Vec::new();
        win::each_other_thread(16, |t| threads.push(t));
        let found = threads.iter().find(|t| t.name.as_deref() == Some("crash-test-sleeper")).expect("the sleeping thread is listed");
        assert_eq!(found.role, xsemu_telemetry::thread::Role::Io);
        assert!(found.frames.len() > 2, "its stack is walked: {:x?}", found.frames);
        let in_ntdll = found.frames.iter().any(|&f| win::module_at(f).is_some_and(|(m, _)| m.eq_ignore_ascii_case("ntdll.dll")));
        assert!(in_ntdll, "it waits in the OS: {:x?}", found.frames);
        tx.send(()).unwrap();
        sleeper.join().unwrap();
    }

    #[test]
    fn messages_carry_file_names_not_paths() {
        assert_eq!(file_name(r"C:\Users\someone\Games\Title.exe"), "Title.exe");
        assert_eq!(file_name("xsemu-core.exe"), "xsemu-core.exe");
        assert_eq!(panic_message("boom", Some(("src/app.rs", 7)), Some("present")), "panic: boom at src/app.rs:7 on thread present");
    }

    /// What `crash_child` crashes with, in the child the test below starts.
    #[cfg(windows)]
    const CRASH_CHILD: &str = "XSEMU_CRASH_CHILD";

    /// The process ids of every `WerFault.exe` running.
    #[cfg(windows)]
    fn wer_faults() -> Vec<String> {
        let out = std::process::Command::new("tasklist").args(["/FI", "IMAGENAME eq WerFault.exe", "/FO", "CSV", "/NH"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with("\"werfault.exe\""))
            .filter_map(|l| l.split(',').nth(1).map(str::to_owned))
            .collect()
    }

    /// A fault, a panic and a C runtime abort each end the process within seconds, with the fault's code,
    /// [`ABORT_CODE`] and the runtime's 3, and none starts Windows Error Reporting or opens a window.
    #[cfg(windows)]
    #[test]
    fn a_crash_ends_the_process_at_once_with_no_window() {
        let exe = std::env::current_exe().unwrap();
        for (how, code) in [("fault", 0xC000_0005u32), ("panic", ABORT_CODE), ("abort", 3)] {
            let before = wer_faults();
            let mut child = std::process::Command::new(&exe)
                .args(["--exact", "crash::tests::crash_child", "--ignored", "--test-threads=1"])
                .env(CRASH_CHILD, how)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let start = std::time::Instant::now();
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if start.elapsed() > std::time::Duration::from_secs(10) {
                    let _ = child.kill();
                    panic!("a {how} left the process running past 10 s");
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            assert_eq!(status.code().map(|c| c as u32), Some(code), "{how}");
            std::thread::sleep(std::time::Duration::from_millis(500));
            let new: Vec<String> = wer_faults().into_iter().filter(|p| !before.contains(p)).collect();
            assert!(new.is_empty(), "a {how} started WerFault.exe {new:?}");
        }
    }

    /// The child of the test above: crashes as `XSEMU_CRASH_CHILD` says, with the handler installed.
    #[cfg(windows)]
    #[test]
    #[ignore = "run by a_crash_ends_the_process_at_once_with_no_window in a child process"]
    fn crash_child() {
        let Ok(how) = std::env::var(CRASH_CHILD) else { return };
        let _installed = install(None);
        match how.as_str() {
            // SAFETY: none: the write faults on purpose, at an address no page is ever mapped at.
            "fault" => unsafe { std::ptr::without_provenance_mut::<u32>(0x10).write_volatile(1) },
            "panic" => drop(
                xsemu_telemetry::thread::spawn("crash-test-panic", xsemu_telemetry::thread::Role::Io, || panic!("a test panic"))
                    .unwrap()
                    .join(),
            ),
            "abort" => {
                unsafe extern "C" {
                    fn abort() -> !;
                }
                // SAFETY: the C runtime's abort, on purpose.
                unsafe { abort() }
            }
            _ => {}
        }
        std::thread::sleep(std::time::Duration::from_secs(30));
    }

    #[cfg(windows)]
    #[test]
    fn a_fault_is_located_in_its_module_and_reported_on_the_pipe() {
        use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, NTSTATUS};
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile,
        };
        use windows::Win32::System::Diagnostics::Debug::{EXCEPTION_POINTERS, EXCEPTION_RECORD};
        use windows::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE};
        use windows::core::HSTRING;

        let here = a_fault_is_located_in_its_module_and_reported_on_the_pipe as *const () as usize as u64;
        let (module, offset) = win::module_at(here).unwrap();
        assert!(module.ends_with(".exe") && !module.contains('\\'), "{module}");
        assert!(offset > 0 && offset < 1 << 32);

        let name = HSTRING::from(format!(r"\\.\pipe\xsemu-crash-test-{}", std::process::id()));
        // SAFETY: plain pipe creation and opening; both handles are closed below.
        unsafe {
            let server = CreateNamedPipeW(&name, PIPE_ACCESS_DUPLEX, PIPE_TYPE_BYTE, 1, 4096, 4096, 0, None);
            assert!(!server.is_invalid());
            let client =
                CreateFileW(&name, (GENERIC_READ | GENERIC_WRITE).0, FILE_SHARE_NONE, None, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, None)
                    .unwrap();
            let mut record = EXCEPTION_RECORD {
                ExceptionCode: NTSTATUS(0xC000_0005u32 as i32),
                ExceptionAddress: here as *mut core::ffi::c_void,
                NumberParameters: 2,
                ..Default::default()
            };
            record.ExceptionInformation[0] = 1;
            record.ExceptionInformation[1] = 0x10;
            let pointers = EXCEPTION_POINTERS { ExceptionRecord: &mut record, ContextRecord: std::ptr::null_mut() };
            win::PIPE.store(client.0, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(win::report_fault(&pointers), Some(0xC000_0005), "the filter ends the process with this code");
            win::PIPE.store(std::ptr::null_mut(), std::sync::atomic::Ordering::SeqCst);
            let mut buf = [0u8; 256];
            let mut read = 0u32;
            ReadFile(server, Some(&mut buf), Some(&mut read), None).unwrap();
            let got: serde_json::Value = serde_json::from_slice(&buf[..read as usize]).unwrap();
            assert_eq!(got["reason"], "crash");
            let message = got["message"].as_str().unwrap();
            assert!(message.starts_with("access violation writing 0x10 at ") && message.contains(".exe+0x"), "{message}");
            assert_eq!(got["code"].as_i64(), Some(i64::from(0xC000_0005u32 as i32)));
            let _ = CloseHandle(client);
            let _ = CloseHandle(server);
        }
    }
}
