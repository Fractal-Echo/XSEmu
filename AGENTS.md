# AGENTS.md — the map of XSEmu

XSEmu is a Windows launcher for Xbox Series X|S (GDK) games and the runners that play them, plus the
new XSEmu Core, which is being rebuilt from scratch in `core/`. This file says where everything
lives, what it is for, where its tests are, and how to build and test it. A PR that adds, moves or
removes a path updates this file in the same PR.

Rules for every change: [CONTRIBUTING.md](CONTRIBUTING.md) (PR size, description sections, commits,
licences). No game files, console SDK headers or binaries, keys or dumps in the repository, ever.

## Top level

| Path | What it is for | Tests |
|---|---|---|
| `launcher/` | XSEmu Launcher, the Qt 6 desktop app (C++17): game library, runners, saves, settings, in-game view, self-update. [launcher/README.md](launcher/README.md) is its guide. | `launcher/tests/` (ctest) |
| `core/` | The new XSEmu Core (Rust + D3D12), its own Cargo workspace: one crate per module under `core/crates/`. Design: [docs/core/ARCHITECTURE.md](docs/core/ARCHITECTURE.md). See the core/ section below. | `cargo test --workspace` in `core/` (unit tests beside the code) |
<<<<<<< HEAD
| `docs/` | `core/ARCHITECTURE.md` (the Core's design: process model inside the launcher, module map, memory model, GPU and shader paths, telemetry contract, ray-tracing toggle, build order), `launcher-protocol.md` (the launcher ↔ Core protocol over `--control-pipe` / `--progress-json`; `tst_protocol` checks the examples in it), `launcher-saves.md` and `launcher-wgs-format.md` (save formats the Saves page reads and writes), `self-update-test.md` (proving the self-update end to end on Windows). | via the launcher tests |
| `scripts/` | `package_release.py` (builds a release's assets and `xsemu-manifest.json`), `configure-launcher-release.ps1` (configures a release build), `pin_runners.py` (moves runner pins in `launcher/src/core/Runner.cpp`), `gen_gfx10_opcodes.py` and `extract_gfx10_vectors.py` (the shader decoder's opcode tables and test vectors), `whiplash_mirror.py` (mirrors the Whiplash runner sources), `re/` (helpers for reading console binaries: PE exports, embedded shader containers). | `scripts/test_*.py` (unittest) |
=======
| `docs/` | `core/ARCHITECTURE.md` (the Core's design: process model inside the launcher, module map, memory model, GPU and shader paths, telemetry contract, ray-tracing toggle, build order), `launcher-protocol.md` (the launcher ↔ Core protocol over `--control-pipe` / `--progress-json`; `tst_protocol` checks the examples in it), `launcher-saves.md` and `launcher-wgs-format.md` (save formats the Saves page reads and writes), `self-update-test.md` (proving the self-update end to end on Windows), `releases/<tag>.md` (what is new in a release; `release.yml` opens that release's body with it). | via the launcher tests; `scripts/test_package_release.py` for `releases/` |
| `scripts/` | `package_release.py` (builds a release's assets and `xsemu-manifest.json`), `configure-launcher-release.ps1` (configures a release build), `pin_runners.py` (moves runner pins in `launcher/src/core/Runner.cpp`), `whiplash_mirror.py` (mirrors the Whiplash runner sources), `re/` (helpers for reading console binaries: PE exports, embedded shader containers). | `scripts/test_*.py` (unittest) |
>>>>>>> capy/shader-containers
| `tools/sgdb-proxy/` | The SteamGridDB proxy the launcher's cover art goes through (Bun + TypeScript, deployed on Unkey). [Its README](tools/sgdb-proxy/README.md). | `tools/sgdb-proxy/test/` (vitest) |
| `assets/` | `logo/` (the app mark and wordmark the launcher and the README use), `readme/` (README screenshots). | — |
| `.github/workflows/` | `core.yml` (the Core: fmt, tests and clippy on Linux, clippy for the Windows target, a Windows build), `launcher.yml` (build and test the launcher on Windows and Linux), `release.yml` (a tagged release: the launcher only), `pin-runners.yml` (daily runner pin bump), `sgdb-proxy.yml` (checks the proxy). | — |
| `README.md`, `CONTRIBUTING.md`, `HANDOFF.md`, `UPSTREAM.md`, `THIRD_PARTY.md`, `LICENSE` | What XSEmu is; how to contribute; the current state and what is next; where the removed Cores came from and where history keeps them; every outside source and fetched runner with its licence; GPL-3.0-or-later. | — |

## The launcher (`launcher/`)

| Path | What it is for |
|---|---|
| `src/main.cpp` | Entry point: services, the main window, the command-line lever (`--state`, `--grab`, `--list-states`). |
| `src/core/` | Everything without UI, built as the `xsemu_core` library and unit tested. Runners: `Runner.{h,cpp}` (the curated runner list, pins, tokens, the recommendation), `RunnerManager` (install state, which runner a game runs with, install/update/move/uninstall), `RunnerInstall`, `RunnerUpdate`, `CustomRunner`, `Toolchains`. Running: `EmulatorController` (Play, launch checks, the control pipe), `WarmupController` (pre-cache), `ProcessGate`, `ProcessTree`, `NativeWindow`, `Protocol` (the launcher protocol's lines, v1 and v2's settings), `ProgressParsers`, `LaunchConfig`, `TitleConfig` (top-level scalars of `xcl.toml` and of the per-title Core settings file, `Paths::coreSettingsToml`). Library and art: `Library`, `GameManifest`, `CoverArtService`. Saves: `SaveStore`, `SaveTransfer`, `SaveArchive`, `SaveImport`, `SaveNativeZip`, `SaveWgs`. Settings: `AppSettings`, `SettingsProfile`, `Paths`. Updates: `UpdateService`, `Release`. |
| `src/pages/` | The pages: Library, Game details, Runners (and `RunnerUi`, `RunsWithPicker`, `CustomRunnerDialog`), Warm-up (pre-cache), Saves, First launch (Quick Start), the settings share/import dialogs. `src/pages/settings/` holds one file per Settings section. |
| `src/shell/` | The frameless main window, sidebar, floating bar, in-game view (`InGameView`) and launch-error dialogs (`LaunchErrors`). |
| `src/widgets/` | The component kit (Button, Badge, Card, Dialog, SegmentedControl, CoverTile, ProgressBlock, …). |
| `src/theme/` | Design tokens, light and dark palettes, the style sheet. |
| `src/app/` | Service wiring (`Services`) and the screenshot lever (`DevLever`, dev builds only). |
| `resources/` | Icons (SVG), the Qt resource file, Windows branding (`.rc`, icon). |
| `tools/fake-xsemu/` | A stand-in program that speaks the launcher protocol and plays runners in tests (`FAKE_XSEMU_SCENARIO`; `settings` speaks protocol v2's settings). |
| `third_party/miniz/` | Vendored miniz (MIT) for save ZIPs; provenance in its `PROVENANCE.md`. |
| `tests/` | Qt Test programs (`tst_*.cpp`, registered in `tests/CMakeLists.txt`), stand-ins (`fake-cargo.cpp`, `fake-custom-runner-tools.cpp`, `reparent-helper.cpp`) and fixtures (`fixtures/games`, `fixtures/xcl-data`). |

Games run with runners only. A game runs with its own **Runs with** choice while that names a runner,
else the default runner, else the first installed runner; with none, Play shows "Pick a runner"
(`RunnerManager::runnerFor`, `EmulatorController::LaunchCheck::Problem::NoRunner`). The protocol Core
(`Runners::kProtocolCore`) is in the runner list only while `XSEMU_EMULATOR` names a program: that is
how the tests run `fake-xsemu` and how a Core in development is tried.

## core/ — the XSEmu Core

A general Xbox Series X|S → Windows translation layer: the title's x64 code runs natively, and the
Core supplies the console's OS, memory, graphics, audio, input and storage on Windows and D3D12.
No title-specific code, ever. [docs/core/ARCHITECTURE.md](docs/core/ARCHITECTURE.md) is the design;
this table is where each part lives. Phase 1 is built (telemetry, the F3 overlay, live settings, the
harness); the crates marked "empty" hold only a `lib.rs` saying what they will own.

`xsemu-core.exe` is its own process. The launcher starts it like any protocol Core
(`run --host-hwnd <hex> --control-pipe <name> <game folder>`) and it draws into a child window of
the in-game view. F3 goes to the launcher as a `key` event and comes back as `overlay`. Settings
use protocol v2's `settings`/`setting`/`set` lines (docs/launcher-protocol.md): the launcher saves
each changed value in the title's `core-settings.toml` and passes it back with `run --settings`.

| Path | Owns | Tests |
|---|---|---|
| `core/crates/core/` | `xsemu-core.exe`: the command line (`cli.rs`), `inspect` (`inspect.rs`: the loader's view of an executable or a game folder, with its import census, where each import is bound and the title's DLLs it loaded; `--map` maps it into the process), `shaders` (`shaders.rs`: the shader census over files and folders, counts only), the title's image range reserved when `run` starts, before the window, pipe and GPU driver (`title.rs`), the Windows main loop that wires every module (`app.rs`), the launcher's shortcut keys (`keys.rs`), the list of all settings | `cli.rs`, `inspect.rs`, `shaders.rs`, `title.rs`, `keys.rs`, `main.rs` |
| `core/crates/telemetry/` | The telemetry contract: memory owners (`owner.rs`) and the ledger (`ledger.rs`), the tagged global allocator (`alloc.rs`), named threads and roles (`thread.rs`), the frame ring (`frames.rs`), GPU probe and timestamp spans (`gpu.rs`), the sampler thread and `Snapshot` (`sampler.rs`), the bottleneck verdict (`verdict.rs`), platform samplers (`sys/windows.rs`, `sys/linux.rs`) | beside each file |
| `core/crates/settings/` | The settings schema, the lock-free live store, typed keys, clamping, TOML profiles, the protocol's JSON forms | `lib.rs` |
| `core/crates/overlay/` | The F3 overlay: panels (`ui.rs`), the frame-time graph's scale (`graph.rs`), input, and its own D3D12 renderer (`d3d12.rs`) | `lib.rs`, `graph.rs` (headless egui) |
| `core/crates/shell/` | The child window and its thread (`window.rs`), the control pipe client (`pipe.rs`), the launcher protocol lines (`protocol.rs`), the crash handler that sends the `crash` exit line for an unhandled fault or a panic (`crash.rs`), the 16:9 letterbox | `lib.rs`, `protocol.rs`, `crash.rs` |
| `core/crates/gpu/` | D3D12.X → D3D12. Now: adapter and device, DXGI budgets (`device.rs`), swap chain, frame slots and GPU timestamps (`present.rs`), helpers (`d3d.rs`), the Core's own HLSL compile (`shader.rs`), GPU settings incl. `gpu.raytracing`. Later: `src/packets/` (console GPU packets), `src/formats/` (tiling, texture formats), `src/rt/` (ray tracing, off by default) | Windows only |
| `core/crates/harness/` | The synthetic workload that stands in for a title: CPU threads and title RAM (`workload.rs`), GPU shader load and texture VRAM (`gpu.rs`), all live settings | `workload.rs` |
| `core/crates/memory/` | The console address space. Now: page protections and page spans (`protect.rs`), `Region`: address space reserved at an exact address, committed and protected by page, its committed bytes charged to an owner, optionally watched for writes (`region.rs`, Windows), write tracking by reader: per-64 KiB units with their coherency class and interned reader sets, turning written pages into per-mirror update ranges (`tracking.rs`). Phase 4 still to come: VRAM budget, pools | beside each file; `lib.rs` (OS write watch into the tracker, Windows) |
| `core/crates/loader/` | Title loading (Phase 2): the package folder and its `MicrosoftGame.config` (`package.rs`, read the way the launcher reads it), PE32+ headers and layout (`pe.rs`), relocations (`reloc.rs`), import and delay-import tables (`imports.rs`), the TLS directory (`tls.rs`), the export directory with forwarders (`exports.rs`), the import census (`census.rs`), `load` in two halves, `lay_out` and `Laid::bind`, and the `Resolver` trait the kernel implements (`lib.rs`), reserving an image's range and mapping it into this process, staged so its exports are known before its imports are bound, with section protections and its unwind table (`map.rs`, Windows) | beside each file; `testpe.rs` builds the synthetic image (feature `testpe` for other crates' tests) |
<<<<<<< HEAD
| `core/crates/kernel/` | Phase 3, binding first. Where each import is answered, in order: the Core's export table (`exports.rs`, keyed by module family and name), a DLL the title ships, loaded when an import first needs it and bound in turn (`dlls.rs`; `shipped_dlls` in `modules.rs`), the host's Windows (`host.rs`, System32 only), a named trap that stops the title with the import's name (`trap.rs`); console modules are never the host's (`modules.rs`). `Binder` (`binder.rs`) applies the order and implements the loader's `Resolver`. Starting the images (`start.rs`, Windows): implicit TLS for title images (indices from 128 up, a longer TLS array per title thread, laid out the way the host's loader lays out its own, with the host's entries kept) and the start-up calls (TLS callbacks, `DllMain`) in dependency order; room for 64 title images with TLS, so a DLL loaded late reaches threads already running. The running title, process-wide (`title.rs`: its binder and executable). The Core's own Windows functions, listed by `core_exports` (`lib.rs`): the library loader (`libloader.rs`: `LoadLibrary*`, `GetModuleHandle*`, `GetProcAddress`, `GetModuleFileName*`, `FreeLibrary`). Still to come: threads on host CPU sets, sync, time, XMem, system services | beside each file (`host.rs`, `trap.rs`, `start.rs`, `libloader.rs` on Windows) |
| `core/crates/shader/` | Phase 6, containers first. What a title hands to pipeline creation (`container/`): the DXBC container and its parts (`mod.rs`, with the container's form: native code, native code and DXIL, DXIL, another compiler's code), the `DXIL` part's program and the console compiler's `XDAT` index (`program.rs`), the GFX10 programs with their wave size, registers, root layout, used resources and stage data, packed (`XBCH`) or not, and another compiler's `FSPX` (`native.rs`), signatures (`signature.rs`). The GFX10 (RDNA2) instruction set (`isa/`): every encoding's fields, the operands, decoding words to instructions and writing them back (`decode.rs`, `encode.rs`, `text.rs` for a readable form), the opcode tables generated from Mesa's (`opcodes.rs`, by `scripts/gen_gfx10_opcodes.py`), and LLVM's disassembler vectors the tests decode (`vectors.txt`, by `scripts/extract_gfx10_vectors.py`). The census over a set of containers, with each operation's instructions and programs and the words that didn't decode (`census.rs`, counts only). Still to come: the IR, the DXIL emitter, the async pool and the caches; ray-tracing stages in `src/rt/` | beside each file |
=======
| `core/crates/kernel/` | Phase 3, binding first. Where each import is answered, in order: the Core's export table (`exports.rs`, keyed by module family and name), a DLL the title ships, loaded when an import first needs it and bound in turn (`dlls.rs`; `shipped_dlls` in `modules.rs`), the host's Windows (`host.rs`, System32 only), a named trap that stops the title with the import's name (`trap.rs`); console modules are never the host's (`modules.rs`). `Binder` (`binder.rs`) applies the order and implements the loader's `Resolver`. Starting the images (`start.rs`, Windows): implicit TLS for title images (indices from 128 up, a longer TLS array per title thread, laid out the way the host's loader lays out its own, with the host's entries kept) and the start-up calls (TLS callbacks, `DllMain`) in dependency order; room for 64 title images with TLS, so a DLL loaded late reaches threads already running. The running title, process-wide (`title.rs`: its binder and executable). The Core's own Windows functions, listed by `core_exports` (`lib.rs`): the library loader (`libloader.rs`: `LoadLibrary*`, `GetModuleHandle*`, `GetProcAddress`, `GetModuleFileName*`, `FreeLibrary`) and the title's threads (`threads.rs`: `CreateThread` and the affinity calls in title masks, planned onto host cores by `cpus.rs`). Still to come: sync, time, XMem, system services | beside each file (`host.rs`, `trap.rs`, `start.rs`, `libloader.rs`, `threads.rs` on Windows) |
| `core/crates/shader/` | Phase 6, containers first. What a title hands to pipeline creation (`container/`): the DXBC container and its parts (`mod.rs`, with the container's form: native code, native code and DXIL, DXIL, another compiler's code), the `DXIL` part's program and the console compiler's `XDAT` index (`program.rs`), the GFX10 programs with their wave size, registers, root layout, used resources and stage data, packed (`XBCH`) or not, and another compiler's `FSPX` (`native.rs`), signatures (`signature.rs`). The census over a set of containers (`census.rs`, counts only). Still to come: the GFX10 decoder, the IR, the DXIL emitter, the async pool and the caches; ray-tracing stages in `src/rt/` | beside each file |
>>>>>>> capy/shader-containers
| `core/crates/audio/`, `input/`, `storage/` | Empty (Phase 7) | — |

Rules for the Core:
- Every allocation has an owner (`xsemu_telemetry::Owner`): explicit memory holds a `Charge`, heap
  work that belongs to a module runs under `owner_scope`. Every thread starts through
  `xsemu_telemetry::thread::spawn` with a name and role. A new owner or role is a reviewed change.
- Settings are declared as `Def`s by the module that reads them and read through a `Key`. Heavy
  optional features (ray tracing first) are a setting, off by default, with their code in one folder.
- Windows-only code sits behind `cfg(windows)`; logic that can be tested on Linux is kept out of it.
- Diagnostics-only counters are behind a setting or switch that's off by default.
- A panic in `xsemu-core run` ends the process: the crash handler reports it to the launcher, then aborts. Return errors for anything recoverable.

Build and test (from `core/`; CI is `.github/workflows/core.yml`):

```sh
cargo fmt --all --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
rustup target add x86_64-pc-windows-msvc
cargo clippy --workspace --all-targets --target x86_64-pc-windows-msvc -- -D warnings
```

On Windows: `cargo build --release -p xsemu-core` gives `core\target\release\xsemu-core.exe`.
`xsemu-core harness --overlay` opens it in a window of its own; to see it inside the launcher, start
the launcher with `XSEMU_EMULATOR` set to that exe and play any game with the "XSEmu Core" runner
(Phase 1 runs the harness, never the game's files).

## Build and test

Launcher, Linux (Ubuntu 24.04; what CI's `ubuntu` job runs):

```sh
sudo apt-get install -y --no-install-recommends cmake ninja-build g++ qt6-base-dev qt6-svg-dev qt6-qpa-plugins libgl-dev libxcb1-dev pkg-config xvfb xauth unzip
cmake -S launcher -B build -G Ninja -DCMAKE_BUILD_TYPE=Debug -DCMAKE_COMPILE_WARNING_AS_ERROR=ON
cmake --build build
cd build && QT_QPA_PLATFORM=offscreen ctest --output-on-failure --timeout 120
```

Launcher, Windows (Qt 6.8 MSVC 2022, from a Developer PowerShell; what CI's `windows` job runs):

```powershell
cmake -S launcher -B build -G Ninja -DCMAKE_BUILD_TYPE=Release -DXSEMU_LAUNCHER_TESTS=ON -DXSEMU_FAKE_EMULATOR=ON -DCMAKE_PREFIX_PATH=C:/Qt/6.8.3/msvc2022_64
cmake --build build
cd build; ctest --output-on-failure --timeout 120
```

Scripts: `python3 -m unittest discover -s scripts -p 'test_*.py'`.
SteamGridDB proxy: `cd tools/sgdb-proxy && bun install && bun run typecheck && bun run test`.

A design state of the launcher, headless (dev builds):
`QT_QPA_PLATFORM=offscreen ./build/XSEmuLauncher --theme dark --state <state> --grab out.png`
(`--list-states` lists them).
