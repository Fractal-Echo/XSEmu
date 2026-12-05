//! Windows samplers.
//!
//! - Per core: `NtQuerySystemInformation` processor performance information (idle and kernel+user
//!   times in 100 ns; kernel time includes idle).
//! - Per thread: every thread of the process from a Toolhelp snapshot, CPU time from
//!   `QueryThreadCycleTime` (TSC ticks), converted with the TSC rate measured over the same
//!   interval. Names from `GetThreadDescription` for threads the registry doesn't know, start
//!   addresses from `NtQueryInformationThread`. Once the process is confined, opening a thread by
//!   its id is refused, so each thread is read through a handle taken on it as it started, by the
//!   Core's TLS callback ([`ON_THREAD`]), or through its registration.
//! - Memory: `GetProcessMemoryInfo` (private bytes, working set) and `GlobalMemoryStatusEx`; every
//!   few seconds, a `VirtualQuery` pass for the private bytes outside the Core's ranges and
//!   `HeapSummary` for the heaps among them.

use std::collections::HashMap;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::Wdk::System::SystemInformation::{NtQuerySystemInformation, SYSTEM_INFORMATION_CLASS};
use windows::Wdk::System::Threading::{NtQueryInformationThread, THREADINFOCLASS};
use windows::Win32::Foundation::{CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW,
};
use windows::Win32::System::Memory::{
    GetProcessHeaps, HEAP_SUMMARY, HeapSummary, MEM_COMMIT, MEM_FREE, MEM_IMAGE, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, VirtualQuery,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId, GetThreadDescription, OpenThread,
    THREAD_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::WindowsProgramming::QueryThreadCycleTime;

use super::{Raw, RawThread, core_load};
use crate::sampler::{ProcessMemory, SystemMemory};

/// How often the pass over the address space runs.
const HOST_EVERY: Duration = Duration::from_secs(2);

const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION: SYSTEM_INFORMATION_CLASS = SYSTEM_INFORMATION_CLASS(8);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessorTimes {
    idle: i64,
    kernel: i64,
    user: i64,
    dpc: i64,
    interrupt: i64,
    interrupt_count: u32,
}

struct Tracked {
    handle: HANDLE,
    cycles: u64,
    name: Option<String>,
    start: u64,
}

pub(crate) struct Probe {
    cores: Vec<(u64, u64)>,
    threads: HashMap<u32, Tracked>,
    at: Instant,
    tsc: u64,
    /// The last pass over the address space: when, and its (outside, heaps).
    host: Option<(Instant, (u64, u64))>,
}

// SAFETY: the thread handles are owned by the probe, used only by the thread that holds it, and
// closed on drop.
unsafe impl Send for Probe {}

impl Probe {
    pub fn new() -> Probe {
        hook();
        let mut p = Probe { cores: read_cores(), threads: HashMap::new(), at: Instant::now(), tsc: tsc(), host: None };
        p.refresh_threads();
        p
    }

    pub fn sample(&mut self) -> Raw {
        let now = Instant::now();
        let tsc_now = tsc();
        let seconds = now.duration_since(self.at).as_secs_f64().max(1e-3);
        let cycles_per_second = (tsc_now.wrapping_sub(self.tsc) as f64 / seconds).max(1.0);
        let cores_now = read_cores();
        let cores = cores_now.iter().enumerate().map(|(i, c)| core_load(self.cores.get(i).copied().unwrap_or(*c), *c)).collect();
        let before: HashMap<u32, u64> = self.threads.iter().map(|(t, x)| (*t, x.cycles)).collect();
        self.refresh_threads();
        let threads = self
            .threads
            .iter()
            .map(|(tid, t)| {
                let delta = before.get(tid).map_or(0, |b| t.cycles.saturating_sub(*b));
                RawThread {
                    tid: u64::from(*tid),
                    os_name: t.name.clone(),
                    start: t.start,
                    load: (delta as f64 / (cycles_per_second * seconds)) as f32,
                }
            })
            .collect();
        self.cores = cores_now;
        self.at = now;
        self.tsc = tsc_now;
        let (outside, heaps) = match self.host {
            Some((at, host)) if now.duration_since(at) < HOST_EVERY => host,
            _ => self.host.insert((now, read_host())).1,
        };
        Raw { cores, threads, process: ProcessMemory { outside, heaps, ..read_process() }, system: read_system() }
    }

    /// Opens threads that appeared since the last sample, closes the ones that ended, and reads
    /// every thread's cycle count.
    fn refresh_threads(&mut self) {
        let mut alive = process_threads();
        alive.extend(crate::thread::known_tids().into_iter().map(|t| t as u32));
        alive.sort_unstable();
        alive.dedup();
        self.threads.retain(|tid, t| {
            let keep = alive.contains(tid);
            if !keep {
                // SAFETY: the handle was opened by this probe and is closed once.
                let _ = unsafe { CloseHandle(t.handle) };
            }
            keep
        });
        for tid in alive {
            let entry = match self.threads.entry(tid) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(v) => {
                    let handle = match crate::thread::handle_of(u64::from(tid)) {
                        0 => {
                            // SAFETY: plain query-rights open of a thread of this process.
                            let Ok(handle) = (unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, tid) }) else { continue };
                            handle
                        }
                        held => HANDLE(held as *mut c_void),
                    };
                    v.insert(Tracked { handle, cycles: 0, name: description(handle), start: start_address(handle) })
                }
            };
            let mut cycles = 0u64;
            // SAFETY: the handle is open with query rights.
            if unsafe { QueryThreadCycleTime(entry.handle, &mut cycles) }.is_ok() {
                entry.cycles = cycles;
            }
            if entry.name.is_none() {
                entry.name = description(entry.handle);
            }
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        for t in self.threads.values() {
            // SAFETY: opened by this probe, closed once.
            let _ = unsafe { CloseHandle(t.handle) };
        }
    }
}

