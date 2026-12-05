//! Storage (Phase 7), the console's DirectStorage first. A title imports
//! `xcrdapi.dll!DStorageGetFactory` and gets the Core's `IDStorageFactoryX` (`factory.rs`), whose
//! queues (`queue.rs`) read from the title's files, opened through the sandbox, or from memory,
//! into title memory, on the Core's own I/O threads (`io.rs`). The console's ABI is in `abi.rs`;
//! how one request is checked and planned, and what the Core refuses by name, in `request.rs`; a
//! queue's completion order in `ledger.rs`; zlib on the CPU in `inflate.rs`; what it has done, for
//! the overlay, in `stats.rs`.
//!
//! Whose DirectStorage answers is the setting `storage.dstorage`: `core`, the Core's own; `host`,
//! the PC's `dstorage.dll` behind the console's interface, which isn't built yet, so the Core's
//! answers and the log and the overlay say so ([`status`]).

pub mod abi;
pub mod bcpack;
#[cfg(windows)]
mod com;
#[cfg(windows)]
mod factory;
pub mod inflate;
#[cfg(windows)]
mod io;
pub mod ledger;
#[cfg(windows)]
mod queue;
pub mod request;
pub mod stats;
#[cfg(windows)]
pub mod tables_file;
#[cfg(all(test, windows))]
mod tests;

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use xsemu_settings::{Apply, Def, Kind};

pub const SETTINGS: &[Def] = &[
    Def {
        id: "storage.dstorage",
        group: "Storage",
        label: "DirectStorage",
        help: "core: the Core's own DirectStorage, reading on its own I/O threads. host: the PC's DirectStorage, not built yet; the Core's answers.",
        kind: Kind::Choice { options: Mode::OPTIONS, default: 0 },
        apply: Apply::Restart,
    },
    Def {
        id: "storage.bcpack_tables",
        group: "Storage",
        label: "BCPack tables",
        help: "fetch: BCPack textures unpack with the format's tables, downloaded once into the Core's data folder and checked by SHA-256. off: BCPack requests are refused.",
        kind: Kind::Choice { options: BCPACK_TABLES, default: 0 },
        apply: Apply::Restart,
    },
    Def {
        id: "storage.stage_times",
        group: "Storage",
        label: "DirectStorage stage times",
        help: "Time each request through its stages (held, queued, mapping, tracking, checking, reading, waiting, decoding), zlib's inflating and the ReadFile calls, and show them in the overlay and the log.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
    Def {
        id: "storage.unbuffered",
        group: "Storage",
        label: "Unbuffered reads",
        help: "On: title files are read past the PC's file cache, straight from the drive in whole sectors, as the PC's DirectStorage reads. Off: through the file cache.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
];

static UNBUFFERED: AtomicBool = AtomicBool::new(false);

/// Whether files opened from now on are read past the PC's file cache (setting `storage.unbuffered`).
pub fn set_unbuffered(on: bool) {
    UNBUFFERED.store(on, Ordering::Relaxed);
}

#[cfg_attr(not(windows), allow(dead_code))]
fn unbuffered() -> bool {
    UNBUFFERED.load(Ordering::Relaxed)
}

/// The choices of `storage.bcpack_tables`.
pub const BCPACK_TABLES: &[&str] = &["fetch", "off"];

/// Whose DirectStorage answers the title (setting `storage.dstorage`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The Core's own.
    Core,
    /// The PC's `dstorage.dll`: not built yet.
    Host,
}

impl Mode {
    /// The setting's choices, in the order of its options.
    pub const OPTIONS: &[&str] = &["core", "host"];

    pub fn from_choice(choice: u32) -> Mode {
        if choice == 1 { Mode::Host } else { Mode::Core }
    }
}

static MODE: AtomicU8 = AtomicU8::new(0);

/// Sets whose DirectStorage answers, before the title starts.
pub fn set_mode(mode: Mode) {
    MODE.store(mode as u8, Ordering::Relaxed);
}

pub fn mode() -> Mode {
    Mode::from_choice(u32::from(MODE.load(Ordering::Relaxed)))
}

/// What answers for each mode.
pub fn describe(mode: Mode) -> &'static str {
    match mode {
        Mode::Core => "DirectStorage: the Core's",
        Mode::Host => "DirectStorage: the Core's (storage.dstorage = host, the PC's, isn't built yet)",
    }
}

static ASKED: OnceLock<()> = OnceLock::new();

/// Logs what answers, the first time the title asks for DirectStorage.
#[cfg_attr(not(windows), allow(dead_code))]
fn announce() {
    ASKED.get_or_init(|| eprintln!("xsemu-core: {}", describe(mode())));
}

/// Whether the title has asked for DirectStorage.
pub fn asked() -> bool {
    ASKED.get().is_some()
}

/// Lines for the log: what answers, and once the title asked, what it has done.
pub fn status() -> Vec<String> {
    if ASKED.get().is_none() {
        return vec!["DirectStorage: not asked for yet".into()];
    }
    let mut lines = vec![describe(mode()).to_owned()];
    lines.extend(stats::COUNTERS.summary());
    lines
}

/// Signals a title's fence from the CPU; false when it isn't one. The GPU module's, set by the
/// executable.
static FENCE: OnceLock<unsafe fn(*mut std::ffi::c_void, u64) -> bool> = OnceLock::new();

/// Sets how a title's fence is signalled.
pub fn set_fence_signal(signal: unsafe fn(*mut std::ffi::c_void, u64) -> bool) {
    let _ = FENCE.set(signal);
}

#[cfg_attr(not(windows), allow(dead_code))]
fn signal_fence(fence: *mut std::ffi::c_void, value: u64) -> bool {
    // SAFETY: the hook checks that `fence` is a title fence before it signals it.
    FENCE.get().is_some_and(|f| unsafe { f(fence, value) })
}

/// One function the Core answers for `xcrdapi`.
#[derive(Clone, Copy, Debug)]
pub struct Export {
    pub module: &'static str,
    pub name: &'static str,
    pub address: u64,
}

/// Everything the Core answers for `xcrdapi`: `DStorageGetFactory`.
pub fn exports() -> Vec<Export> {
    #[cfg(windows)]
    {
        vec![Export { module: "xcrdapi", name: "DStorageGetFactory", address: factory::get_factory as *const () as u64 }]
    }
    #[cfg(not(windows))]
    Vec::new()
}

#[cfg(test)]
mod setting_tests {
    use super::*;

    #[test]
    fn the_cores_answers_by_default_and_host_says_it_isnt_built() {
        let Kind::Choice { options, default } = SETTINGS[0].kind else { panic!("a choice") };
        assert_eq!((options, Mode::from_choice(default)), (Mode::OPTIONS, Mode::Core));
        assert_eq!(Mode::from_choice(1), Mode::Host);
        assert!(describe(Mode::Host).contains("isn't built yet"));
    }
}
