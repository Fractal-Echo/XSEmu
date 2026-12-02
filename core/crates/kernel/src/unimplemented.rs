//! What a call nothing implements does, by the setting `kernel.traps`. `stop` (default): the named
//! trap stops the title (`trap.rs`, and the GPU module's slot traps). `log`, a diagnostic: the
//! call is logged by name and counted, and returns its family's honest failure, so one run lists
//! the stops ahead instead of the first one. Nothing pretends to succeed: a console module's call
//! gets `E_NOTIMPL`, the native API's `STATUS_NOT_IMPLEMENTED`, the registry's
//! `ERROR_CALL_NOT_IMPLEMENTED`, a file open an invalid handle, and any other Win32 call a zero
//! (`FALSE`, `NULL`), each with `ERROR_CALL_NOT_IMPLEMENTED` as its last error where there is one.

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
    crate::trap::set_hook(match mode {
        Mode::Stop => None,
        Mode::Log => Some(log_hook),
    });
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

/// The family failure for the import `module!function`.
pub fn failure(name: &str) -> Failure {
    let (module, function) = name.split_once('!').unwrap_or(("", name));
    let m = module.to_ascii_lowercase();
    if source(module, false) == Source::Console || m.starts_with("xgameruntime") || m.starts_with("api-ms-win-gaming") {
        return Failure::Hresult(E_NOTIMPL);
    }
    let base = function.strip_suffix('W').or_else(|| function.strip_suffix('A')).unwrap_or(function);
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| function.starts_with(p));
    if starts(&["Nt", "Zw", "Ldr", "Rtl"]) {
        Failure::Ntstatus(STATUS_NOT_IMPLEMENTED)
    } else if starts(&["Reg", "SHReg", "SHSetValue", "SHDelete", "SHCopyKey"]) {
        Failure::Code(ERROR_CALL_NOT_IMPLEMENTED)
    } else if starts(&["CreateFile", "FindFirst", "ReOpenFile", "OpenFileById"]) {
        Failure::InvalidHandle
    } else if base == "GetFileAttributes" || base == "GetFileAttributesTransacted" {
        Failure::InvalidAttributes
    } else {
        Failure::Zero
    }
}

/// Every call logged so far, in the order each was first made, with its count.
static LOGGED: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

/// Counts a call to `name` that returned `failure`, logging its first call and each power of ten.
pub fn record(name: &str, failure: Failure) {
    let n = {
        let mut logged = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
        match logged.iter_mut().find(|(n, _)| n == name) {
            Some((_, count)) => {
                *count += 1;
                *count
            }
            None => {
                logged.push((name.to_owned(), 1));
                1
            }
        }
    };
    if n == 1 {
        eprintln!("xsemu-core: trap log: title called {name}, which the Core doesn't implement; it got {}", failure.describe());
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
    LOGGED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(windows)]
fn log_hook(_id: u32, name: &str) -> u64 {
    let f = failure(name);
    record(name, f);
    if let Some(e) = f.last_error() {
        // SAFETY: sets this thread's last-error value.
        unsafe { windows::Win32::Foundation::SetLastError(windows::Win32::Foundation::WIN32_ERROR(e)) };
    }
    f.value()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_family_gets_its_own_honest_failure() {
        assert_eq!(failure("xapu.dll!XApuConnect"), Failure::Hresult(E_NOTIMPL));
        assert_eq!(failure("d3d12_xs.dll!D3D12SerializeVersionedRootSignature"), Failure::Hresult(E_NOTIMPL));
        assert_eq!(failure("ntdll.dll!NtCreateFile"), Failure::Ntstatus(STATUS_NOT_IMPLEMENTED));
        assert_eq!(failure("advapi32.dll!RegCreateKeyExW"), Failure::Code(ERROR_CALL_NOT_IMPLEMENTED));
        assert_eq!(failure("kernel32.dll!CreateFileTransactedW"), Failure::InvalidHandle);
        assert_eq!(failure("kernel32.dll!GetFileAttributesW"), Failure::InvalidAttributes);
        assert_eq!(failure("kernel32.dll!GetFileAttributesExW"), Failure::Zero);
        assert_eq!(failure("kernel32.dll!CreateProcessW"), Failure::Zero);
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
    fn the_setting_stops_by_default() {
        assert_eq!(Mode::from_choice(0), Mode::Stop);
        assert_eq!(Mode::from_choice(1), Mode::Log);
    }
}
