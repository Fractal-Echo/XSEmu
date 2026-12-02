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
| `core/` | Reserved for the new XSEmu Core (see below). Not in the tree yet. | — |
| `docs/` | `launcher-protocol.md` (the launcher ↔ Core protocol over `--control-pipe` / `--progress-json`; `tst_protocol` checks the examples in it), `launcher-saves.md` and `launcher-wgs-format.md` (save formats the Saves page reads and writes), `self-update-test.md` (proving the self-update end to end on Windows). | via the launcher tests |
| `scripts/` | `package_release.py` (builds a release's assets and `xsemu-manifest.json`), `configure-launcher-release.ps1` (configures a release build), `pin_runners.py` (moves runner pins in `launcher/src/core/Runner.cpp`), `whiplash_mirror.py` (mirrors the Whiplash runner sources), `pr_check.py` (the PR description check), `re/` (helpers for reading console binaries: PE exports, embedded shader containers). | `scripts/test_*.py` (unittest) |
| `tools/sgdb-proxy/` | The SteamGridDB proxy the launcher's cover art goes through (Bun + TypeScript, deployed on Unkey). [Its README](tools/sgdb-proxy/README.md). | `tools/sgdb-proxy/test/` (vitest) |
| `assets/` | `logo/` (the app mark and wordmark the launcher and the README use), `readme/` (README screenshots). | — |
| `.github/workflows/` | `launcher.yml` (build and test the launcher on Windows and Linux), `release.yml` (a tagged release: the launcher only), `pr-check.yml` (runs `scripts/pr_check.py`), `pin-runners.yml` (daily runner pin bump), `sgdb-proxy.yml` (checks the proxy). | — |
| `README.md`, `CONTRIBUTING.md`, `HANDOFF.md`, `UPSTREAM.md`, `THIRD_PARTY.md`, `LICENSE` | What XSEmu is; how to contribute; the current state and what is next; where the removed Cores came from and where history keeps them; every outside source and fetched runner with its licence; GPL-3.0-or-later. | — |

## The launcher (`launcher/`)

| Path | What it is for |
|---|---|
| `src/main.cpp` | Entry point: services, the main window, the command-line lever (`--state`, `--grab`, `--list-states`). |
| `src/core/` | Everything without UI, built as the `xsemu_core` library and unit tested. Runners: `Runner.{h,cpp}` (the curated runner list, pins, tokens, the recommendation), `RunnerManager` (install state, which runner a game runs with, install/update/move/uninstall), `RunnerInstall`, `RunnerUpdate`, `CustomRunner`, `Toolchains`. Running: `EmulatorController` (Play, launch checks, the control pipe), `WarmupController` (pre-cache), `ProcessGate`, `ProcessTree`, `NativeWindow`, `Protocol`, `ProgressParsers`, `LaunchConfig`, `TitleConfig`. Library and art: `Library`, `GameManifest`, `CoverArtService`. Saves: `SaveStore`, `SaveTransfer`, `SaveArchive`, `SaveImport`, `SaveNativeZip`, `SaveWgs`. Settings: `AppSettings`, `SettingsProfile`, `Paths`. Updates: `UpdateService`, `Release`. |
| `src/pages/` | The pages: Library, Game details, Runners (and `RunnerUi`, `RunsWithPicker`, `CustomRunnerDialog`), Warm-up (pre-cache), Saves, First launch (Quick Start), the settings share/import dialogs. `src/pages/settings/` holds one file per Settings section. |
| `src/shell/` | The frameless main window, sidebar, floating bar, in-game view (`InGameView`) and launch-error dialogs (`LaunchErrors`). |
| `src/widgets/` | The component kit (Button, Badge, Card, Dialog, SegmentedControl, CoverTile, ProgressBlock, …). |
| `src/theme/` | Design tokens, light and dark palettes, the style sheet. |
| `src/app/` | Service wiring (`Services`) and the screenshot lever (`DevLever`, dev builds only). |
| `resources/` | Icons (SVG), the Qt resource file, Windows branding (`.rc`, icon). |
| `tools/fake-xsemu/` | A stand-in program that speaks the launcher protocol and plays runners in tests (`FAKE_XSEMU_SCENARIO`). |
| `third_party/miniz/` | Vendored miniz (MIT) for save ZIPs; provenance in its `PROVENANCE.md`. |
| `tests/` | Qt Test programs (`tst_*.cpp`, registered in `tests/CMakeLists.txt`), stand-ins (`fake-cargo.cpp`, `fake-custom-runner-tools.cpp`, `reparent-helper.cpp`) and fixtures (`fixtures/games`, `fixtures/xcl-data`). |

Games run with runners only. A game runs with its own **Runs with** choice while that names a runner,
else the default runner, else the first installed runner; with none, Play shows "Pick a runner"
(`RunnerManager::runnerFor`, `EmulatorController::LaunchCheck::Problem::NoRunner`). The protocol Core
(`Runners::kProtocolCore`) is in the runner list only while `XSEMU_EMULATOR` names a program: that is
how the tests run `fake-xsemu` and how a Core in development is tried.

## core/ — reserved for the new XSEmu Core (being rebuilt from scratch)

The new XSEmu Core's thread fills this section in: its layout, its build and test commands, its CI.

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