pub(crate) fn current_tid() -> u64 {
    // SAFETY: no preconditions.
    u64::from(unsafe { GetCurrentThreadId() })
}

/// A handle to the calling thread with every access, or 0. Duplicating the thread's own
/// pseudo-handle needs no access check, so it works after the process is confined, where opening
/// a thread by its id is refused.
pub(crate) fn current_thread() -> u64 {
    // SAFETY: no preconditions; the pseudo-handle needs no closing.
    duplicate(unsafe { GetCurrentThread() })
}

/// Another handle to the thread `handle` names, with the same access, or 0.
pub(crate) fn duplicate_thread(handle: u64) -> u64 {
    if handle == 0 { 0 } else { duplicate(HANDLE(handle as *mut core::ffi::c_void)) }
}

fn duplicate(handle: HANDLE) -> u64 {
    let mut out = HANDLE::default();
    // SAFETY: duplicates a thread handle of this process within this process into `out`.
    let ok = unsafe { DuplicateHandle(GetCurrentProcess(), handle, GetCurrentProcess(), &mut out, 0, false, DUPLICATE_SAME_ACCESS) };
    if ok.is_ok() { out.0 as u64 } else { 0 }
}

pub(crate) fn close_thread(handle: u64) {
    if handle != 0 {
        // SAFETY: a handle from `current_thread`, closed once by its registration.
        let _ = unsafe { CloseHandle(HANDLE(handle as *mut core::ffi::c_void)) };
    }
}

fn tsc() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: rdtsc exists on every x86-64 CPU.
        unsafe { core::arch::x86_64::_rdtsc() }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        0
    }
}

fn description(handle: HANDLE) -> Option<String> {
    // SAFETY: the handle has query rights; the returned buffer is freed with LocalFree.
    unsafe {
        let p = GetThreadDescription(handle).ok()?;
        let text = p.to_string().ok();
        let _ = LocalFree(Some(HLOCAL(p.0.cast())));
        text.filter(|s| !s.is_empty())
    }
}

