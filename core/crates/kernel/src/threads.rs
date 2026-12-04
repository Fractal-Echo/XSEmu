//! The title's threads on the host's processors: `CreateThread` and the affinity calls, answered
//! in the title's terms ([`Cpus`], docs/core/ARCHITECTURE.md, section 3.1).
//!
//! A thread the title creates starts on all of the title's processors (as on the console, where a
//! title thread never runs on the system's core), is registered with telemetry as a title thread,
//! and then runs the title's start routine. Masks and processor numbers go both ways: the title
//! passes and reads its own (7 or 14 processors), and the host sees the processors they map to.
//! Where several title processors share a host core (a PC with fewer cores than the title has),
//! the host's mask can't tell them apart, so the kernel keeps each thread's title mask and ideal
//! processor as the title set them, by thread id; a thread id Windows hands out again starts over.
//! Priorities pass through to the host unchanged.

use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{GetLastError, HANDLE, SetLastError, WIN32_ERROR};
use windows::Win32::System::Kernel::PROCESSOR_NUMBER;
use windows::Win32::System::SystemInformation::{
    GROUP_AFFINITY, GetLogicalProcessorInformationEx, PROCESSOR_RELATIONSHIP, RelationProcessorCore,
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};
use windows::Win32::System::Threading::{
    CreateThread, GetCurrentProcess, GetCurrentProcessorNumberEx, GetCurrentThread, GetProcessAffinityMask, GetProcessId,
    GetThreadGroupAffinity, GetThreadId, GetThreadIdealProcessorEx, ResumeThread, SetThreadGroupAffinity, SetThreadIdealProcessorEx,
    THREAD_CREATE_SUSPENDED, THREAD_CREATION_FLAGS, TerminateThread,
};
use xsemu_telemetry::thread::{Role, register_current_running};

use crate::Export;
use crate::cpus::{Cpus, HostCore};

const ERROR_INVALID_PARAMETER: u32 = 87;
/// `SetThreadIdealProcessor`'s "only tell me the current one".
const MAXIMUM_PROCESSORS: u32 = 64;

/// The families and names these functions take over.
pub fn exports() -> Vec<Export> {
    let functions: [(&'static str, u64); 7] = [
        ("CreateThread", create_thread as *const () as u64),
        ("SetThreadAffinityMask", set_thread_affinity_mask as *const () as u64),
        ("GetThreadGroupAffinity", get_thread_group_affinity as *const () as u64),
        ("SetThreadGroupAffinity", set_thread_group_affinity as *const () as u64),
        ("GetProcessAffinityMask", get_process_affinity_mask as *const () as u64),
        ("SetThreadIdealProcessor", set_thread_ideal_processor as *const () as u64),
        ("GetCurrentProcessorNumber", get_current_processor_number as *const () as u64),
    ];
    let families = [
        "api-ms-win-core-processthreads",
        "api-ms-win-core-processtopology",
        "api-ms-win-core-processtopology-obsolete",
        "kernel32",
        "kernelbase",
    ];
    families.iter().flat_map(|&family| functions.iter().map(move |&(name, address)| Export { family, name, address })).collect()
}

/// The title's processors on this PC, planned once from the host's cores.
pub fn cpus() -> &'static Cpus {
    static CPUS: OnceLock<Cpus> = OnceLock::new();
    CPUS.get_or_init(|| Cpus::plan(&host_cores(), false))
}

/// The host's physical cores, as Windows reports them.
fn host_cores() -> Vec<HostCore> {
    let mut len = 0u32;
    // SAFETY: asks for the size the core records need.
    let _ = unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, None, &mut len) };
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    let records = buf.as_mut_ptr().cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>();
    // SAFETY: the buffer holds `len` bytes, 8-aligned.
    if unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, Some(records), &mut len) }.is_err() {
        return Vec::new();
    }
    // Each record is a header (its relationship and size, 8 bytes) and, for a core, a
    // PROCESSOR_RELATIONSHIP with one group: shorter than the union-sized struct.
    const HEADER: usize = 8;
    let bytes = buf.as_ptr().cast::<u8>();
    let mut cores = Vec::new();
    let mut at = 0usize;
    while at + HEADER + size_of::<PROCESSOR_RELATIONSHIP>() <= len as usize {
        // SAFETY: the record's header and processor payload lie inside the `len` bytes Windows
        // wrote; both are read unaligned.
        let (size, core) = unsafe {
            let size = bytes.add(at + 4).cast::<u32>().read_unaligned() as usize;
            (size, bytes.add(at + HEADER).cast::<PROCESSOR_RELATIONSHIP>().read_unaligned())
        };
        if size < HEADER || at + size > len as usize {
            break;
        }
        let mask = core.GroupMask[0];
        let logical = (0..64u8).filter(|b| mask.Mask & (1usize << b) != 0).collect();
        cores.push(HostCore { group: mask.Group, logical, efficiency: core.EfficiencyClass });
        at += size;
    }
    cores
}

