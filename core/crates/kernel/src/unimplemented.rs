//! What a call nothing implements does, by the setting `kernel.traps`. `stop` (default): the named
//! trap stops the title (`trap.rs`, and the GPU module's slot traps). `log`, a diagnostic: the
//! call is logged by name and counted, and returns its family's honest failure, so one run lists
//! the stops ahead instead of the first one. Nothing pretends to succeed: a console module's call
//! gets `E_NOTIMPL`, the native API's `STATUS_NOT_IMPLEMENTED`, the registry's and the shell's directory calls
//! `ERROR_CALL_NOT_IMPLEMENTED`, a file open an invalid handle, and a Win32 call known to fail with
//! a zero (`FALSE`, `NULL`, a length of 0) gets that, each with `ERROR_CALL_NOT_IMPLEMENTED` as
//! its last error where there is one. A call whose failure isn't known to be safe (the CRT's
//! `_open` would read a 0 as a file descriptor) still stops the title, in log mode too.
//! In log mode a title's own `int3`, the assertion that usually follows such a failure, is logged
//! and stepped over too.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::modules::{Source, source};

/// Whether an unimplemented call stops the title or is logged (setting `kernel.traps`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Stop,
    Log,
}

impl Mode {
    /// The setting's choices, in the order of its options.
    pub const OPTIONS: &[&str] = &["stop", "log"];

    pub fn from_choice(choice: u32) -> Mode {
        if choice == 1 { Mode::Log } else { Mode::Stop }
    }
}

static MODE: AtomicU8 = AtomicU8::new(0);

pub fn mode() -> Mode {
    Mode::from_choice(u32::from(MODE.load(Ordering::Relaxed)))
}

/// Sets what an unimplemented import does, before the title starts. (The GPU module's slot traps
/// are set by the executable, which logs them through [`record`].)
pub fn set_mode(mode: Mode) {
    MODE.store(mode as u8, Ordering::Relaxed);
    #[cfg(windows)]
    {
        crate::trap::set_hook(match mode {
            Mode::Stop => None,
            Mode::Log => Some(log_hook),
        });
        if mode == Mode::Log {
            breakpoints::step_over();
        }
    }
}

pub const E_NOTIMPL: i32 = 0x8000_4001_u32 as i32;
pub const STATUS_NOT_IMPLEMENTED: u32 = 0xC000_0002;
pub const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
const INVALID_HANDLE_VALUE: u64 = u64::MAX;
const INVALID_FILE_ATTRIBUTES: u64 = 0xFFFF_FFFF;

/// The failure an unimplemented call returns in log mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// An `HRESULT`: the console's modules and the game runtime.
    Hresult(i32),
    /// An `NTSTATUS`: the native API (`Nt`, `Zw`, `Ldr`, `Rtl`).
    Ntstatus(u32),
    /// A Win32 error code as the return value: the registry.
    Code(u32),
    /// A file or search handle: `INVALID_HANDLE_VALUE`.
    InvalidHandle,
    /// File attributes: `INVALID_FILE_ATTRIBUTES`.
    InvalidAttributes,
    /// `FALSE` or `NULL`.
    Zero,
}

impl Failure {
    /// What goes back in RAX.
    pub fn value(self) -> u64 {
        match self {
            Failure::Hresult(hr) => hr as u32 as u64,
            Failure::Ntstatus(s) | Failure::Code(s) => u64::from(s),
            Failure::InvalidHandle => INVALID_HANDLE_VALUE,
            Failure::InvalidAttributes => INVALID_FILE_ATTRIBUTES,
            Failure::Zero => 0,
        }
    }

    /// The thread's last error to set with it.
    pub fn last_error(self) -> Option<u32> {
        match self {
            Failure::Hresult(_) | Failure::Ntstatus(_) | Failure::Code(_) => None,
            Failure::InvalidHandle | Failure::InvalidAttributes | Failure::Zero => Some(ERROR_CALL_NOT_IMPLEMENTED),
        }
    }

    fn describe(self) -> String {
        match self {
            Failure::Hresult(hr) => format!("{:#010x}", hr as u32),
            Failure::Ntstatus(s) => format!("NTSTATUS {s:#010x}"),
            Failure::Code(c) => format!("error {c}"),
            Failure::InvalidHandle => "INVALID_HANDLE_VALUE".into(),
            Failure::InvalidAttributes => "INVALID_FILE_ATTRIBUTES".into(),
            Failure::Zero => "0".into(),
        }
    }
}

