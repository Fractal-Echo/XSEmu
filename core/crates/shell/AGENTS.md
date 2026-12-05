# `core/crates/shell/`

The child window, the launcher's control pipe and protocol lines, and the crash handler.

The map of this crate: what each file owns and where its tests are. A PR that adds, moves or removes
a path in this crate updates this file. The Core's rules and how to build and test it are in the
root [AGENTS.md](../../../AGENTS.md).

## Owns

The child window and its thread (`window.rs`; it closes when the host it is the child of goes; with no host, a top-level window, made maximized when `window.maximized` says so), the control pipe client (`pipe.rs`), the launcher protocol lines (`protocol.rs`), the crash handler that sends the `crash` exit line for an unhandled fault or a panic, after the executable's notes for the stop (`set_notes`), then logs every other thread's OS name, role and stack and ends the process with `TerminateProcess`, with the stall watch (`watch_stalls`, started by `XSEMU_STALL_WATCH=<seconds>`, off unless set; `XSEMU_STACK_DUMP=<seconds>` also logs every title thread's stack at each sample, at the stall watch's period when both are set; the time-at-one-stack logic is `Stalls`, tested on Linux) sampling every thread's stack and logging one that stays at the same stack for a minute and each doubling after, and the crash naming each thread's time there, with every crash UI off from the start of `main` (`no_crash_ui`: error mode, Windows Error Reporting's UI, the C runtime's abort) (`crash.rs`; its child-process test checks a fault, a panic and an abort each end in seconds without starting `WerFault.exe`), the 16:9 letterbox

## Tests

`lib.rs`, `protocol.rs`, `crash.rs`, `window.rs` (Windows)
