//! GameInput (Phase 7). A title imports `gameinput.dll!GameInputCreate` (by ordinal 1) and gets the
//! Core's `IGameInput` (`hub.rs`, Windows). Which GameInput stands behind it is the setting
//! `input.gameinput`:
//!
//! - `host`: the PC's (`System32\GameInput.dll`), made before the process is confined to its
//!   sandbox (`prepare`, Windows): at low integrity, loading it never returns. The console's and the PC's are the same API
//!   (`abi.rs`), so devices, readings and dispatchers are the PC's own objects; the Core's
//!   `IGameInput` forwards every method and stands in only where the console and the PC differ:
//!   callbacks run title code on GameInput's threads, so each gets the thread's title TLS first, and
//!   the guide-button and keyboard-layout callbacks, which the PC doesn't have, are registered and
//!   never called, as on a console with no such event.
//! - `core`: the Core's own, with no devices: no readings, no devices found, callbacks registered
//!   and never called. For PCs without GameInput and for bisecting.
//!
//! When the PC's GameInput isn't there, can't be created or isn't the console's API, the Core's
//! answers instead, and the log and the overlay say so ([`status`]).
//!
//! In either mode, an input script (`script.rs`, played by `scripted.rs`) adds a gamepad and a
//! keyboard of the Core's own that the title finds and reads as it does a real device's.
//!
//! The PC's GameInput sends a process input only while the process is in front, and the title's windows are the
//! Core's own, never in front: the Core's window, or under `--host-hwnd` the launcher's that holds it, is. So the
//! PC's GameInput gets background input while that window is in front ([`host_policy`]), and the title's own focus
//! policy otherwise; with `input.background`, always.

pub mod abi;
#[cfg(windows)]
mod host;
#[cfg(windows)]
pub mod hub;
pub mod script;
#[cfg(windows)]
pub mod scripted;
pub mod trace;

#[cfg(windows)]
pub use hub::prepare;

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering};

use xsemu_settings::{Apply, Def, Kind};

pub const SETTINGS: &[Def] = &[
    Def {
        id: "input.gameinput",
        group: "Input",
        label: "GameInput",
        help: "host: the PC's GameInput answers the title, with the Core in front where the console's differs. core: the Core's own, with no devices.",
        kind: Kind::Choice { options: Mode::OPTIONS, default: 0 },
        apply: Apply::Restart,
    },
    Def {
        id: "input.trace",
        group: "Input",
        label: "Trace GameInput calls",
        help: "Logs each kind of call the title makes on GameInput (the first time, then at every power of ten): how it finds devices and reads them. Diagnostics.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
    Def {
        id: "input.background",
        group: "Input",
        label: "Controllers in the background",
        help: "Sends the PC's controllers to the title even while another window is in front. Off: only while the Core's window, or the launcher holding it, is in front.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
];

/// GameInput's focus policy flag that sends a process input whatever window is in front.
pub const ENABLE_BACKGROUND_INPUT: u32 = 0x40;

/// The focus policy the PC's GameInput gets: the title's own, and background input while the window the title is
/// shown in is in front, or always with `background`.
pub fn host_policy(title: u32, in_front: bool, background: bool) -> u32 {
    if in_front || background { title | ENABLE_BACKGROUND_INPUT } else { title }
}

static WINDOW: AtomicIsize = AtomicIsize::new(0);
static BACKGROUND: AtomicBool = AtomicBool::new(false);

/// Sets the window the title is shown in (the Core's, a child of the launcher's under `--host-hwnd`), whose top-level
/// window being in front sends the PC's controllers to the title.
pub fn set_window(hwnd: isize) {
    WINDOW.store(hwnd, Ordering::Relaxed);
}

#[cfg_attr(not(windows), allow(dead_code))]
fn window() -> isize {
    WINDOW.load(Ordering::Relaxed)
}

/// Sets `input.background`, before the title starts.
pub fn set_background(on: bool) {
    BACKGROUND.store(on, Ordering::Relaxed);
}

#[cfg_attr(not(windows), allow(dead_code))]
fn background() -> bool {
    BACKGROUND.load(Ordering::Relaxed)
}

/// Whose GameInput answers the title (setting `input.gameinput`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The PC's, behind the Core's `IGameInput`.
    Host,
    /// The Core's own, with no devices.
    Core,
}

impl Mode {
    /// The setting's choices, in the order of its options.
    pub const OPTIONS: &[&str] = &["host", "core"];

    pub fn from_choice(choice: u32) -> Mode {
        if choice == 1 { Mode::Core } else { Mode::Host }
    }
}

static MODE: AtomicU8 = AtomicU8::new(0);

/// Sets whose GameInput answers, before the title starts.
pub fn set_mode(mode: Mode) {
    MODE.store(mode as u8, Ordering::Relaxed);
}

pub fn mode() -> Mode {
    Mode::from_choice(u32::from(MODE.load(Ordering::Relaxed)))
}

/// Runs before a title callback on a thread GameInput calls it from, so the thread has what title
/// code needs (its title TLS). The kernel's, set by the executable.
static TITLE_THREAD: OnceLock<fn()> = OnceLock::new();

/// Sets what makes a thread ready to run title code.
pub fn set_title_thread(prepare: fn()) {
    let _ = TITLE_THREAD.set(prepare);
}

#[cfg_attr(not(windows), allow(dead_code))]
fn title_thread() {
    if let Some(prepare) = TITLE_THREAD.get() {
        prepare();
    }
}

static STATUS: OnceLock<String> = OnceLock::new();

/// Which GameInput answers the title, once it asked for one: for the log and the overlay.
pub fn status() -> &'static str {
    STATUS.get().map_or("GameInput: not asked for yet", String::as_str)
}

