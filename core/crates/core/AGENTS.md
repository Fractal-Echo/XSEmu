# `core/crates/core/`

`xsemu-core.exe`: the command line, `inspect` and `shaders`, the title's start, the Windows main loop, the list of all settings and everything a title's imports bind to.

The map of this crate: what each file owns and where its tests are. A PR that adds, moves or removes
a path in this crate updates this file. The Core's rules and how to build and test it are in the
root [AGENTS.md](../../../AGENTS.md).

## Owns

`xsemu-core.exe`: the command line (`cli.rs`), `inspect` (`inspect.rs`: the loader's view of an executable or a game folder, with its import census, where each import is bound and the title's DLLs it loaded; `--map` maps it into the process), `shaders` (`shaders.rs`: the shader census over files and folders, counts only: `.xsp` files, the serialized pipelines `gpu.capture_shaders` captures, read through the GPU module's `capture::programs` (one over 16 MiB counted as not read), every other file scanned for containers), the title (`title.rs`: its image range reserved when `run` starts, before the window, pipe and GPU driver; its GXDK edition read from its `.xbld` section, which picks the generation of the console's queue and list tables; then mapped, bound and started inside its sandbox, its entry point run on the title's main thread), the Windows main loop that wires every module (`app.rs`; keys typed into the Core's window that aren't the launcher's shortcuts or an overlay field's go to the title's windows; with `kernel.traps = log` it also logs the GPU module's and the audio module's unimplemented slots and commands, and when the title stops, by a crash or by ending, it logs the memory books by owner, DirectStorage's, audio's and pipeline creation's counters and the logged calls; with `gpu.activity` it starts the GPU module's activity log), the frame grab (`grab.rs`: with `--grab <folder>` or `telemetry.grab`, PNGs of the window as presented into a folder of the sandbox, overlay included, at the `--grab-at` times (each logging the memory books under its name), at stop and at a crash, the crash asking the present thread for the newest finished frame), the launcher's shortcut keys (`keys.rs`), the overlay's Title panel gathered from each module's own counters (`panel.rs`: traps, `gpu.log_failures` sites, pipelines (counts, creation, translation and driver compile times, the translation cache, the background compiles and the waits for them), DirectStorage, audio, GameInput, the game runtime and the sandbox), the list of all settings, and everything a title's imports bind to (`title_exports` in `main.rs`: the kernel's functions, the GPU module's `d3d12_xs` and `xg_xs` (on every host) and the input module's `gameinput`, the storage module's `xcrdapi` and the audio module's `acphal`)

## Tests

`cli.rs`, `grab.rs`, `inspect.rs`, `shaders.rs`, `title.rs`, `keys.rs`, `panel.rs`, `main.rs`