/// Win32 functions (without their `A`/`W` suffix) whose failure is a zero: `FALSE`, a `NULL`
/// handle or instance, or a length of 0.
const FAIL_ZERO: &[&str] = &[
    "CreateProcess",
    "CreateProcessAsUser",
    "CreateProcessWithLogon",
    "CreateProcessWithToken",
    "CreateRemoteThread",
    "CreateRemoteThreadEx",
    "WriteProcessMemory",
    "DebugActiveProcess",
    "ShellExecute",
    "ShellExecuteEx",
    "WinExec",
    "LoadModule",
    "DeleteFile",
    "DeleteFileTransacted",
    "CreateDirectory",
    "CreateDirectoryEx",
    "CreateDirectoryTransacted",
    "RemoveDirectory",
    "RemoveDirectoryTransacted",
    "SetFileAttributes",
    "SetFileAttributesTransacted",
    "GetFileAttributesEx",
    "MoveFile",
    "MoveFileEx",
    "MoveFileWithProgress",
    "MoveFileTransacted",
    "CopyFile",
    "CopyFileEx",
    "CopyFileTransacted",
    "ReplaceFile",
    "CreateHardLink",
    "CreateHardLinkTransacted",
    "CreateSymbolicLink",
    "CreateSymbolicLinkTransacted",
    "GetTempFileName",
    "GetTempPath",
    "GetTempPath2",
    "GetDiskFreeSpace",
    "GetDiskFreeSpaceEx",
    "GetFileSecurity",
    "SetFileSecurity",
    "SetFileShortName",
    "GetLongPathName",
    "GetLongPathNameTransacted",
    "GetShortPathName",
    "GetVolumeInformation",
    "SetVolumeLabel",
    "SetVolumeMountPoint",
    "DeleteVolumeMountPoint",
    "DefineDosDevice",
    "EncryptFile",
    "DecryptFile",
    "GetBinaryType",
    "RtlFindExportedRoutineByName",
];

/// Win32 functions that return an `HRESULT`.
const FAIL_HRESULT: &[&str] = &["CopyFile2"];

/// The family failure for the import `module!function`, or `None` when no failure is known to be
/// safe for it (the call then stops the title, in log mode too).
pub fn failure(name: &str) -> Option<Failure> {
    let (module, function) = name.split_once('!').unwrap_or(("", name));
    let m = module.to_ascii_lowercase();
    if source(module, false) == Source::Console || m.starts_with("xgameruntime") || m.starts_with("api-ms-win-gaming") {
        return Some(Failure::Hresult(E_NOTIMPL));
    }
    let base = function.strip_suffix('W').or_else(|| function.strip_suffix('A')).unwrap_or(function);
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| function.starts_with(p));
    Some(if starts(&["Nt", "Zw", "Ldr"]) || base == "RtlCreateUserProcess" || base == "RtlCreateUserProcessEx" {
        Failure::Ntstatus(STATUS_NOT_IMPLEMENTED)
    } else if starts(&["Reg", "SHReg", "SHSetValue", "SHDelete", "SHCopyKey"])
        || base == "SHCreateDirectory"
        || base == "SHCreateDirectoryEx"
    {
        Failure::Code(ERROR_CALL_NOT_IMPLEMENTED)
    } else if starts(&["CreateFile", "FindFirst", "ReOpenFile", "OpenFileById"]) {
        Failure::InvalidHandle
    } else if base == "GetFileAttributes" || base == "GetFileAttributesTransacted" {
        Failure::InvalidAttributes
    } else if FAIL_HRESULT.contains(&function) {
        Failure::Hresult(E_NOTIMPL)
    } else if FAIL_ZERO.contains(&base) || FAIL_ZERO.contains(&function) {
        Failure::Zero
    } else {
        return None;
    })
}

/// Every call logged so far.
static LOGGED: Mutex<Log> = Mutex::new(Log { calls: Vec::new(), last: None });

/// Calls in the order each was first made, with their counts, and where the latest is.
struct Log {
    calls: Vec<(String, u64)>,
    last: Option<usize>,
}

impl Log {
    /// Counts a call to `name`; its count so far.
    fn add(&mut self, name: &str) -> u64 {
        let at = match self.calls.iter().position(|(n, _)| n == name) {
            Some(at) => at,
            None => {
                self.calls.push((name.to_owned(), 0));
                self.calls.len() - 1
            }
        };
        self.calls[at].1 += 1;
        self.last = Some(at);
        self.calls[at].1
    }

    fn last(&self) -> Option<(String, u64)> {
        self.last.and_then(|at| self.calls.get(at).cloned())
    }
}