/// What answers, by mode and by how creating the PC's went.
#[cfg_attr(not(windows), allow(dead_code))]
fn describe(mode: Mode, host: Option<&Result<(), String>>) -> String {
    match (mode, host) {
        (Mode::Core, _) => "GameInput: the Core's, no devices (input.gameinput = core)".into(),
        (Mode::Host, Some(Ok(()))) => "GameInput: the PC's".into(),
        (Mode::Host, Some(Err(e))) => format!("GameInput: the Core's, no devices (the PC's isn't available: {e})"),
        (Mode::Host, None) => "GameInput: the PC's, not created yet".into(),
    }
}

/// One function the Core answers for `gameinput`.
#[derive(Clone, Copy, Debug)]
pub struct Export {
    pub module: &'static str,
    pub name: &'static str,
    pub address: u64,
}

/// Everything the Core answers for `gameinput`: `GameInputCreate`, by name and by ordinal 1.
pub fn exports() -> Vec<Export> {
    #[cfg(windows)]
    {
        let create = hub::game_input_create as *const () as u64;
        vec![
            Export { module: "gameinput", name: "#1", address: create },
            Export { module: "gameinput", name: "GameInputCreate", address: create },
        ]
    }
    #[cfg(not(windows))]
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setting_chooses_whose_gameinput_answers() {
        assert_eq!(Mode::from_choice(0), Mode::Host);
        assert_eq!(Mode::from_choice(1), Mode::Core);
        let Kind::Choice { options, default } = SETTINGS[0].kind else { panic!("a choice") };
        assert_eq!((options, Mode::from_choice(default)), (Mode::OPTIONS, Mode::Host), "the PC's by default");
    }

    #[test]
    fn the_pcs_gameinput_gets_background_input_while_the_titles_window_is_in_front() {
        assert_eq!(host_policy(0, false, false), 0, "the title's own, in the background");
        assert_eq!(host_policy(0, true, false), ENABLE_BACKGROUND_INPUT);
        assert_eq!(host_policy(0x2, true, false), 0x2 | ENABLE_BACKGROUND_INPUT, "keeping the title's flags");
        assert_eq!(host_policy(0x2, false, true), 0x2 | ENABLE_BACKGROUND_INPUT, "always, with input.background");
        let Some(Def { kind: Kind::Bool { default }, .. }) = SETTINGS.iter().find(|d| d.id == "input.background") else { panic!("a bool") };
        assert!(!default);
    }

    #[test]
    fn the_status_says_what_answers_and_why() {
        assert_eq!(describe(Mode::Host, Some(&Ok(()))), "GameInput: the PC's");
        assert!(
            describe(Mode::Host, Some(&Err("GameInputCreate failed: 0x80070005".into())))
                .contains("the Core's, no devices (the PC's isn't available: GameInputCreate failed: 0x80070005)")
        );
        assert!(describe(Mode::Core, None).contains("input.gameinput = core"));
    }
}
