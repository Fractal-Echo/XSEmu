//! Windows samplers.
//!
//! - Per core: `NtQuerySystemInformation` processor performance information (idle and kernel+user
//!   times in 100 ns; kernel time includes idle).
//! - Per thread: every thread of the process from a Toolhelp snapshot, CPU time from
//!   `QueryThreadCycleTime` (TSC ticks), converted with the TSC rate measured over the same
//!   interval. Names from `GetThreadDescription` for threads the registry doesn't know.
//! - Memory: `GetProcessMemoryInfo` (private bytes, working set) and `GlobalMemoryStatusEx`.

use std::collections::HashMap;
use std::time::Instant;

use windows::Wdk::System::SystemInformation::{NtQuerySystemInformation, SYSTEM_INFORMATION_CLASS};
use windows::Win32::Foundation::{CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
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
}

pub(crate) struct Probe {
    cores: Vec<(u64, u64)>,
    threads: HashMap<u32, Tracked>,
    at: Instant,
    tsc: u64,
}

// SAFETY: the thread handles are owned by the probe, used only by the thread that holds it, and
// closed on drop.
unsafe impl Send for Probe {}

impl Probe {
    pub fn new() -> Probe {
        let mut p = Probe { cores: read_cores(), threads: HashMap::new(), at: Instant::now(), tsc: tsc() };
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
                RawThread { tid: u64::from(*tid), os_name: t.name.clone(), load: (delta as f64 / (cycles_per_second * seconds)) as f32 }
            })
            .collect();
        self.cores = cores_now;
        self.at = now;
        self.tsc = tsc_now;
        Raw { cores, threads, process: read_process(), system: read_system() }
    }

    /// Opens threads that appeared since the last sample, closes the ones that ended, and reads
    /// every thread's cycle count.
    fn refresh_threads(&mut self) {
        let alive = process_threads();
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
                    // SAFETY: plain query-rights open of a thread of this process.
                    let Ok(handle) = (unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, tid) }) else { continue };
                    v.insert(Tracked { handle, cycles: 0, name: description(handle) })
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
    ProcessMemory { private_bytes: c.PrivateUsage as u64, working_set: c.WorkingSetSize as u64, sections: 0 }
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
