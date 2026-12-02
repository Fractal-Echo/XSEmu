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
| `docs/` | `core/ARCHITECTURE.md` (the Core's design: process model inside the launcher, module map, memory model, GPU and shader paths, telemetry contract, ray-tracing toggle, build order), `launcher-protocol.md` (the launcher ↔ Core protocol over `--control-pipe` / `--progress-json`; `tst_protocol` checks the examples in it), `launcher-saves.md` and `launcher-wgs-format.md` (save formats the Saves page reads and writes), `self-update-test.md` (proving the self-update end to end on Windows), `releases/<tag>.md` (what is new in a release; `release.yml` opens that release's body with it). | via the launcher tests; `scripts/test_package_release.py` for `releases/` |
| `scripts/` | `package_release.py` (builds a release's assets and `xsemu-manifest.json`), `configure-launcher-release.ps1` (configures a release build), `pin_runners.py` (moves runner pins in `launcher/src/core/Runner.cpp`), `gen_gfx10_opcodes.py` and `extract_gfx10_vectors.py` (the shader decoder's opcode tables and test vectors), `whiplash_mirror.py` (mirrors the Whiplash runner sources), `re/` (helpers for reading console binaries: PE exports, embedded shader containers). | `scripts/test_*.py` (unittest) |
| `tools/sgdb-proxy/` | The SteamGridDB proxy the launcher's cover art goes through (Bun + TypeScript, deployed on Unkey). [Its README](tools/sgdb-proxy/README.md). | `tools/sgdb-proxy/test/` (vitest) |
| `assets/` | `logo/` (the app mark and wordmark the launcher and the README use), `readme/` (README screenshots). | — |
| `.github/workflows/` | `core.yml` (the Core: fmt, tests and clippy on Linux, clippy for the Windows target, a Windows build and tests, with WARP from NuGet so the dispatch test runs), `launcher.yml` (build and test the launcher on Windows and Linux), `release.yml` (a tagged release: the launcher only), `pin-runners.yml` (daily runner pin bump), `sgdb-proxy.yml` (checks the proxy). | — |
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
| `core/crates/core/` | `xsemu-core.exe`: the command line (`cli.rs`), `inspect` (`inspect.rs`: the loader's view of an executable or a game folder, with its import census, where each import is bound and the title's DLLs it loaded; `--map` maps it into the process), `shaders` (`shaders.rs`: the shader census over files and folders, counts only), the title (`title.rs`: its image range reserved when `run` starts, before the window, pipe and GPU driver; then mapped, bound and started inside its sandbox, its entry point run on the title's main thread), the Windows main loop that wires every module (`app.rs`), the launcher's shortcut keys (`keys.rs`), the list of all settings, and everything a title's imports bind to (`title_exports` in `main.rs`: the kernel's functions, the GPU module's `d3d12_xs` and the input module's `gameinput`) | `cli.rs`, `inspect.rs`, `shaders.rs`, `title.rs`, `keys.rs`, `main.rs` |
| `core/crates/telemetry/` | The telemetry contract: memory owners (`owner.rs`) and the ledger (`ledger.rs`), the tagged global allocator (`alloc.rs`), named threads and roles (`thread.rs`), the frame ring (`frames.rs`), GPU probe, timestamp spans and GPU time per queue (`gpu.rs`), the sampler thread and `Snapshot` (`sampler.rs`), the bottleneck verdict (`verdict.rs`), platform samplers (`sys/windows.rs`, `sys/linux.rs`) | beside each file |
| `core/crates/settings/` | The settings schema, the lock-free live store, typed keys, clamping, TOML profiles, the protocol's JSON forms | `lib.rs` |
| `core/crates/overlay/` | The F3 overlay: panels (`ui.rs`), the frame-time graph's scale (`graph.rs`), input, and its own D3D12 renderer (`d3d12.rs`) | `lib.rs`, `graph.rs` (headless egui) |
| `core/crates/shell/` | The child window and its thread (`window.rs`), the control pipe client (`pipe.rs`), the launcher protocol lines (`protocol.rs`), the crash handler that sends the `crash` exit line for an unhandled fault or a panic (`crash.rs`), the 16:9 letterbox | `lib.rs`, `protocol.rs`, `crash.rs` |
| `core/crates/gpu/` | D3D12.X → D3D12. Now: adapter and device, DXGI budgets (`device.rs`), swap chain, frame slots and GPU timestamps (`present.rs`), helpers (`d3d.rs`), the Core's own HLSL compile (`shader.rs`), the title's presented planes drawn onto the back buffer (`blit.rs`), GPU settings incl. `gpu.raytracing`. A compute shader run on WARP and read back, for the shader translator's dispatch tests: the container signed by `dxil.dll` (`XSEMU_DXIL_DLL`, else the newest Windows SDK's), WARP from `XSEMU_WARP_DLL` when set, a root CBV at `b0` and a root raw UAV at `u0, space 100` (`dispatch.rs`, `run_compute`; `tests/dispatch.rs` runs one of our emitter's shaders through it, SKIPPED without WARP at shader model 6.6 with 32-lane waves unless `XSEMU_REQUIRE_WARP` is set). The console's d3d12 (`src/xs/`, Phase 5): its interface tables in the console's slot order, in both table generations (titles from GDKs before April 2025 have no marker methods on the queue and lists), and the IIDs titles import as data (`abi.rs`), the object model with its 16-byte header, shared methods and a named trap in every slot nothing implements (`com.rs`), the `d3d12_xs` entry points and `exports()` the kernel binds (`entry.rs`, `mod.rs`), the device (`device.rs`), fences (`fence.rs`), allocators and the host lists they record into (`allocator.rs`), command lists recorded on the title's threads (`list.rs`), queues with a submit thread each (`queue.rs`), each queue's GPU time from timestamps around its submits (`timing.rs`), the console's state, barrier, flag and layout values on the host's (`states.rs`), resources: CPU-visible buffers one mapping both sides use, GPU-only resources in VRAM with an address range of their own, buffers placed on title memory (`resource.rs`), descriptor heaps as title memory and render target and depth views as records written into it (`descriptors.rs`), the view, constant buffer and sampler descriptions titles pass and the console descriptors made from them (`views.rs`, plain Rust), the host side of the shader binding contract: shader-visible console heaps mirrored as ranges of one large host heap, descriptor-table addresses resolved to host indices, and the two-level directory from title GPU addresses to raw views (logic in `bindless.rs`, the D3D12 objects in `heaps.rs`), each mirrored slot's host descriptors: the read view and its write twin a console descriptor becomes and the host sampler an S# becomes (`translate.rs`, plain Rust), their D3D12 descriptions (`mirror.rs`), with the resource holding each address found by `resource::target_at`, barriers, clears and copies on the lists (`commands.rs`), the console's frame pacing as a state machine over a tick clock: origins, tokens, the period hold, statistics (`pacing.rs`), frame events on a pacing thread, `PresentX` and the frames handed to the presenter (`frame.rs`, read through `xs::screen`), the classes driven through their tables as a title drives them (`testing.rs`). The console GPU's formats (`src/formats/`, plain Rust): RDNA2 buffer, image and sampler descriptors (V#, T#, S#) with their encodings and plausibility checks (`descriptors.rs`), DXGI formats as GFX10 formats (`dxgi.rs`). Later: `src/packets/` (console GPU packets), tiling in `src/formats/`, `src/rt/` (ray tracing, off by default) | `src/xs/` and `src/formats/` beside each file (the Windows classes of `xs/` also under Wine, on vkd3d); `tests/dispatch.rs` (Windows, WARP); the rest Windows only |
| `core/crates/harness/` | The synthetic workload that stands in for a title: CPU threads and title RAM (`workload.rs`), GPU shader load and texture VRAM (`gpu.rs`), a synthetic title that drives `d3d12_xs` through its exports and tables (clears, copies, `PresentX` at the rate it sets; setting `harness.title`) (`title.rs`), all live settings | `workload.rs`; `title.rs` (Windows) |
| `core/crates/memory/` | The console address space. Now: page protections and page spans (`protect.rs`), the console's page protections split into the host's and a coherency class (`console.rs`), `Region`: address space reserved at an exact address, committed and protected by page, its committed bytes charged to an owner, optionally watched for writes (`region.rs`, Windows), write tracking by reader: per-64 KiB units with their coherency class and interned reader sets, turning written pages into per-mirror update ranges (`tracking.rs`). Phase 4 still to come: VRAM budget, pools | beside each file; `lib.rs` (OS write watch into the tracker, Windows) |
| `core/crates/loader/` | Title loading (Phase 2): the package folder and its `MicrosoftGame.config` (`package.rs`, read the way the launcher reads it), PE32+ headers and layout (`pe.rs`), relocations (`reloc.rs`), import and delay-import tables (`imports.rs`), the TLS directory and the loads of the thread's TLS array in an image's code, found by decoding each code section (`tls.rs`), the export directory with forwarders (`exports.rs`), the import census (`census.rs`), `load` in two halves, `lay_out` and `Laid::bind`, and the `Resolver` trait the kernel implements (`lib.rs`), reserving an image's range and mapping it into this process, staged so its exports are known before its imports are bound, with section protections and its unwind table (`map.rs`, Windows) | beside each file; `testpe.rs` builds the synthetic image (feature `testpe` for other crates' tests) |
| `core/crates/kernel/` | Phase 3, binding first. Where each import is answered, in order: the Core's export table (`exports.rs`, keyed by module family and name), a DLL the title ships, loaded when an import first needs it and bound in turn (`dlls.rs`; `shipped_dlls` in `modules.rs`), the host's Windows (`host.rs`, System32 only), a named trap that stops the title with the import's name (`trap.rs`); host functions the title never reaches, which start processes, write the registry or take paths, trap too (`withheld.rs`); console modules are never the host's, and the game runtime is the PC's or the Core's by the setting `kernel.gameruntime` (`modules.rs`). `Binder` (`binder.rs`) applies the order and implements the loader's `Resolver`. Starting the images (`start.rs`, Windows): implicit TLS for title images: an array of the title's own per thread (the executable's block at 0, DLLs' from 1), held in one dynamic TLS slot of the Core's, since the host's loader replaces a thread's TLS array when it grows and keeps only the entries it knows; each image's TLS array loads are rewritten in place to read that slot (`tls_loads.rs`); the start-up calls (TLS callbacks, `DllMain`) in dependency order; room for 64 title images with TLS, so a DLL loaded late reaches threads already running; the calls for every thread that starts and ends (`DLL_THREAD_ATTACH`/`DETACH`), from the Core's own TLS callback, whoever created the thread. The running title, process-wide (`title.rs`: its binder and executable). The Core's own Windows functions, listed by `core_exports` (`lib.rs`): the library loader (`libloader.rs`: `LoadLibrary*`, `GetModuleHandle*`, `GetProcAddress`, `GetModuleFileName*`, `FreeLibrary`, `DisableThreadLibraryCalls`), the file functions titles use, with every path mapped by `sandbox.rs` (the package read-only, everything else under the sandbox folder) and the process confined to that folder at low integrity (`files.rs`), the title's threads (`threads.rs`: `CreateThread` and the affinity calls in title masks, planned onto host cores by `cpus.rs`) and `GetLogicalProcessorInformation`, which describes the title's processors and caches, not the PC's (`sysinfo.rs`), and xmem (`xmem.rs`: the default allocator and its hooks, `XMemVirtualAlloc`/`XMemVirtualQuery`, the title's budget, `VirtualFree` for its charges; physical pages and their mappings in `physical.rs`; the ABI as values in `xalloc.rs`), and `SetUnhandledExceptionFilter`, which keeps the title's filter while the Core's crash report stays the process's (`errors.rs`). Still to come: sync, time, system services | beside each file (`host.rs`, `trap.rs`, `start.rs`, `files.rs`, `libloader.rs`, `sysinfo.rs`, `threads.rs`, `xmem.rs` on Windows; `sandbox.rs`, `withheld.rs` everywhere) |
| `core/crates/shader/` | Phase 6, containers first. The binding contract between translated shaders and the gpu crate's binder, as data both sides import: the user-data and bindings root CBVs (`b0`, `b1`), `b1`'s layout with one resolved heap index per descriptor table, the sampler remap and the write-view offset, and the two-level directory of title memory, 4 GiB blocks of 64 KiB pages (`binding.rs`). What a title hands to pipeline creation (`container/`): the DXBC container and its parts (`mod.rs`, with the container's form: native code, native code and DXIL, DXIL, another compiler's code, a shell whose code was stripped), the `DXIL` part's program and the console compiler's `XDAT` index (`program.rs`), the GFX10 programs with their wave size, registers, root layout, used resources and stage data, packed (`XBCH`) or not, and another compiler's `FSPX` (`native.rs`), signatures (`signature.rs`). The GFX10 (RDNA2) instruction set (`isa/`): every encoding's fields, the operands, decoding words to instructions and writing them back (`decode.rs`, `encode.rs`, `text.rs` for a readable form), the opcode tables generated from Mesa's (`opcodes.rs`, by `scripts/gen_gfx10_opcodes.py`), and LLVM's disassembler vectors the tests decode (`vectors.txt`, by `scripts/extract_gfx10_vectors.py`). The intermediate form (`ir/`): a program's reachable instructions in basic blocks with their branches, dominators and loops, refusing indirect jumps and irreducible loops (`cfg.rs`), and what each instruction reads and writes in 32-bit register slots, LDS and memory, image address counts included (`effects.rs`), and which operations of a 64-lane program reach across its two 32-lane halves (`halves.rs`). DXIL out (`dxil/`): an LLVM 3.7 module with its types, constants, globals, functions and a builder for their bodies (`module.rs`), its bitcode (`bitcode.rs` over `bitstream.rs`), what the shader declares, written both as `dx.*` metadata and as the parts the runtime reads (`entry.rs`), and the unsigned container with `SFI0`, signatures, `PSV0`, `HASH` and `DXIL` (`container.rs`, `md5.rs`); the host's `dxil.dll` validates and signs it. GFX10 to DXIL (`translate/`): compute programs, a 32-lane console wave as one host wave of 32; a 64-lane one in one of two layouts chosen per program in one place (`Layout`): as two host waves, one per half, with lane masks as register pairs each half writes its own slot of, when nothing reaches across its halves, else as pairs, each host thread running two console lanes so masks are exact and lane reads see the whole wave, registers in SSA form (`ssa.rs`), EXEC as data and lane masks as ballots, user SGPRs bound as `b0` (`mod.rs`), scalar ALU and branches (`scalar.rs`), vector ALU (`vector.rs`); anything else is refused by name; which operations it takes, each alone in its plain form (`coverage.rs`). The census over a set of containers, with each operation's instructions and programs, the words that didn't decode, the programs that didn't go into blocks (a reachable word that didn't decode with the operation before it and its quarter of the code) and the programs translated or refused, by reason, whether the translator takes each operation, and 64-lane programs by what reaches across their halves (`census.rs`, counts only). Still to come: memory, LDS, images, other stages, the async pool and the caches; ray-tracing stages in `src/rt/` | beside each file; `dxil/tests.rs` and `translate/tests.rs` (every operation in its plain form, listed with `XSEMU_COVERAGE`) also run DXC's validator when `XSEMU_DXV` names it |
| `core/crates/input/` | Phase 7, GameInput first. The console's GameInput ABI as values: interface IDs, each interface's methods in slot order, the errors (`abi.rs`; the console's and the PC's are the same API). `GameInputCreate` (by ordinal 1 and by name, `exports()`) hands out the Core's `IGameInput` (`hub.rs`, Windows): in front of the PC's `System32\GameInput.dll` (`host.rs`, made before the process is confined, by `prepare()`: at low integrity its load never returns) by the setting `input.gameinput` = host, forwarding each method and standing in where they differ (callbacks on readied threads, guide-button and keyboard-layout callbacks the PC lacks), or the Core's own with no devices (core, and whenever the PC's can't be created); which one answers is `status()`, in the log and the overlay. Still to come: keyboard and mouse as a pad, pause gating | `lib.rs`, `abi.rs`; `hub/tests.rs` (Windows) |
| `core/crates/audio/`, `storage/` | Empty (Phase 7) | — |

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
the launcher with `XSEMU_EMULATOR` set to that exe and play a game with the "XSEmu Core" runner.
`run` runs the game's own code until it calls a function the Core lacks, which stops it with that
function's name; a folder with no `MicrosoftGame.config` runs the harness instead. With
`harness.title = true` in the settings file, the harness runs its synthetic title instead and the window shows that title's frames at its own frame rate.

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
