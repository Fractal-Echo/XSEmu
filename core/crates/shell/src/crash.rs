//! The crash handler. When a thread of the Core or the title faults with nothing to catch it, or
//! a Core thread panics, the launcher gets one last line, `{"ev":"exit","reason":"crash",...}`,
//! whose message names the exception, the module and offset it happened at, and the thread. Then
//! the process ends as it would have: Windows' default handling for a fault (the exit code is the
//! exception code), an abort for a panic.
//!
//! A stack overflow usually leaves no room to run the handler; the launcher still sees the exit
//! code (`0xC00000FD`) without an exit line, as docs/launcher-protocol.md describes.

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

/// What a C++ exception threw, from its record's parameters as MSVC's runtime raises it (a magic number, the
/// object, its throw information and the image base that information is relative to, or none for the pure form's
/// whole pointers) and the memory `read` gives
/// back: the types a handler could catch it as, most derived first, and what a `std::exception` says. `None` for
/// another exception or a record it can't follow.
pub fn thrown(params: &[usize], read: impl Fn(u64, usize) -> Option<Vec<u8>>) -> Option<String> {
    const MAGIC: [usize; 4] = [0x1993_0520, 0x1993_0521, 0x1993_0522, 0x0199_4000];
    let (object, info) = (*params.get(1)? as u64, *params.get(2)? as u64);
    if !MAGIC.contains(params.first()?) || info == 0 {
        return None;
    }
    let base = params.get(3).map_or(0, |&b| b as u64);
    let u32_at = |at: u64| read(at, 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let u64_at = |at: u64| read(at, 8).map(|b| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]));
    // The throw information's pointers: image-relative 32-bit offsets from `base`, or with no base (the runtime's
    // pure form) whole 64-bit pointers, each structure's fields aligned to them.
    let relative = base != 0;
    let pointer = |at: u64| if relative { u32_at(at).map(|r| base.wrapping_add(u64::from(r))) } else { u64_at(at) };
    let (types_at, first, step, type_at) = if relative { (12, 4, 4, 4) } else { (24, 8, 8, 8) };
    let types = pointer(info + types_at)?;
    let count = u32_at(types)?.min(16);
    let mut names = Vec::new();
    for i in 0..u64::from(count) {
        let Some(descriptor) = pointer(types + first + step * i).and_then(|catchable| pointer(catchable + type_at)) else { continue };
        if let Some(name) = c_string(&read, descriptor + 16, 256).filter(|n| n.starts_with(".?A")) {
            names.push(demangled(&name));
        }
    }
    if names.is_empty() {
        return None;
    }
    let mut text = names.join(", ");
    if names.iter().any(|n| n == "std::exception") {
        let what =
            read(object + 8, 8).map(|b| u64::from_le_bytes(b[..8].try_into().unwrap_or_default())).and_then(|at| c_string(&read, at, 512));
        if let Some(what) = what {
            text.push_str(&format!(": \"{what}\""));
        }
    }
    Some(text)
}