/// A title thread's affinity and ideal processor, in the title's terms, as the title set them.
#[derive(Clone, Copy)]
struct Pinned {
    thread: u32,
    mask: u64,
    ideal: Option<u32>,
}

static PINNED: Mutex<Vec<Pinned>> = Mutex::new(Vec::new());

/// Changes what is kept for `thread`, starting from all title processors if nothing is.
fn pin(thread: u32, change: impl FnOnce(&mut Pinned)) {
    let mut all = PINNED.lock().unwrap_or_else(|e| e.into_inner());
    let at = all.iter().position(|p| p.thread == thread).unwrap_or_else(|| {
        all.push(Pinned { thread, mask: cpus().title_mask(), ideal: None });
        all.len() - 1
    });
    change(&mut all[at]);
}

fn kept(thread: u32) -> Option<Pinned> {
    PINNED.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|p| p.thread == thread).copied()
}

fn thread_id(thread: isize) -> Option<u32> {
    // SAFETY: the id of the thread the title named; 0 for a handle that isn't one.
    Some(unsafe { GetThreadId(handle(thread)) }).filter(|&id| id != 0)
}

fn fail<T>(value: T) -> T {
    // SAFETY: sets this thread's last-error value.
    unsafe { SetLastError(WIN32_ERROR(ERROR_INVALID_PARAMETER)) };
    value
}

fn handle(h: isize) -> HANDLE {
    HANDLE(h as *mut c_void)
}

type StartRoutine = unsafe extern "system" fn(*mut c_void) -> u32;

/// What a new title thread runs: the title's routine and its parameter.
struct Start {
    routine: StartRoutine,
    parameter: usize,
}

unsafe extern "system" fn title_thread(start: *mut c_void) -> u32 {
    // SAFETY: `create_thread` passes a boxed `Start` and gives up its ownership.
    let start = unsafe { Box::from_raw(start.cast::<Start>()) };
    let _registration = register_current_running("title", Role::Title, start.routine as usize as u64);
    if let Some(title) = crate::title::get() {
        title.thread_started();
    }
    // SAFETY: the title's own start routine, called as it asked, with its parameter.
    unsafe { (start.routine)(start.parameter as *mut c_void) }
}

/// `CreateThread`: the title's thread starts on the title's processors, registered as a title
/// thread; the rest (stack size, security, suspended start, thread id) is the host's.
pub(crate) unsafe extern "system" fn create_thread(
    attributes: *const c_void,
    stack: usize,
    routine: Option<StartRoutine>,
    parameter: *mut c_void,
    flags: u32,
    id: *mut u32,
) -> isize {
    let Some(routine) = routine else { return fail(0) };
    let start = Box::into_raw(Box::new(Start { routine, parameter: parameter as usize }));
    // SAFETY: the host's CreateThread with the title's arguments; the thread starts suspended, so
    // its affinity is set before any of its code runs.
    let created = unsafe {
        CreateThread(
            (!attributes.is_null()).then_some(attributes.cast()),
            stack,
            Some(title_thread),
            Some(start.cast_const().cast()),
            THREAD_CREATION_FLAGS(flags) | THREAD_CREATE_SUSPENDED,
            (!id.is_null()).then_some(id),
        )
    };
    let Ok(thread) = created else {
        // SAFETY: the thread wasn't created, so the box is still ours.
        drop(unsafe { Box::from_raw(start) });
        return 0;
    };
    let cpus = cpus();
    let all = GROUP_AFFINITY {
        Mask: cpus.to_host(cpus.title_mask()).unwrap_or(usize::MAX as u64) as usize,
        Group: cpus.group(),
        Reserved: [0; 3],
    };
    // SAFETY: the new thread's handle; a failure leaves it on the host's default processors.
    let _ = unsafe { SetThreadGroupAffinity(thread, &all, None) };
    if let Some(new) = thread_id(thread.0 as isize) {
        pin(new, |p| *p = Pinned { thread: new, mask: cpus.title_mask(), ideal: None });
    }
    // SAFETY: as above; it runs unless the title asked for it suspended.
    if flags & THREAD_CREATE_SUSPENDED.0 == 0 && unsafe { ResumeThread(thread) } == u32::MAX {
        // SAFETY: the thread never ran, so ending it leaves nothing of the title's behind.
        let error = unsafe { GetLastError() };
        let _ = unsafe { TerminateThread(thread, 1) };
        // SAFETY: restores the error ResumeThread reported.
        unsafe { SetLastError(error) };
        return 0;
    }
    thread.0 as isize
}

