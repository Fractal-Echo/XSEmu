# `core/crates/input/`

GameInput: the PC's behind the console's interface, or the Core's own with no devices.

The map of this crate: what each file owns and where its tests are. A PR that adds, moves or removes
a path in this crate updates this file. The Core's rules and how to build and test it are in the
root [AGENTS.md](../../../AGENTS.md).

## Owns

Phase 7, GameInput first. The console's GameInput ABI as values: interface IDs, each interface's methods in slot order, the errors (`abi.rs`; the console's and the PC's are the same API). `GameInputCreate` (by ordinal 1 and by name, `exports()`) hands out the Core's `IGameInput` (`hub.rs`, Windows): in front of the PC's `System32\GameInput.dll` (`host.rs`, made before the process is confined, by `prepare()`: at low integrity its load never returns) by the setting `input.gameinput` = host, forwarding each method and standing in where they differ (callbacks on readied threads, guide-button and keyboard-layout callbacks the PC lacks), or the Core's own with no devices (core, and whenever the PC's can't be created); which one answers is `status()`, in the log and the overlay. Still to come: keyboard and mouse as a pad, pause gating

## Tests

`lib.rs`, `abi.rs`; `hub/tests.rs` (Windows)