/// The thread's Win32 start address, or 0 (the handle lacks query rights).
fn start_address(handle: HANDLE) -> u64 {
    const THREAD_QUERY_SET_WIN32_START_ADDRESS: THREADINFOCLASS = THREADINFOCLASS(9);
    let mut start = 0u64;
    // SAFETY: fills a pointer-sized value for the thread the handle names.
    let status = unsafe {
        NtQueryInformationThread(
            handle,
            THREAD_QUERY_SET_WIN32_START_ADDRESS,
            (&raw mut start).cast(),
            size_of::<u64>() as u32,
            std::ptr::null_mut(),
        )
    };
    if status.is_ok() { start } else { 0 }
}

/// The host module holding `at`, as `file+0xoffset`.
pub(crate) fn module_at(at: u64) -> Option<String> {
    let mut module = Default::default();
    // SAFETY: looks up the module holding an address without changing its reference count; the
    // name is read into a buffer of the length passed.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            windows::core::PCWSTR(at as *const u16),
            &mut module,
        )
        .ok()?;
        let mut buf = [0u16; 260];
        let n = GetModuleFileNameW(Some(module), &mut buf) as usize;
        let path = String::from_utf16_lossy(&buf[..n]);
        let file = path.rsplit(['\\', '/']).next().unwrap_or(&path).to_owned();
        Some(format!("{file}+{:#x}", at - module.0 as u64))
    }
}

unsafe extern "system" fn thread_callback(_module: *mut c_void, reason: u32, _reserved: *mut c_void) {
    const DLL_PROCESS_ATTACH: u32 = 1;
    const DLL_THREAD_ATTACH: u32 = 2;
    const DLL_THREAD_DETACH: u32 = 3;
    match reason {
        DLL_PROCESS_ATTACH | DLL_THREAD_ATTACH => crate::thread::thread_started(),
        DLL_THREAD_DETACH => crate::thread::thread_ended(),
        _ => {}
    }
}

/// The telemetry's TLS callback: in the executable's TLS directory, so the host's loader calls it
/// on every thread of the process as it starts and ends, whoever started it.
#[used]
#[unsafe(link_section = ".CRT$XLB")]
static ON_THREAD: unsafe extern "system" fn(*mut c_void, u32, *mut c_void) = thread_callback;

/// Keeps [`ON_THREAD`] in the link: the linker keeps an object file only for what is used from it.
fn hook() {
    // SAFETY: reads a static that is always initialised.
    unsafe { std::ptr::from_ref(&ON_THREAD).read_volatile() };
}

fn process_threads() -> Vec<u32> {
    // SAFETY: a thread snapshot is walked with a correctly sized entry and closed after.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) else { return Vec::new() };
        let pid = GetCurrentProcessId();
        let mut out = Vec::new();
        let mut e = THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..Default::default() };
        let mut ok = Thread32First(snap, &mut e).is_ok();
        while ok {
            if e.th32OwnerProcessID == pid {
                out.push(e.th32ThreadID);
            }
            ok = Thread32Next(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
        out
    }
}

fn read_cores() -> Vec<(u64, u64)> {
    let mut buf = vec![ProcessorTimes::default(); 256];
    let mut returned = 0u32;
    // SAFETY: the buffer is as large as the length passed.
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION,
            buf.as_mut_ptr().cast(),
            (buf.len() * size_of::<ProcessorTimes>()) as u32,
            &mut returned,
        )
    };
    if status.is_err() {
        return Vec::new();
    }
    buf.truncate(returned as usize / size_of::<ProcessorTimes>());
    buf.iter().map(|p| (p.idle.max(0) as u64, (p.kernel.max(0) + p.user.max(0)) as u64)).collect()
}

fn read_process() -> ProcessMemory {
    let mut c = PROCESS_MEMORY_COUNTERS_EX { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    // SAFETY: the EX struct starts with the base struct and its size is passed.
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast::<PROCESS_MEMORY_COUNTERS>(), c.cb) }.is_ok();
    if !ok {
        return ProcessMemory::default();
    }
    ProcessMemory { private_bytes: c.PrivateUsage as u64, working_set: c.WorkingSetSize as u64, ..Default::default() }
}

/// Whether an image page with this protection is charged to the process's commit: a writable or
/// copy-on-write page of a DLL's data.
fn private_image(protect: u32) -> bool {
    matches!(protect & 0xff, 0x04 | 0x08 | 0x40 | 0x80)
}