/// The thread's affinity in the title's terms: as the title set it, else from the host's (a group
/// other than the title's counts as all of it).
fn title_affinity(thread: isize) -> Option<u64> {
    if let Some(p) = kept(thread_id(thread)?) {
        return Some(p.mask);
    }
    let mut host = GROUP_AFFINITY::default();
    // SAFETY: fills `host` for the thread the title named.
    if !unsafe { GetThreadGroupAffinity(handle(thread), &mut host) }.as_bool() {
        return None;
    }
    let cpus = cpus();
    Some(if host.Group == cpus.group() { cpus.to_title(host.Mask as u64) } else { cpus.title_mask() })
}

fn set_title_affinity(thread: isize, mask: u64) -> bool {
    let cpus = cpus();
    let Some(host) = cpus.to_host(mask) else { return fail(false) };
    let affinity = GROUP_AFFINITY { Mask: host as usize, Group: cpus.group(), Reserved: [0; 3] };
    // SAFETY: the thread the title named, on host processors that exist.
    let set = unsafe { SetThreadGroupAffinity(handle(thread), &affinity, None) }.as_bool();
    if let (true, Some(id)) = (set, thread_id(thread)) {
        pin(id, |p| p.mask = mask);
    }
    set
}

/// `SetThreadAffinityMask`: the previous mask, or 0 on failure.
extern "system" fn set_thread_affinity_mask(thread: isize, mask: usize) -> usize {
    let Some(previous) = title_affinity(thread) else { return 0 };
    if set_title_affinity(thread, mask as u64) { previous as usize } else { 0 }
}

extern "system" fn get_thread_group_affinity(thread: isize, out: *mut GROUP_AFFINITY) -> i32 {
    let Some(mask) = title_affinity(thread) else { return 0 };
    if out.is_null() {
        return fail(0);
    }
    // SAFETY: the title's out-parameter.
    unsafe { out.write(GROUP_AFFINITY { Mask: mask as usize, Group: 0, Reserved: [0; 3] }) };
    1
}

/// `SetThreadGroupAffinity`: the title has one group, 0.
extern "system" fn set_thread_group_affinity(thread: isize, affinity: *const GROUP_AFFINITY, previous: *mut GROUP_AFFINITY) -> i32 {
    if affinity.is_null() {
        return fail(0);
    }
    // SAFETY: the title's in-parameter.
    let asked = unsafe { affinity.read() };
    if asked.Group != 0 {
        return fail(0);
    }
    let Some(before) = title_affinity(thread) else { return 0 };
    if !set_title_affinity(thread, asked.Mask as u64) {
        return 0;
    }
    if !previous.is_null() {
        // SAFETY: the title's out-parameter.
        unsafe { previous.write(GROUP_AFFINITY { Mask: before as usize, Group: 0, Reserved: [0; 3] }) };
    }
    1
}

/// `GetProcessAffinityMask`: this process, and the system, are the title's processors.
extern "system" fn get_process_affinity_mask(process: isize, mine: *mut usize, system: *mut usize) -> i32 {
    // SAFETY: compares process ids; the current-process pseudo handle is always valid.
    let ours = unsafe { GetProcessId(handle(process)) == GetProcessId(GetCurrentProcess()) };
    if !ours {
        // SAFETY: the host's answer for another process, into the title's out-parameters.
        return unsafe { GetProcessAffinityMask(handle(process), mine, system) }.map_or(0, |_| 1);
    }
    if mine.is_null() || system.is_null() {
        return fail(0);
    }
    let all = cpus().title_mask() as usize;
    // SAFETY: the title's out-parameters.
    unsafe {
        mine.write(all);
        system.write(all);
    }
    1
}

/// `SetThreadIdealProcessor`: the previous ideal processor, or `(DWORD)-1` on failure;
/// `MAXIMUM_PROCESSORS` only asks.
extern "system" fn set_thread_ideal_processor(thread: isize, ideal: u32) -> u32 {
    let cpus = cpus();
    let Some(id) = thread_id(thread) else { return u32::MAX };
    let before = kept(id).and_then(|p| p.ideal).unwrap_or_else(|| {
        let mut host = PROCESSOR_NUMBER::default();
        // SAFETY: fills `host` for the thread the title named.
        let known = unsafe { GetThreadIdealProcessorEx(handle(thread), &mut host) }.is_ok() && host.Group == cpus.group();
        if known { cpus.title_number(host.Number, cpus.title_mask()) } else { 0 }
    });
    if ideal == MAXIMUM_PROCESSORS {
        return before;
    }
    let Some(host) = (ideal < 64).then(|| cpus.to_host(1 << ideal)).flatten() else { return fail(u32::MAX) };
    let number = PROCESSOR_NUMBER { Group: cpus.group(), Number: host.trailing_zeros() as u8, Reserved: 0 };
    // SAFETY: the thread the title named, a host processor that exists. The host takes it as a
    // hint only, so a refusal changes nothing the title can see.
    let _ = unsafe { SetThreadIdealProcessorEx(handle(thread), &number, None) };
    pin(id, |p| p.ideal = Some(ideal));
    before
}

