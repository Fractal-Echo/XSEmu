# XSEmu Launcher on Linux

The launcher builds and runs on Linux (Qt 6, X11 or XWayland). Every catalog runner is a Windows
program, so on Linux the launcher starts it through Proton or Wine, in a Wine prefix that belongs to
that runner. This page says what runs, how a run starts, and what is still untested.

**Status.** Nothing here has been run on a Linux PC with a real GPU by the launcher's makers. The
launch path is tested on Linux CI against stand-ins for umu-run, Proton, Wine and winetricks
(`launcher/tests/tst_winelauncher.cpp`); whether a given runner plays a game is what its own
maintainers report.

## Which runners

The catalog's `linux` block (`runners/catalog.json`, schema in `runners/catalog.schema.json`) gives
each runner a support level:

| Level | What the launcher does |
|---|---|
| `supported` | Installs it, recommends it for the GPU vendors its `recommendFor` names. |
| `experimental` | Installs it; its card and the install dialog open with the block's `note` as a warning. Never recommended. |
| `none` (or no block) | Not installable on Linux; the card says why (`note`). |

Today larp (Community) is `supported`, with the Linux package its maintainers publish
in each release beside the Windows ones (`v1.3.0`, `larp-v1.3.0-linux-linux-FULL.zip`); larp, larp (AMD),
larp (GIMZZY), SandBar and Darner are `experimental` with their Windows packages; victory-lite and
larp (Community, AMD) are `none` (the first builds from source with Visual Studio's C++ tools; on
Linux larp (Community)'s own Linux package serves AMD cards). Custom runners are `none`.

On Linux the launcher applies the block to the entry (`RunnerSpec::forLinux`): the block's own pin
(`releaseTag`, `assetName`, `assetSha256`, optional `assetUrl`, `executable`, `fileSha256`)
replaces the Windows one, setup steps listed in `wine.skipSetup` are dropped (larp's NVIDIA driver
profile writes a Windows driver setting that means nothing under vkd3d-proton), and the
recommendation uses the block's `recommendFor`. The Windows launcher ignores the block. The daily
pin bump (`scripts/pin_runners.py`) moves a block's own pin as a pin of its own, asked of the same
newest release as the Windows pin and under the same rules: when that release publishes the Linux
asset (its name with the version moved along), the Linux pin and its `fileSha256` move with the
Windows one; otherwise it stays and the run says why. A block with its own `assetUrl` moves by hand.

## How a run starts

`EmulatorController::startRunner` and `WarmupController` build the runner's program, arguments and
environment as on Windows. When the program is a Windows program (it starts with `MZ`;
`WineLauncher::isWindowsProgram`), `WineLauncher::wrap` turns that into one `/bin/sh` process:

1. **The tool** (`WineLauncher::choose`, Settings › Linux): Automatic takes `umu-run` when it is
   installed, else a Proton build run directly (`proton run`, no container), else `wine`. The
   player can pick one, a Proton folder, and their own `umu-run` or `wine` program.
2. **The Proton build** (`WineLauncher::pickProton`), from each Steam install's
   `compatibilitytools.d`, its libraries' `steamapps/common/Proton*` (`libraryfolders.vdf`) and
   `/usr/share/steam/compatibilitytools.d`: on NVIDIA, Proton - Experimental; on AMD, the newest
   GE-Proton or proton-cachyos (they can upgrade to FSR 4), else Proton - Experimental. GE-Proton
   builds older than 11-16 are never picked on their own: 11-3 crashed RADV once host ray tracing
   started (larp's release notes). With umu-run and no Proton found, umu-run fetches its own.
3. **The prefix**: `<launcher data>/prefixes/<runner id>`, one per runner, because runners need
   different recipes (larp wants Microsoft's `d3dcompiler_47`, SandBar's docs say not to install
   it). The Wine prefix itself is `pfx/` inside it. The first run, and any run after the recipe or
   the tool changed, sets it up before the runner starts: create it (`cmd /c exit 0` through the
   tool), run the block's `wine.winetricks` verbs (system `winetricks` with Proton's own `wine`, or
   `umu-run winetricks` when umu-run brings its own Proton), then put each `wine.prefixFiles` entry in
   `drive_c` from its pinned download (checked against its SHA-256; a cabinet's member through
   `cabextract`; only over a file whose SHA-256 is in `replaces`). larp's entry upgrades the 2013
   `d3dcompiler_47.dll` that some winetricks versions install to the Windows SDK's, as larp's own
   `linux/setup.sh` does. The prefix's `xsemu-prefix` file records the recipe it was set up with.
   A failed verb ends the run with an `Error:` line; a failed file download is a warning and the
   next run tries again.
4. **The environment**: `WINEPREFIX`, `GAMEID=umu-default` and `PROTONPATH` for umu-run;
   `STEAM_COMPAT_DATA_PATH` and `STEAM_COMPAT_CLIENT_INSTALL_PATH` for Proton; `WINEPREFIX=<prefix>/pfx`
   for Wine. Under umu-run, `PRESSURE_VESSEL_FILESYSTEMS_RW` names the game folder, the runner's
   install and home, the mods folder and the prefix when they are outside the home folder (the
   container shares the home). Then the block's `wine.environment`, plus `wine.nvidiaEnvironment` or
   `wine.amdEnvironment` for this GPU (larp's from its `linux/run.sh`: `VKD3D_CONFIG`,
   `PROTON_FORCE_NVAPI`, `AMD_VULKAN_ICD=RADV`, `PROTON_FSR4_UPGRADE`, the NVIDIA shader cache folder).
5. **exec** the tool with the runner's program and arguments.

Before Play, the launch check says what to install when no tool is found, or when the prefix's
first setup needs `winetricks`, `curl`, `sha256sum` or `cabextract` and they are missing. The run
log's first line names the tool, the Proton build and why, and the prefix.

## Paths, found installs, saves and mods

A Windows runner sees the host's files on Wine's `Z:` drive, which maps `/`. Every path the launcher
gives it goes through `WineLauncher::windowsCall`: the path tokens (`{gameDir}`, `{gameExe}`,
`{gameExeDir}`, `{runnerDir}`, `{installDir}`, `{cacheDir}`) become `Z:\home\...` form, and so do the
arguments and environment values built from them (`LARP_DATA_DIR={runnerDir}/data` is
`Z:\home\p\...\data`). The folders the `*_DIR` variables name are made on the host side first, as on
Windows. Every catalog runner keeps its data and cache under `{runnerDir}`, so saves, pipeline
caches and the Saves page all read the same host folders the runner writes through `Z:`.

The scan for installs set up before the launcher (`RunnerDetect::Places::linuxPc`) looks in the home
folder's Games, Downloads, Desktop and Documents and in `~/.local/share`, and in each Wine prefix it
finds: the launcher's own `prefixes/<id>/pfx`, Steam's `steamapps/compatdata/<id>/pfx` in every
library, `~/.wine` and larp's own `~/.local/share/larp/pfx/pfx`. In a prefix it looks in
`drive_c/users/<user>`'s Downloads, Desktop and Documents and in `drive_c/Games`. A runner whose Windows
home is in AppData (larp (GIMZZY), Darner, SandBar and the other VIctory builds) keeps it in that
prefix's `AppData` when it is installed inside a prefix (`RunnerDetect::Places::prefixOf`); other
larp packages keep theirs in their own folder, as on Windows; larp's Linux
package (a `Larp/` with `linux/run.sh`) keeps its home and cache where its scripts put them by
default, `~/.local/share/larp` and `~/.cache/larp`. Steam's `steamapps/common`, `shadercache`,
`downloading`, `temp` and `workshop`, the bin, Flatpak's folders and the launcher's own data (but
its prefixes) are never walked.

A game's mods for one run are a hard-linked copy of its folder beside it (docs/launcher-mods.md),
made on the host, so the game must be on a file system that keeps hard links (ext4, Btrfs, XFS;
not FAT or exFAT).

## The GPU

The runner recommendation, the runner cards and the Proton pick need the GPU's name, vendor and
VRAM. On Linux `HardwareInfo` opens the system's Vulkan loader (`libvulkan.so.1`, at run time, so the
launcher starts without one), makes an instance and lists the physical devices
(`VulkanGpus::list`). The GPU is the discrete one with the most device-local memory, else an
integrated one; a CPU renderer (llvmpipe, lavapipe) never counts (`VulkanGpus::pick`). Its VRAM is
its largest device-local heap. With no loader or no driver, the first `/sys/class/drm/card*` with a
vendor stands in: amdgpu names its card and VRAM there, NVIDIA's driver gives only the PCI ids.
Building needs the Vulkan headers (Ubuntu: `libvulkan-dev`).