/// The private bytes of the allocations that meet none of the Core's ranges (host DLLs' writable
/// data among them), and the committed bytes of the process heaps outside them.
fn read_host() -> (u64, u64) {
    let spans = crate::ranges::held();
    let mut outside = 0;
    let mut close = |(base, end, private): (u64, u64, u64)| {
        if private > 0 && !spans.meet(base, end) {
            outside += private;
        }
    };
    let (mut at, mut allocation) = (0u64, (0u64, 0u64, 0u64));
    loop {
        // The Core's ranges hold most of the regions (the title's memory, view by view): skip them.
        if let Some(end) = spans.end_of(at) {
            at = end;
            continue;
        }
        let mut m = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: queries this process's own address space into `m`.
        if unsafe { VirtualQuery(Some(at as *const c_void), &mut m, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
            break;
        }
        let end = m.BaseAddress as u64 + m.RegionSize as u64;
        if m.State != MEM_FREE {
            if m.AllocationBase as u64 != allocation.0 {
                close(allocation);
                allocation = (m.AllocationBase as u64, end, 0);
            }
            allocation.1 = end;
            if m.State == MEM_COMMIT && (m.Type == MEM_PRIVATE || (m.Type == MEM_IMAGE && private_image(m.Protect.0))) {
                allocation.2 += m.RegionSize as u64;
            }
        }
        at = end;
    }
    close(allocation);
    let mut handles = vec![HANDLE::default(); 64];
    let count = loop {
        // SAFETY: fills at most `handles.len()` handles and returns how many heaps there are.
        let n = unsafe { GetProcessHeaps(&mut handles) } as usize;
        if n <= handles.len() {
            break n;
        }
        handles.resize(n, HANDLE::default());
    };
    let spans = crate::ranges::held();
    let summaries: Vec<(usize, HANDLE, u64, u64)> = handles[..count]
        .iter()
        .enumerate()
        .filter(|(_, h)| !spans.meet(h.0 as u64, h.0 as u64 + 1))
        .map(|(i, &h)| {
            let mut s = HEAP_SUMMARY { cb: size_of::<HEAP_SUMMARY>() as u32, ..Default::default() };
            // SAFETY: a heap of this process, summarised into `s`.
            if unsafe { HeapSummary(h, 0, &mut s) }.as_bool() { (i, h, s.cbAllocated as u64, s.cbCommitted as u64) } else { (i, h, 0, 0) }
        })
        .collect();
    diag_heaps(&summaries);
    let heaps = summaries.iter().map(|s| s.3).sum();
    (outside, heaps)
}

fn read_system() -> SystemMemory {
    let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: dwLength is set.
    if unsafe { GlobalMemoryStatusEx(&mut m) }.is_err() {
        return SystemMemory::default();
    }
    SystemMemory {
        total: m.ullTotalPhys,
        available: m.ullAvailPhys,
        commit_total: m.ullTotalPageFile - m.ullAvailPageFile,
        commit_limit: m.ullTotalPageFile,
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::Memory::{
        HEAP_FLAGS, HeapAlloc, HeapCreate, HeapDestroy, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };

    use super::*;

    const MB: u64 = 1 << 20;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertStringSidToSidW(sid: *const u16, out: *mut *mut c_void) -> i32;
        fn OpenProcessToken(process: HANDLE, access: u32, token: *mut HANDLE) -> i32;
        fn SetTokenInformation(token: HANDLE, class: i32, info: *const c_void, len: u32) -> i32;
        fn GetLengthSid(sid: *mut c_void) -> u32;
    }

    /// Drops this process to low integrity, as the Core confines itself before a title runs.
    fn lower_to_low_integrity() {
        let low: Vec<u16> = "S-1-16-4096".encode_utf16().chain([0]).collect();
        // SAFETY: the low integrity SID, this process's own token (adjust default) and a
        // TOKEN_MANDATORY_LABEL pointing at the SID, which lives until it's freed.
        unsafe {
            let mut sid = std::ptr::null_mut();
            assert_ne!(ConvertStringSidToSidW(low.as_ptr(), &mut sid), 0);
            let mut token = HANDLE::default();
            assert_ne!(OpenProcessToken(GetCurrentProcess(), 0x0080 | 0x0008, &mut token), 0);
            let label: [usize; 2] = [sid as usize, 0x20];
            assert_ne!(SetTokenInformation(token, 25, label.as_ptr().cast(), 16 + GetLengthSid(sid)), 0);
            let _ = CloseHandle(token);
            let _ = LocalFree(Some(HLOCAL(sid)));
        }
    }

    /// Once the process is confined, opening a thread by its id is refused (and a Toolhelp
    /// snapshot may list none), yet a thread started after is still sampled, busy as it is.
    #[test]
    fn a_confined_process_still_samples_threads_started_after() {
        const CHILD: &str = "XSEMU_TELEMETRY_CONFINED_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "sys::windows::tests::a_confined_process_still_samples_threads_started_after",
                    "--exact",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success(), "the confined child: {status}");
            return;
        }
        lower_to_low_integrity();
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let h = std::thread::spawn(move || {
            tx.send(current_tid()).unwrap();
            let spin = Instant::now();
            while done_rx.try_recv().is_err() {
                std::hint::black_box(spin.elapsed());
            }
        });
        let tid = rx.recv().unwrap();
        // SAFETY: a query-rights open by id, closed if it succeeds.
        let opened = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, tid as u32) };
        eprintln!(
            "confined: opening a thread by id {}; Toolhelp lists {} threads",
            if opened.is_ok() { "works" } else { "is refused" },
            process_threads().len()
        );
        if let Ok(h) = opened {
            // SAFETY: opened just above.
            let _ = unsafe { CloseHandle(h) };
        }
        let mut probe = Probe::new();
        std::thread::sleep(Duration::from_millis(100));
        let raw = probe.sample();
        let seen = raw.threads.iter().find(|t| t.tid == tid).expect("the thread started after confinement is sampled");
        assert!(seen.load > 0.3, "and busy: {}", seen.load);
        assert_ne!(seen.start, 0, "with its start address");
        done_tx.send(()).unwrap();
        h.join().unwrap();
    }

    #[test]
    fn a_thread_nobody_registered_is_read_through_the_handle_taken_as_it_started() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let h = std::thread::spawn(move || {
            tx.send(current_tid()).unwrap();
            let spin = Instant::now();
            while done_rx.try_recv().is_err() {
                std::hint::black_box(spin.elapsed());
            }
        });
        let tid = rx.recv().unwrap();
        let handle = crate::thread::handle_of(tid);
        assert_ne!(handle, 0, "the TLS callback kept a handle to the thread as it started");
        let start = start_address(HANDLE(handle as *mut c_void));
        close_thread(handle);
        let place = crate::thread::place(start);
        assert!(place.contains(".exe+0x"), "std's thread start, in this executable: {place}");
        let mut probe = Probe::new();
        std::thread::sleep(Duration::from_millis(100));
        let raw = probe.sample();
        let seen = raw.threads.iter().find(|t| t.tid == tid).expect("the thread is sampled");
        assert_eq!(seen.start, start);
        assert!(seen.load > 0.3, "a spinning thread is busy: {}", seen.load);
        done_tx.send(()).unwrap();
        h.join().unwrap();
        assert_eq!(crate::thread::handle_of(tid), 0, "its handle is closed once it ends");
    }

    #[test]
    fn host_memory_counts_the_heaps_and_leaves_out_the_cores_ranges() {
        let before = read_host();
        // SAFETY: a growable heap of this test's, with one large block written whole, then destroyed.
        unsafe {
            let heap = HeapCreate(HEAP_FLAGS(0), 0, 0).unwrap();
            let block = HeapAlloc(heap, HEAP_FLAGS(0), 16 * MB as usize);
            assert!(!block.is_null());
            block.cast::<u8>().write_bytes(1, 16 * MB as usize);
            let (outside, heaps) = read_host();
            assert!(heaps >= before.1 + 15 * MB, "a heap's large block is heap memory: {} -> {heaps}", before.1);
            assert!(outside >= before.0 + 15 * MB, "and outside the Core's ranges");
            HeapDestroy(heap).unwrap();
        }
        // SAFETY: private memory of this test's, committed, written, then released.
        unsafe {
            let at = VirtualAlloc(None, 32 * MB as usize, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
            assert!(!at.is_null());
            at.cast::<u8>().write_bytes(1, 32 * MB as usize);
            let unheld = read_host().0;
            let span = crate::ranges::span(at as u64, 32 * MB);
            let held = read_host().0;
            assert!(unheld >= held + 31 * MB, "a held range is the Core's: {unheld} -> {held}");
            drop(span);
            VirtualFree(at, 0, MEM_RELEASE).unwrap();
        }
    }
}