/// The NUL-terminated string at `at`, at most `max` bytes, read a byte at a time so a string ending before an
/// unreadable page still reads.
fn c_string(read: &impl Fn(u64, usize) -> Option<Vec<u8>>, at: u64, max: usize) -> Option<String> {
    if at == 0 {
        return None;
    }
    let mut bytes = Vec::new();
    for i in 0..max as u64 {
        match read(at + i, 1)?.first().copied()? {
            0 => return Some(String::from_utf8_lossy(&bytes).into_owned()),
            b => bytes.push(b),
        }
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// A type descriptor's name (`.?AVruntime_error@std@@`) as C++ writes it (`std::runtime_error`); a name of another
/// shape stays as it is.
fn demangled(name: &str) -> String {
    let Some(inner) = name.strip_prefix(".?AV").or_else(|| name.strip_prefix(".?AU")).and_then(|n| n.strip_suffix("@@")) else {
        return name.to_string();
    };
    if inner.contains(['?', '$']) {
        return name.to_string();
    }
    inner.split('@').rev().collect::<Vec<_>>().join("::")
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

#[cfg(windows)]
pub use self::win::{Installed, install, set_notes};

#[cfg(windows)]
mod win {
    use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

    use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, HANDLE, HLOCAL, HMODULE, LocalFree, WAIT_OBJECT_0};
    use windows::Win32::Storage::FileSystem::WriteFile;
    use windows::Win32::System::Diagnostics::Debug::{
        CONTEXT, CONTEXT_FULL_AMD64, EXCEPTION_POINTERS, GetThreadContext, ReadProcessMemory, RtlLookupFunctionEntry, RtlVirtualUnwind,
        SetUnhandledExceptionFilter, UNW_FLAG_NHANDLER,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW,
    };
    use windows::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualQuery};
    use windows::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, GetCurrentThreadId, GetCurrentThreadStackLimits, GetThreadDescription, ResumeThread,
        SuspendThread, WaitForSingleObject,
    };
    use windows::core::PCWSTR;
    use xsemu_telemetry::thread::Role;

    use super::{ABORT_CODE, Fault, access, file_name, frame_text, panic_message};
    use crate::pipe::Pipe;
    use crate::protocol::{self, ExitReason};

    const CONTINUE_SEARCH: i32 = 0;

    pub(super) static PIPE: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());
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
            std::process::abort();
        }));
        Installed(())
    }

    fn thread_name() -> Option<String> {
        xsemu_telemetry::thread::current_name().or_else(|| std::thread::current().name().map(str::to_owned))
    }

    pub(super) unsafe extern "system" fn on_exception(info: *const EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system passes a valid record for the duration of the call.
        let Some(record) = (unsafe { info.as_ref().and_then(|i| i.ExceptionRecord.as_ref()) }) else {
            return CONTINUE_SEARCH;
        };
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
        let params = &record.ExceptionInformation[..count];
        match super::thrown(params, read_own) {
            Some(what) => eprintln!("xsemu-core: crash: threw {what}"),
            None if code == 0xE06D_7363 => {
                let raw: Vec<String> = params.iter().map(|p| format!("0x{p:x}")).collect();
                eprintln!("xsemu-core: crash: threw something its record doesn't describe: {}", raw.join(" "));
            }
            None => {}
        }
        // SAFETY: the context the system passed, valid for the call.
        if let Some(context) = unsafe { info.as_ref().and_then(|i| i.ContextRecord.as_ref()) } {
            let frames: Vec<String> = stack(*context, 24).iter().map(|f| format!("0x{f:x}")).collect();
            eprintln!("xsemu-core: crash stack: {}", frames.join(" "));
        }
        let count = each_other_thread(16, |thread| {
            let frames: Vec<String> =
                thread.frames.iter().map(|&f| frame_text(f, module_at(f).as_ref().map(|(m, o)| (m.as_str(), *o)))).collect();
            let name = thread.name.as_deref().unwrap_or("");
            eprintln!("xsemu-core: thread {} {} \"{name}\": {}", thread.id, thread.role.label(), frames.join(" "));
        });
        eprintln!("xsemu-core: crash: {count} other threads");
        CONTINUE_SEARCH
    }

    /// `len` bytes of this process's memory at `at`, or `None` where they aren't readable, without faulting.
    fn read_own(at: u64, len: usize) -> Option<Vec<u8>> {
        let mut out = vec![0u8; len];
        // SAFETY: reads this process's own memory into a buffer of `len` bytes; an unreadable page fails the call.
        unsafe { ReadProcessMemory(GetCurrentProcess(), at as *const core::ffi::c_void, out.as_mut_ptr().cast(), len, None) }.ok()?;
        Some(out)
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
    /// read past what the thread's own walk could. Returns how many threads there were.
    pub(super) fn each_other_thread(depth: usize, mut f: impl FnMut(Thread)) -> usize {
        // SAFETY: no preconditions.
        let me = u64::from(unsafe { GetCurrentThreadId() });
        let held: Vec<_> = xsemu_telemetry::thread::try_held().unwrap_or_default().into_iter().filter(|h| h.named.tid != me).collect();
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
        count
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
    /// A C++ exception names the types it can be caught as and what a `std::exception` says, read through the
    /// image-relative throw information MSVC's runtime raises it with; another exception names nothing.
    #[test]
    fn a_cxx_exception_names_what_it_threw() {
        let mut memory = std::collections::HashMap::<u64, u8>::new();
        let mut put = |at: u64, bytes: &[u8]| {
            for (i, b) in bytes.iter().enumerate() {
                memory.insert(at + i as u64, *b);
            }
        };
        let base = 0x1000_0000u64;
        put(base + 0x100, &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00, 0x02, 0, 0]);
        put(base + 0x200, &[2, 0, 0, 0, 0x00, 0x03, 0, 0, 0x40, 0x03, 0, 0]);
        put(base + 0x300, &[0, 0, 0, 0, 0x00, 0x04, 0, 0]);
        put(base + 0x340, &[0, 0, 0, 0, 0x00, 0x05, 0, 0]);
        put(base + 0x410, b".?AVruntime_error@std@@\0");
        put(base + 0x510, b".?AVexception@std@@\0");
        put(0x2000_0008, &0x3000_0000u64.to_le_bytes());
        put(0x3000_0000, b"out of slots\0");
        let read = |at: u64, len: usize| (0..len as u64).map(|i| memory.get(&(at + i)).copied()).collect::<Option<Vec<u8>>>();
        let params = [0x1993_0520, 0x2000_0000, (base + 0x100) as usize, base as usize];
        assert_eq!(thrown(&params, read).as_deref(), Some("std::runtime_error, std::exception: \"out of slots\""));
        assert_eq!(thrown(&[1, 0x2000_0000, (base + 0x100) as usize, base as usize], read), None);
        let mut memory = std::collections::HashMap::<u64, u8>::new();
        let mut put = |at: u64, bytes: &[u8]| {
            for (i, b) in bytes.iter().enumerate() {
                memory.insert(at + i as u64, *b);
            }
        };
        put(0x5000_0018, &0x5000_0100u64.to_le_bytes());
        put(0x5000_0100, &1u32.to_le_bytes());
        put(0x5000_0108, &0x5000_0200u64.to_le_bytes());
        put(0x5000_0208, &0x5000_0300u64.to_le_bytes());
        put(0x5000_0310, b".?AVbad_alloc@std@@\0");
        let read = |at: u64, len: usize| (0..len as u64).map(|i| memory.get(&(at + i)).copied()).collect::<Option<Vec<u8>>>();
        assert_eq!(thrown(&[0x0199_4000, 0x2000_0000, 0x5000_0000, 0], read).as_deref(), Some("std::bad_alloc"), "the pure form");
        assert_eq!(demangled(".?AV?$basic_string@DU?$char_traits@D@std@@@std@@"), ".?AV?$basic_string@DU?$char_traits@D@std@@@std@@");
    }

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
            assert_eq!(win::on_exception(&pointers), 0, "the filter lets Windows end the process");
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
