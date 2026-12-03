# `core/crates/input/`

GameInput: the PC's behind the console's interface, or the Core's own with no devices, and scripted input: a gamepad and keyboard of the Core's own that an input script presses.

The map of this crate: what each file owns and where its tests are. A PR that adds, moves or removes
a path in this crate updates this file. The Core's rules and how to build and test it are in the
root [AGENTS.md](../../../AGENTS.md).

## Owns

Phase 7, GameInput first. The console's GameInput ABI as values: interface IDs, each interface's methods in slot order, the errors (`abi.rs`; the console's and the PC's are the same API). `GameInputCreate` (by ordinal 1 and by name, `exports()`) hands out the Core's `IGameInput` (`hub.rs`, Windows): in front of the PC's `System32\GameInput.dll` (`host.rs`, made before the process is confined, by `prepare()`: at low integrity its load never returns) by the setting `input.gameinput` = host, forwarding each method and standing in where they differ (callbacks on readied threads, guide-button and keyboard-layout callbacks the PC lacks), or the Core's own with no devices (core, and whenever the PC's can't be created); which one answers is `status()`, in the log and the overlay.

Scripted input, so a run gets past menus with no one at the PC and no input through the OS (`SendInput`, `keybd_event` and focus changes stay forbidden). `script.rs` (plain Rust): the script format (one step a line, `#` comments; when: `<s>s` from the run's start, the clock `--grab-at` counts, `+<s>s` after the step before finished, `present <n>` and `frame <n>`, every named condition holding; what: `pad <control>` for A/B/X/Y, `lb`/`rb`, `view`/`menu`, `dpad_up` and the other three, `ls`/`rs`, `lt`/`rt` and `left_stick`/`right_stick <x> <y>`, `key <name>` and `text "<characters>"` on a US layout, each with `hold <s>`, 0.2 s by default and 0.1 s a character for `text`), its parser with errors by line, the `Player` that turns steps into timed presses and releases, `Held` (what the devices hold, as readings list it) and `status()` for the overlay. `scripted.rs` (Windows): the devices a script uses, made when it starts (an Xbox controller, `045E:0B12`, and a US keyboard, each with its `GameInputDeviceInfo` and a fixed device ID), every change a reading with a sequence number and a timestamp on the hub's clock, on the `input.script` thread that plays the script and logs each input with its time and line; `hub.rs` hands them out beside the PC's devices or alone, in both modes of `input.gameinput`: `GetCurrentReading` (with no device named, the newest of the script's and the PC's), `GetNextReading`, `GetPreviousReading`, `GetTemporalReading`, reading and device callbacks (blocking enumeration before the call returns, asynchronous on an `input.enumerate` thread) and `FindDeviceFromId`/`FromObject`. The structs these hand out are in `abi.rs`. Run it with `xsemu-core run --input-script <file>`, or `-InputScript <file>` in the PC's `run-title.ps1`. Still to come: an `input.script` setting (settings have no text kind yet), keyboard and mouse as a pad, pause gating

## Tests

`lib.rs`, `abi.rs` (struct layouts), `script.rs` (parsing, timing, held state); `hub/tests.rs` (Windows); `tests/scripted.rs` (Windows, a process of its own: the script's gamepad and keyboard driven through the hub's table)