/// `GetCurrentProcessorNumber`: the title processor the calling thread runs on.
extern "system" fn get_current_processor_number() -> u32 {
    let cpus = cpus();
    // SAFETY: reads the calling thread's processor.
    let now = unsafe { GetCurrentProcessorNumberEx() };
    // SAFETY: the calling thread's pseudo handle.
    let me = unsafe { GetCurrentThread() }.0 as isize;
    let within = title_affinity(me).unwrap_or(cpus.title_mask());
    if now.Group == cpus.group() { cpus.title_number(now.Number, within) } else { cpus.count() as u32 - 1 }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        ALL_PROCESSOR_GROUPS, GetActiveProcessorCount, GetCurrentThreadId, GetExitCodeThread, INFINITE, WaitForSingleObject,
    };

    use super::*;

    unsafe extern "system" fn report(parameter: *mut c_void) -> u32 {
        let me = unsafe { GetCurrentThread() }.0 as isize;
        let affinity = title_affinity(me).unwrap() as u32;
        let tid = u64::from(unsafe { GetCurrentThreadId() });
        let named = xsemu_telemetry::thread::registered().iter().any(|n| n.tid == tid && n.name == "title");
        let on_title = (get_current_processor_number() as usize) < cpus().count();
        assert_eq!(set_thread_affinity_mask(me, 0b10), affinity as usize, "the previous mask, in title bits");
        let pinned = title_affinity(me).unwrap() as u32;
        (parameter as u32) << 24 | u32::from(on_title) << 21 | u32::from(named) << 20 | pinned << 10 | affinity
    }

    #[test]
    fn a_title_thread_runs_on_the_title_processors_and_pins_in_title_bits() {
        let logical: usize = host_cores().iter().map(|c| c.logical.len()).sum();
        // SAFETY: a plain query.
        assert_eq!(logical, unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) } as usize, "every core, the last one too");
        let mut id = 0u32;
        // SAFETY: a start routine of the right shape, created suspended and resumed below.
        let thread = unsafe { create_thread(std::ptr::null(), 0, Some(report), 3 as *mut c_void, THREAD_CREATE_SUSPENDED.0, &mut id) };
        assert_ne!(thread, 0);
        assert_ne!(id, 0);
        // SAFETY: the handle create_thread returned, waited on and closed once.
        unsafe {
            assert_eq!(ResumeThread(handle(thread)), 1, "it was suspended as asked");
            assert_eq!(WaitForSingleObject(handle(thread), INFINITE), WAIT_OBJECT_0);
            let mut code = 0;
            GetExitCodeThread(handle(thread), &mut code).unwrap();
            let all = cpus().title_mask() as u32;
            assert_eq!(code, 3 << 24 | 0b11 << 20 | 0b10 << 10 | all, "parameter, processor, name, pinned mask, starting mask: {code:#x}");
            CloseHandle(handle(thread)).unwrap();
        }
    }

    #[test]
    fn masks_the_title_doesnt_have_are_refused() {
        // SAFETY: the calling thread's pseudo handle.
        let me = unsafe { GetCurrentThread() }.0 as isize;
        let before = title_affinity(me).unwrap();
        assert_eq!(set_thread_affinity_mask(me, 1 << 20), 0);
        let bad = GROUP_AFFINITY { Mask: 1, Group: 1, Reserved: [0; 3] };
        assert_eq!(set_thread_group_affinity(me, &bad, std::ptr::null_mut()), 0, "the title has group 0 only");
        assert_eq!(title_affinity(me), Some(before));
        let (mut mine, mut system) = (0, 0);
        assert_eq!(get_process_affinity_mask(-1, &mut mine, &mut system), 1);
        assert_eq!((mine, system), (0x7f, 0x7f));
        assert_eq!(set_thread_ideal_processor(me, 7), u32::MAX);
        assert!(set_thread_ideal_processor(me, MAXIMUM_PROCESSORS) < 7);
        set_thread_ideal_processor(me, 4);
        assert_eq!(set_thread_ideal_processor(me, 6), 4, "the previous ideal processor, in title numbers");
        assert_eq!(set_thread_ideal_processor(me, MAXIMUM_PROCESSORS), 6);
    }
}
