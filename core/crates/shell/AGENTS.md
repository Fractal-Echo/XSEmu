# `core/crates/shell/`

The child window, the launcher's control pipe and protocol lines, and the crash handler.

The map of this crate: what each file owns and where its tests are. A PR that adds, moves or removes
a path in this crate updates this file. The Core's rules and how to build and test it are in the
root [AGENTS.md](../../../AGENTS.md).

## Owns

The child window and its thread (`window.rs`; it closes when the host it is the child of goes), the control pipe client (`pipe.rs`), the launcher protocol lines (`protocol.rs`), the crash handler that sends the `crash` exit line for an unhandled fault or a panic, after the executable's notes for the stop (`set_notes`), then for a C++ exception the types it was thrown as and what a `std::exception` says (`thrown`), then logs every other thread's OS name, role and stack (`crash.rs`), the 16:9 letterbox

## Tests

`lib.rs`, `protocol.rs`, `crash.rs`, `window.rs` (Windows)