## Tracking and stopping a run

A Wine run is not one process: umu-run starts pressure-vessel, which starts Proton's wine, which
starts `wineserver`, which detaches into a session of its own. On Linux `ProcessTree` puts
`XSEMU_TREE=<launcher pid>-<n>` in the run's environment, which every process it starts inherits,
and counts as the tree the first process, every process with that tag and all their descendants
(`ProcessTree::treeMembers`, read from `/proc`). So memory, the game window search
(`_NET_WM_PID`; pressure-vessel shares the host's pid namespace) and Stop see all of it. Stop asks
the game window to close (before there is one, it sends SIGTERM to every process in the tree, so a
prefix's first setup ends with its winetricks and downloads), waits the runner's grace time, then
kills every process in the tree, wineserver included. The running-emulator scan reads a Wine process's Windows-style `argv[0]`
(`Z:\...\name.exe`) by its last path part.

## Release and updates

A release has `XSEmuLauncher-linux-x86_64.AppImage` beside the Windows zip when its Linux build
succeeds (a release goes out without it otherwise), built on Ubuntu 22.04
with Qt 6.8 (`scripts/build-linux-appimage.sh`, run by `.github/workflows/release.yml`'s `linux`
job, which also checks it starts under Xvfb). Its manifest entry is `launcherLinux`. The AppImage
updates itself the way launcher/README.md says; a launcher built from source does not. The
launcher's data lives in `~/.local/share/XSEmu/XSEmuLauncher` (Qt's app data folder), not beside the
AppImage.

## Not in this version

- The game opens in a window of its own with the launcher's game bar; it is not embedded in the
  launcher's window, and there is no Steam Deck Game Mode (gamescope) support.

## Sources

larp (Community)'s Linux scripts and notes (`linux/run.sh`, `setup.sh`, `common.sh` in its
`v1.2.3-linux.1` and `v1.3.0` packages; [larpcity/larp](https://github.com/larpcity/larp)), SandBar's
[docs/linux-proton.md](https://github.com/SandBar-developer/VIctory-SandBar/blob/main/docs/linux-proton.md),
and [umu-launcher](https://github.com/Open-Wine-Components/umu-launcher)'s manual. Behaviour was
ported, not code.