/// Counts a call to `name` that returned `failure`, logging its first call and each power of ten.
pub fn record(name: &str, failure: Failure) {
    count(name, || format!("title called {name}, which the Core doesn't implement; it got {}", failure.describe()));
}

/// Counts `name`, logging `first` on its first time and the count at each power of ten.
fn count(name: &str, first: impl FnOnce() -> String) {
    let n = LOGGED.lock().unwrap_or_else(|e| e.into_inner()).add(name);
    if n == 1 {
        eprintln!("xsemu-core: trap log: {}", first());
    } else if is_power_of_ten(n) {
        eprintln!("xsemu-core: trap log: {name} x{n}");
    }
}

fn is_power_of_ten(mut n: u64) -> bool {
    while n >= 10 && n.is_multiple_of(10) {
        n /= 10;
    }
    n == 1
}

/// The calls logged so far, in first-call order, with their counts.
pub fn logged() -> Vec<(String, u64)> {
    LOGGED.lock().unwrap_or_else(|e| e.into_inner()).calls.clone()
}

/// The call logged latest, with its count.
pub fn last() -> Option<(String, u64)> {
    LOGGED.lock().unwrap_or_else(|e| e.into_inner()).last()
}

#[cfg(windows)]
fn log_hook(_id: u32, name: &str) -> u64 {
    let Some(f) = failure(name) else {
        panic!("title called {name}, which the Core doesn't implement (no safe failure is known for it, so log mode stops too)");
    };
    record(name, f);
    if let Some(e) = f.last_error() {
        // SAFETY: sets this thread's last-error value.
        unsafe { windows::Win32::Foundation::SetLastError(windows::Win32::Foundation::WIN32_ERROR(e)) };
    }
    f.value()
}

/// In log mode, a title's own `int3` (an assertion that fails once a call got its failure) is
/// logged with its address and stepped over, so the run goes on to the calls after it. Only
/// breakpoints in title code: an address no module of the host's loader holds (the Core maps the
/// title's images itself), at an `int3` byte.
#[cfg(windows)]
mod breakpoints {
    use std::sync::Once;