static DIAG_HEAPS_AT: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

fn diag_heaps(summaries: &[(usize, HANDLE, u64, u64)]) {
    use windows::Win32::System::Memory::{HeapLock, HeapUnlock, HeapWalk, PROCESS_HEAP_ENTRY};
    {
        let mut at = DIAG_HEAPS_AT.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        if at.is_some_and(|t| now.duration_since(t).as_secs() < 60) {
            return;
        }
        *at = Some(now);
    }
    const MB: f64 = 1048576.0;
    let d: Vec<i64> = crate::DIAG.iter().map(|a| a.load(std::sync::atomic::Ordering::Relaxed)).collect();
    let mut line = format!(
        "heaps diag: host pipelines compiled {} from cache {}; console resources live {} (buffers {}: <=64 KiB {}, <=1 MiB {}, larger {}, {:.0} MB); heaps open {} ({:.0} MB); core live {:.1} MB;",
        d[0],
        d[1],
        d[2],
        d[5],
        d[6],
        d[7],
        d[8],
        d[9] as f64 / MB,
        d[3],
        d[4] as f64 / MB,
        crate::alloc::heap_bytes() as f64 / MB
    );
    for &(i, _, allocated, committed) in summaries {
        if committed > 16 << 20 {
            line += &format!(" heap {i}: {:.1} MB allocated of {:.1} committed;", allocated as f64 / MB, committed as f64 / MB);
        }
    }
    eprintln!("xsemu-core: {line}");
    let Some(&(i, h, _, _)) = summaries.iter().max_by_key(|s| s.3) else { return };
    let mut buckets = [(0u64, 0u64); 32];
    let mut free = (0u64, 0u64);
    let mut dxbc = (0u64, 0u64);
    let mut copies: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut sizes = std::collections::BTreeMap::new();
    let mut small = std::collections::BTreeMap::new();
    let mut samples: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut small_samples: Vec<(u64, Vec<u8>)> = Vec::new();
    let started = std::time::Instant::now();
    // SAFETY: walks a heap of this process while it is locked.
    unsafe {
        if HeapLock(h).is_err() {
            return;
        }
        let mut e = PROCESS_HEAP_ENTRY::default();
        while HeapWalk(h, &mut e).is_ok() {
            let size = e.cbData as u64;
            if e.wFlags & 0x0004 != 0 {
                let b = (64 - size.max(1).leading_zeros() as usize).min(31);
                buckets[b].0 += 1;
                buckets[b].1 += size;
                if (size == 1048576 || size == 1048600 || size == 2316)
                    && copies.iter().filter(|c: &&(u64, Vec<u8>)| c.0 == size).count() < 24
                    && (buckets[0].0 % 7 == 0)
                {
                    let n = (size as usize).min(4096);
                    copies.push((size, std::slice::from_raw_parts(e.lpData as *const u8, n).to_vec()));
                }
                buckets[0].0 += 1;
                if size >= 4096 {
                    let head = std::slice::from_raw_parts(e.lpData as *const u8, 20);
                    if &head[..4] == b"DXBC" || &head[16..20] == b"DXBC" {
                        dxbc.0 += 1;
                        dxbc.1 += size;
                    }
                }
                if size >= 512 << 10 && size < 2 << 20 {
                    *sizes.entry(size).or_insert(0u64) += 1;
                    if samples.len() < 6 && sizes[&size] % 97 == 1 {
                        samples.push((size, std::slice::from_raw_parts(e.lpData as *const u8, 64).to_vec()));
                    }
                } else if (2048..4096).contains(&size) {
                    *small.entry(size).or_insert(0u64) += 1;
                    if small_samples.len() < 3 && small[&size] % 997 == 1 {
                        small_samples.push((size, std::slice::from_raw_parts(e.lpData as *const u8, 64).to_vec()));
                    }
                }
            } else if e.wFlags == 0 {
                free.0 += 1;
                free.1 += size;
            }
        }
        let _ = HeapUnlock(h);
    }
    let mut line = format!(
        "heaps diag: heap {i} walked in {:.0} ms: free {} blocks {:.1} MB; busy by size:",
        started.elapsed().as_secs_f64() * 1e3,
        free.0,
        free.1 as f64 / MB
    );
    for (b, &(n, bytes)) in buckets.iter().enumerate() {
        if bytes > 4 << 20 {
            line += &format!(" <{}: {} {:.1} MB;", 1u64 << b, n, bytes as f64 / MB);
        }
    }
    eprintln!("xsemu-core: {line}");
    let top = |m: &std::collections::BTreeMap<u64, u64>| {
        let mut v: Vec<(u64, u64)> = m.iter().map(|(&s, &n)| (n, s)).collect();
        v.sort_unstable_by(|a, b| b.cmp(a));
        v.iter().take(8).map(|(n, s)| format!("{s}x{n}")).collect::<Vec<_>>().join(" ")
    };
    eprintln!(
        "xsemu-core: heaps diag: 0.5-2 MB sizes: {}; 2-4 KB sizes: {}; DXBC containers {} ({:.1} MB)",
        top(&sizes),
        top(&small),
        dxbc.0,
        dxbc.1 as f64 / MB
    );
    let show = |v: &[u8]| -> String {
        let hex: String = v.iter().map(|b| format!("{b:02x}")).collect();
        let text: String = v.iter().map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' }).collect();
        format!("{hex} |{text}|")
    };
    let mut cache: std::collections::HashMap<u64, String> = std::collections::HashMap::new();
    for class in [1048576u64, 1048600, 2316] {
        let mut hits: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
        let mut zeros = 0u64;
        let mut total = 0u64;
        for (_, bytes) in copies.iter().filter(|c| c.0 == class) {
            total += bytes.len() as u64;
            zeros += bytes.iter().filter(|&&b| b == 0).count() as u64;
            let mut seen = std::collections::BTreeSet::new();
            for q in bytes.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())) {
                let name = if (0x1_4000_0000..0x1_5000_0000).contains(&q) {
                    "title".to_string()
                } else if (0x7ff0_0000_0000..0x8000_0000_0000).contains(&q) {
                    cache
                        .entry(q >> 16)
                        .or_insert_with(|| {
                            module_at(q).map_or("?".into(), |m| {
                                let f = m.split('+').next().unwrap_or("?").to_string();
                                if f.to_ascii_lowercase().ends_with(".exe") { "exe".to_string() } else { f }
                            })
                        })
                        .clone()
                } else {
                    continue;
                };
                if seen.insert(name.clone()) {
                    *hits.entry(name).or_insert(0) += 1;
                }
            }
        }
        let n = copies.iter().filter(|c| c.0 == class).count();
        let mut v: Vec<(u64, String)> = hits.into_iter().map(|(k, c)| (c, k)).collect();
        v.sort_unstable_by(|a, b| b.cmp(a));
        let list: Vec<String> = v.iter().take(6).map(|(c, k)| format!("{k} in {c}")).collect();
        eprintln!(
            "xsemu-core: heaps diag: {class}-byte blocks sampled {n}, {:.0}% zero bytes in their first 4 KiB, modules pointed at: {}",
            if total > 0 { zeros as f64 * 100.0 / total as f64 } else { 0.0 },
            list.join(", ")
        );
    }
    for (size, bytes) in samples.iter().chain(&small_samples) {
        eprintln!("xsemu-core: heaps diag: sample {size}: {}", show(bytes));
    }
}