    use windows::Win32::Foundation::{EXCEPTION_BREAKPOINT, HMODULE};
    use windows::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_POINTERS};
    use windows::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleHandleExW,
    };
    use windows::core::PCWSTR;

    use super::count;

    const CONTINUE_EXECUTION: i32 = -1;
    const CONTINUE_SEARCH: i32 = 0;

    pub fn step_over() {
        static ADDED: Once = Once::new();
        // SAFETY: the handler has the signature Windows calls and lives for the process.
        ADDED.call_once(|| unsafe {
            AddVectoredExceptionHandler(1, Some(on_exception));
        });
    }

    fn in_host_module(address: u64) -> bool {
        let mut module = HMODULE::default();
        let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
        // SAFETY: looks up which loaded module, if any, holds an address.
        unsafe { GetModuleHandleExW(flags, PCWSTR(address as *const u16), &mut module) }.is_ok()
    }

    unsafe extern "system" fn on_exception(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: Windows passes a valid record and context for the duration of the call.
        let Some((record_, context)) =
            (unsafe { info.as_ref().and_then(|i| Some((i.ExceptionRecord.as_ref()?, i.ContextRecord.as_mut()?))) })
        else {
            return CONTINUE_SEARCH;
        };
        let at = record_.ExceptionAddress as u64;
        // SAFETY: a breakpoint's address is code that just ran, so it is readable.
        if record_.ExceptionCode != EXCEPTION_BREAKPOINT || in_host_module(at) || unsafe { *(at as *const u8) } != 0xCC {
            return CONTINUE_SEARCH;
        }
        let name = format!("title breakpoint at {at:#x}");
        count(&name, || format!("{name}, stepped over"));
        context.Rip = at + 1;
        CONTINUE_EXECUTION
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_family_gets_its_own_honest_failure() {
        assert_eq!(failure("xapu.dll!XApuConnect"), Some(Failure::Hresult(E_NOTIMPL)));
        assert_eq!(failure("d3d12_xs.dll!D3D12SerializeVersionedRootSignature"), Some(Failure::Hresult(E_NOTIMPL)));
        assert_eq!(failure("ntdll.dll!NtCreateFile"), Some(Failure::Ntstatus(STATUS_NOT_IMPLEMENTED)));
        assert_eq!(failure("advapi32.dll!RegCreateKeyExW"), Some(Failure::Code(ERROR_CALL_NOT_IMPLEMENTED)));
        assert_eq!(failure("kernel32.dll!CreateFileTransactedW"), Some(Failure::InvalidHandle));
        assert_eq!(failure("kernel32.dll!GetFileAttributesW"), Some(Failure::InvalidAttributes));
        assert_eq!(failure("kernel32.dll!GetFileAttributesExW"), Some(Failure::Zero));
        assert_eq!(failure("kernel32.dll!CreateProcessW"), Some(Failure::Zero));
        assert_eq!(failure("kernel32.dll!CopyFile2"), Some(Failure::Hresult(E_NOTIMPL)), "an HRESULT, so 0 would be S_OK");
        assert_eq!(
            failure("shell32.dll!SHCreateDirectoryExW"),
            Some(Failure::Code(ERROR_CALL_NOT_IMPLEMENTED)),
            "a Win32 error code, not an HRESULT"
        );
        assert_eq!(failure("ucrtbase.dll!_open"), None, "0 is a file descriptor: no safe failure, it stops");
        assert_eq!(failure("ntdll.dll!RtlCopyMemory"), None);
        assert_eq!(Failure::Zero.last_error(), Some(ERROR_CALL_NOT_IMPLEMENTED));
        assert_eq!(Failure::Hresult(E_NOTIMPL).value(), 0x8000_4001);
        assert_eq!(Failure::InvalidHandle.value(), u64::MAX);
    }

    #[test]
    fn calls_are_counted_in_first_call_order() {
        record("test-a.dll!One", Failure::Zero);
        record("test-b.dll!Two", Failure::Zero);
        record("test-a.dll!One", Failure::Zero);
        let logged: Vec<_> = logged().into_iter().filter(|(n, _)| n.starts_with("test-")).collect();
        assert_eq!(logged, [("test-a.dll!One".to_owned(), 2), ("test-b.dll!Two".to_owned(), 1)]);
        assert!(is_power_of_ten(1) && is_power_of_ten(10) && is_power_of_ten(1000));
        assert!(!is_power_of_ten(20) && !is_power_of_ten(11));
    }

    #[test]
    fn the_latest_call_is_the_latest_made_not_the_latest_new_one() {
        let mut log = Log { calls: Vec::new(), last: None };
        assert_eq!(log.last(), None);
        assert_eq!((log.add("a!One"), log.add("b!Two"), log.add("a!One")), (1, 1, 2));
        assert_eq!(log.last(), Some(("a!One".to_owned(), 2)));
        assert_eq!(log.calls, [("a!One".to_owned(), 2), ("b!Two".to_owned(), 1)]);
    }

    #[test]
    fn the_setting_stops_by_default() {
        assert_eq!(Mode::from_choice(0), Mode::Stop);
        assert_eq!(Mode::from_choice(1), Mode::Log);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use windows::Win32::Foundation::GetLastError;
    use xsemu_memory::{Protect, Region};
    use xsemu_telemetry::Owner;

    use super::*;

    #[test]
    #[should_panic(expected = "log mode stops too")]
    fn a_call_with_no_safe_failure_stops_in_log_mode() {
        log_hook(0, "ucrtbase.dll!_open");
    }

    #[test]
    fn a_logged_call_returns_its_family_failure_and_last_error() {
        assert_eq!(log_hook(0, "xapu.dll!XApuTestCall"), 0x8000_4001);
        assert_eq!(log_hook(0, "kernel32.dll!CreateProcessWithTokenW"), 0);
        // SAFETY: reads this thread's last error.
        assert_eq!(unsafe { GetLastError() }.0, ERROR_CALL_NOT_IMPLEMENTED);
        assert!(logged().iter().any(|(n, c)| n == "xapu.dll!XApuTestCall" && *c == 1));
    }

    #[test]
    fn a_title_breakpoint_is_stepped_over() {
        breakpoints::step_over();
        let mut code = Region::reserve(None, 0x1_0000, Owner::TitleImage).unwrap();
        code.commit(0, 0x1000, Protect::ReadWrite).unwrap();
        // SAFETY: committed and writable; `int3`, `mov eax, 7`, `ret`.
        unsafe { code.bytes_mut()[..7].copy_from_slice(&[0xCC, 0xB8, 7, 0, 0, 0, 0xC3]) };
        code.protect(0, 0x1000, Protect::ExecuteRead).unwrap();
        // SAFETY: the code just written, which returns normally once its breakpoint is stepped over.
        let f: extern "system" fn() -> u32 = unsafe { std::mem::transmute(code.base() as usize) };
        assert_eq!(f(), 7);
        let at = format!("title breakpoint at {:#x}", code.base());
        assert!(logged().iter().any(|(n, _)| *n == at));
    }
}
