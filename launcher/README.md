# XSEmu Launcher

`XSEmuLauncher` is the desktop app of XSEmu: a game library, runner installs and updates, saves,
settings, and the in-game window. It is a Qt 6 Widgets app in C++17.

Games run with **runners**: community programs the launcher installs on request, each pinned to a
release or commit in the runner catalog (`runners/catalog.json`, see [The runner catalog](#the-runner-catalog)),
plus custom runners a player adds. A game runs with its
own choice in **Runs with**, else the default runner, else the first installed runner. With none
installed, Play asks the player to pick one on the Runners page. No XSEmu Core ships while the new one
is rebuilt from scratch in `core/`; a choice saved for a Core by 0.3.0 is passed over, not deleted,
and the old Cores' save folders stay on the Saves page as transfer sources.

Only one emulator process tree runs at a time: one game or one warm-up.

The design is the Paper file "XSEmu Launcher · Direction C, Cover grid". Its tokens (colours, type
scale, radii, spacing, control heights) are in `src/theme/Theme.h` and `Theme.cpp`.

## Build

You need CMake 3.21 or later, Ninja, and Qt 6.4 or later with the Core, Gui, Widgets, Network,
Svg and Test modules.

Windows (Qt 6.8, MSVC 2022), from a Developer PowerShell:

```powershell
cmake -S launcher -B build -G Ninja -DCMAKE_BUILD_TYPE=Release -DCMAKE_PREFIX_PATH=C:/Qt/6.8.3/msvc2022_64
cmake --build build
cmake --install build --prefix dist   # runs windeployqt into dist/bin
```

A release ships the launcher alone: games run with runners, which the Runners page installs into
`%LOCALAPPDATA%\XSEmu\runners` (or a folder you choose). No Core ships while the new XSEmu Core is
rebuilt in `core/`. The launcher still speaks its protocol (`docs/launcher-protocol.md`): setting
`XSEMU_EMULATOR` to a program that speaks it adds that program to the runner list as
"XSEmu Core (development)", embedded in the launcher's window. That is how the launcher's tests run
`fake-xsemu`, and how a Core in development is tried; players never see it.

Runners set up before the launcher are found and taken as they are: **Find existing installs** on the
Runners page (and Quick Start's Runner step, on its own) looks in Downloads, Desktop, Documents, the
`Games` folders and the top two levels of each fixed drive, in the background and cancellable, never a
whole disk; **Scan a folder…** looks deeper in one folder. It knows a runner by its program's name and
layout, by the marks its package carries (`BUILD.txt`, `XSEMU-PACKAGE.txt`, GIMZZY's `COPYRIGHT-GIMZZY.txt`,
larp (Community)'s `controls.example.ini`, its AMD build's `BUILD.txt` naming Windows AMD, SandBar's `SOURCE.txt`) and, for its version, by the program's
SHA-256 against the catalog's `fileSha256` (or `assetSha256` when the asset is the program); a program
that matches neither is a "Custom version", which is offered the pin as an update. An earlier XSEmu
copy's runner folder says what it is in its `runner.json`. **Use in place** registers it as installed
where it is (`<runner folder>\adopted.json` names its folders): it runs with its own saves, settings
and shader cache, the launcher never moves or deletes its folder (Uninstall removes only the
launcher's records), and an update installs the launcher's own copy while keeping those saves,
settings and caches. **Copy into XSEmu** copies the program, its `data\` and its cache into the
Runners folder and leaves the original alone. Game folders found with them (a `MicrosoftGame.config`,
or the `game_dir` an `options.ini` or `victory.toml` names) join the library, and their saves join the
save sync as sources (docs/launcher-saves.md). On Linux the scan also looks inside Wine prefixes and
larp's own Linux folders (docs/launcher-linux.md).

Linux (Ubuntu 24.04). Windows runners start through umu-run, Proton or Wine in a prefix per runner;
[docs/launcher-linux.md](../docs/launcher-linux.md) says how, and what is untested:

```sh
sudo apt install cmake ninja-build g++ qt6-base-dev qt6-svg-dev libvulkan-dev
cmake -S launcher -B build -G Ninja
cmake --build build
cd build && ctest --output-on-failure
```

### Options

| Option | Default | What it does |
| --- | --- | --- |
| `XSEMU_LAUNCHER_TESTS` | on (off on Windows) | Builds the unit and controller tests. |
| `XSEMU_FAKE_EMULATOR` | on (off on Windows) | Builds `fake-xsemu`, a stand-in for `XSEmu.exe`. |
| `XSEMU_DEV_TOOLS` | on (off on Windows) | Builds the screenshot lever (`--state`, `--grab`). |
| `XSEMU_DEV_BUSY_MARKER` | off | Opts internal builds into the `XSEMU_BUSY_MARKER` file lock. Release builds ignore the variable and any saved marker path. |
| `XSEMU_DEPLOY_QT` | on | Runs `windeployqt` after the build and at install (Windows). |

## Run

```sh
./XSEmuLauncher
```

The settings file is `settings.ini` in the app's local data folder. Set `XSEMU_LAUNCHER_DATA` to
use another folder. The launcher reads emulator data from `%LOCALAPPDATA%\XCL` (`XCL_DATA_ROOT`
overrides it) and the shader cache from `%LOCALAPPDATA%\xcl\dxil` (`XCL_DXIL_CACHE`).

A protocol Core is offered only while `XSEMU_EMULATOR` names its program (see Build). The `XCL_*`
switches it runs with are the run profile in Settings. A Core that speaks protocol v2 reports its
settings and every change to them (from its F3 overlay or the launcher); the launcher keeps each
changed value per game in `%LOCALAPPDATA%\XCL\<title>\core-settings.toml` and starts the next run with
`--settings` pointing at it.

Game details' **Per-game overrides** card (`src/core/GameOverrides`) shows what the game's runner
takes, each row labelled, with Default meaning "don't override". Every runner gets the console. A
runner from the catalog adds its switches (`options`; Default is the switch as set on the Runners
page, which stays the default for every game; a game's own choice is kept in its overrides under
`option/<runner>/<key>`) and its per-game `settings`. The protocol Core adds the overlay at start, the
quality preset, and the settings it declared in the last schema it sent (kept in the launcher's
settings; until a Core has sent one, Ray tracing, `gpu.raytracing`), written to the game's
`core-settings.toml`, where F3 changes land too. The console setting and the synthetic title's
`harness.*` settings are left out.

`fake-xsemu` (`tools/fake-xsemu`) stands in for a protocol Core in tests and the screenshot lever.
Choose its
behaviour with `FAKE_XSEMU_SCENARIO`: `ok`, `crash`, `device_removed`, `files_missing`,
`slow_boot`, `settings` (protocol v2: a small settings schema, `set` answered, `--settings` read back), `warmup_fail`, `warmup_partial`, `warmup_ram_floor` or `warmup_refuse`. `FAKE_XSEMU_TICK_MS` sets
its speed, and `FAKE_XSEMU_ENV_DUMP` names a folder where it writes the `XCL_*` environment of each
run and warm-up.

## Build a custom runner on Windows

1. Open **Runners → Add custom runner** and paste the URL of a public GitHub repository.
2. Select **Check repository**. The launcher checks the default branch for the VIctory Cargo
   workspace and shows the exact commit it would build.
3. Select **Build and install** only if you trust the project and its dependencies. A Cargo build
   can run source code on your PC. The launcher does not run the finished program automatically.
4. Select **Open executable folder** on the installed runner card to find `victory.exe`, or pick
   the runner from **Runs with** on a game's details page.

The supported layout has a root `Cargo.lock` and the VIctory crate under `apps/victory`. The launcher
builds its `victory` binary for 64-bit Windows with Cargo's locked dependencies. Recheck the URL to
build a newer commit; your runner does not track the branch automatically.

## Updates

The launcher updates itself from the releases of `zortos293/XSEmu` (`src/core/UpdateService.cpp`).
A release publishes the launcher only; XSEmu Core is not updated through it. Settings → Updates shows
the launcher's version, checks on request, and turns the automatic check and pre-release versions on
or off. The automatic check runs a few seconds after the launcher starts when it is on; a build that
is itself a pre-release (`XSEMU_LAUNCHER_VERSION` with `-`) offers pre-releases by default, and
nothing is ever installed without the user pressing Update.

The launcher takes each release's `xsemu-manifest.json` and checks the downloaded asset against its
SHA-256 before unpacking it. A manifest from an older release may also carry a `core` entry; it is
ignored. The launcher updates nothing while a game or a warm-up runs. An update stages the new files,
starts a PowerShell script that waits for the launcher to exit, replaces the launcher's own files
(keeping a backup) and starts the launcher again. The script leaves a `core/` folder alone, so the
files an older install keeps there stay as they are. While an update runs the launcher holds the
one-process gate, so a game or a warm-up cannot start under it, and a game started first blocks the
update.

Versions order by version alone: `0.1.1-pre.1` is above `0.1.0`, and a release is above its own
pre-releases. The 0.1.0-pre.1 build was built with the launcher version `0.1.0`, so the next release
has to be tagged above it (`v0.1.1-pre.1`); a `v0.1.0-pre.2` would rank below what that build
already reports and be offered to nobody.

A release is packaged by `scripts/package_release.py` from `.github/workflows/release.yml`:

| Asset | What it is |
| --- | --- |
| `XSEmuLauncher-windows.zip` | `XSEmuLauncher/bin/`: the launcher and Qt |
| `XSEmuLauncher-linux-x86_64.AppImage` | the Linux launcher and its Qt, built by the workflow's `linux` job with `scripts/build-linux-appimage.sh`; a release goes out without it when that job fails |
| `xsemu-manifest.json` | schema 1: the tag, the launcher's version, asset, size and SHA-256 (`launcher`), and the same for the AppImage (`launcherLinux`) |

A launcher started from the AppImage (its runtime sets `APPIMAGE`) updates from `launcherLinux`: the
new AppImage is checked against its SHA-256, renamed over the running one, and started once the old
launcher has quit. Built from source on Linux, it does not update itself.

## The runner catalog

The runners the launcher offers are listed in [`runners/catalog.json`](../runners/catalog.json) on
`main`, against the schema [`runners/catalog.schema.json`](../runners/catalog.schema.json)
(`schemaVersion` 1). Each entry carries everything the launcher needs: id, name, where people get it
(`source`, below), its repository (`repo`, `forge`, and `mirrors`, below), how it installs (`install`: `release` or `source`), the pin (`releaseTag`,
`assetName`, `assetSha256`, `assetUrl`, `fileSha256`, or `commit` and `tree`), the build, the launch
arguments and environment (`"NAME=value"`, in order), the card's switches and per-game settings, the
pre-cache steps, how it loads mods (`mods`, below), and how a run stops and embeds. `comments` holds notes for maintainers; the launcher
ignores it.

How the launcher gets it (`src/core/RunnerCatalog.cpp`):

- At start (while Settings → Updates checks automatically) and on **Refresh list** on the Runners
  page, it fetches the file from
  `https://raw.githubusercontent.com/zortos293/XSEmu/main/runners/catalog.json`, and when that
  fails (a network error, a timeout, any HTTP error, a document it will not use) through GitHub's
  API, `https://api.github.com/repos/zortos293/XSEmu/contents/runners/catalog.json?ref=main`, which
  answers from another host. A usable answer becomes the list at once and is saved as
  `<launcher data>\runner-catalog.json`; the Runners page says when the list came from the second
  address. When both fail, the saved or built-in copy below stays in use. The list has no mirror
  outside GitHub on purpose: it holds every pin, so a copy someone else runs could name any download
  with its own SHA-256.
- A start reads that saved copy, unless it was saved under another launcher's built-in list (the
  launcher was updated since; `runner-catalog.json.builtin` records which). Without one, or when it
  cannot be read, it uses the copy built into the launcher: the same file, embedded at build time
  (`launcher/cmake/EmbedFile.cmake`). There is no other list in the code.
- A document that is not JSON or has a `schemaVersion` this launcher does not read changes nothing;
  the Runners page names why. Inside a usable document, an entry that breaks a rule is left out and
  named on the Runners page, and the runner the launcher had for that id stays; the rest are used. A
  document with no usable entry is refused, so a broken list never takes every runner away. A runner
  is downloaded and run, so every download and clone URL must be https, every pin a full lowercase
  SHA-256 or commit id, every path inside an install relative, and every path the launcher writes
  for a runner (`configFile`, `cacheDir`, a made `configPaths` folder, a `clearOnVersionChange` folder) inside `{runnerDir}/` or
  `{installDir}/`. A game that is running keeps the runner entry it started with. The download is checked against its SHA-256 before it is unpacked, as before.
- Only https is fetched, redirects included, and a fetch has 15 seconds in all. For testing a catalog before it lands, the settings file's
  `runners/catalogUrl` (`AppSettings::runnerCatalogUrls`) names one other address, used alone; no page
  sets it, and it must be https too, or plain http to this PC.

**Source.** `source` says where people get a runner, and the launcher shows it as "From GitHub",
"From Fluxer", "From Discord" or "From <site>" on the runner's card and in its install and version dialogs, as a
link to `url` when the entry has one. `kind` is `github` (its `repo` is on GitHub, and `url` is that
repository or a page of it), `fluxer` or `discord` (its author shares it on a Fluxer or Discord server: `url`, when known,
is the server, channel or post) or `website` (any other site, such as a Gitea or Forgejo forge);
`label` is the place as people read it after "From" (`GitHub`, `Fluxer`, `Discord`, or the site's name). A file
XSEmu's own download mirror keeps a copy of (an `assetUrl` on the R2 bucket) is named by where it was
shared, never by the mirror, and no text the launcher shows names the mirror's host
(`scripts/wording_sweep.py` and `scripts/check_runner_catalog.py` refuse it). Leave `url` out when the
page is not known. The update check and the **Versions...** list ask a runner's repository and say
so in its forge's name ("Asked GitHub"), so only a runner with a repository gets them; a runner shared
on Fluxer, Discord or a website gets its new versions with the runner list. An entry without `source` (an older list) is from its
repository.

**Mirrors.** A runner's `mirrors` lists other homes of the same repository, in the order they are
tried: a copy kept in sync elsewhere, such as the runner's copy on [the community mirror](https://gtahub.st),
which mirrors the public projects in this field. Each is a `forge` (absent: GitHub) and `repo`, with an
`assetUrl` when it serves the asset somewhere other than its release download URL. When the runner's
own forge fails (a network error, a timeout, any HTTP error such as 404, 451 or a 5xx), the launcher
tries each mirror in turn for the release download, the source clone (after `remotes`), the update
check and the version list. A download from a mirror is held to the same `assetSha256` and `fileSha256`,
and a clone to the same `commit` and `tree`, so a mirror can never serve other bytes for a pin. A
mirror never sets a pin: an update or version a mirror lists is offered as unverified, whatever digest
it publishes, and is downloaded only from that mirror; commit updates come only from the runner's own
home, since a copy may lag behind the pin. The install record (`runner.json`, `source`) names who
served the copy, and a card whose copy came from a mirror says which one. List a mirror only after checking that it serves the pin; launchers from before this
field ignore it.

**Broken versions and stale caches.** `brokenVersions` lists versions of a runner that cannot run games as meant, such as a package that shipped without its files; it never names the pin. A copy at one is offered the pin as its update, even from a newer version; a repair never puts it back; its card says **Update required**, and Play and Warm-up refuse it with an Update button. `clearOnVersionChange` lists folders inside `{runnerDir}/` or `{installDir}/`, each name letters, digits, `_`, `-` and inner dots, that hold what one installed version made (translated shaders, pipeline blobs). Before a run or pre-cache, when the version in `runner.json` is not the one in `<runnerDir>/caches-version`, the launcher empties them and writes that version there. A folder that is a link loses the link, never what it points at; a folder reached through a link (the install folder included) is left whole, and the runner's folder, its install, the rollback copy and the install record are never cleared. Launchers from before these fields ignore them.

**Setup steps, keys and runner arguments.** `setup` lists what a runner needs on the PC before a game plays as meant, done by its own program or script (`program`, inside the install; absent: its executable; a `.ps1` runs through Windows PowerShell), such as larp's NVIDIA driver profile. Each step has an `apply` command and may have a `check` (read-only) and an `undo` (with `undoAction`), each its `args` and what its `exitCodes` mean (`done`, `notDone`, `needsAdmin`, `failed`, `notApplicable`; a code not listed is `failed`), plus `gpu` (the vendor it is for), `elevate`, `checkEveryPlay` and `state`: files inside the install the step writes and its undo reads back, such as a backup of the value its apply replaced. An update or a rebuild copies them into the new copy and a rollback into the copy it restores (`RunnerInstall::carrySetupState`), so an undo after either still finds them. Before Play (`LaunchErrors::setupThenPlay`, `src/core/RunnerSetup`), each step that is due runs as the player, its check or else its apply, and Play goes on without a word when it is set or not needed here; otherwise a dialog says what is missing and offers its action, **Play without it**, or **Cancel**. A step is due until it answered `done` or `notApplicable`, and every time with `checkEveryPlay`; one with `elevate: "always"` and no check runs nothing before Play, so it is asked for until its apply has said `done` once. The action runs as administrator only after the player chose it and only through Windows' own prompt (`ShellExecuteEx` `runas`): from the start with `elevate: "always"`, after it answered `needsAdmin` with `"needsAdmin"`, never with `"never"`. The runner's card lists each step with what it last answered, its action and its undo, and a run that ends badly says when a step is not set. `keys` lists what keys do in the game, shown on the card. A setting's `runnerArguments` go in before a switch's `--` (what follows is the game's) whatever the order. Launchers from before these fields ignore them, so a `runnerArguments` choice passes nothing there.

**Adding or changing a runner** is a pull request against `runners/catalog.json` on `main`. Never remove or rename an id: a launcher that drops a runner from its list loses the card that uninstalls it. Retire a runner with `replacedBy` instead. Once it
merges, every launcher picks it up at its next start or Refresh, without a launcher release. The
`Launcher` check runs `scripts/check_runner_catalog.py`: the schema, unique ids, references between
entries, a repository for every release runner, a `source` that matches the repository and never names
the download mirror, and the file written the canonical way
(`scripts/runner_catalog.py`, two-space indents). Run it yourself with `jsonschema` installed
(`python3 -m venv .venv && .venv/bin/pip install jsonschema==4.23.0 && .venv/bin/python scripts/check_runner_catalog.py`).
Never rename an `id`: settings, install folders and each game's **Runs with** choice name it.

The pins move by themselves: `.github/workflows/pin-runners.yml` runs `scripts/pin_runners.py` daily,
which moves a release runner's `releaseTag`, `assetName`, `assetSha256` and `fileSha256` to the
newest release its repository publishes with a digest (asking the runner's mirrors in order when its
own forge refuses, under the same rules), and merges the change only when nothing else in the file
moved. A runner with no Git home, whose release asset or source archive comes from an `assetUrl`
holding `{tag}`, moves the same way, from the `index.json` beside its `{tag}` folders. A source
build's commit moves by hand.

**Linux.** `linux` says how a runner fares on Linux ([docs/launcher-linux.md](../docs/launcher-linux.md)):
`support` (`none`, `experimental` with a `note` its card opens with, or `supported`), an optional pin of
its own Linux package (`releaseTag`, `assetName`, `assetSha256` together, plus `assetUrl`, `executable`,
`fileSha256`) that replaces the Windows pin there, `recommendFor` (vendors, supported runners only) and
`wine`: `winetricks` verbs and `prefixFiles` its prefix gets once, `environment`, `nvidiaEnvironment`
and `amdEnvironment` for its Wine runs, and `skipSetup` (setup steps that mean nothing under Wine). A
runner without the block is not offered on Linux. The Windows launcher ignores it. The daily pin bump
moves the block's own pin with the Windows one when the same newest release publishes its Linux asset
(the name with the version moved along), under the same rules; a block with its own `assetUrl` moves
by hand. Neither pin ever moves to a pre-release, whether the forge flags it or its tag reads as one
(`v1.3.1-rc.1`).

**Mods.** `mods` says how a runner plays a game's mods ([docs/launcher-mods.md](../docs/launcher-mods.md)): `gameFiles: "linkedFolder"` when it reads the game only from the folder it is given, so a run gets a folder of hard links to the game's files with the mods' files in their place as `{gameDir}`; `plugins` with `into` (inside `{runnerDir}/` or `{installDir}/`) and `extensions` (lowercase, no dot) when it loads DLLs into its own process from a folder, where each plugin is copied for the run and taken out after it. Without `mods` the runner loads no mods, Game details says so, and Play starts without them. Launchers from before this field ignore it.

## Mods

The **Mods** page (`src/pages/ModsPage`) keeps mods for each game: added from a ZIP or a folder with a name and version, stored in `<launcher data>\mods` (`src/core/ModLibrary`), each mapped onto the game's own paths, with a per-game load order and on/off switch that the page and the **Mods** card on Game details (`src/pages/ModsCard`) show, conflicts included. At Play, `EmulatorController::startRunner` puts the enabled mods in place the way the runner's `mods` entry says and takes them away when the run ends (`src/core/ModDeploy`); the game's own folder is never written. The full behaviour and what each runner does is in [docs/launcher-mods.md](../docs/launcher-mods.md).

## Screenshot lever

Developer builds can put the window into a design state on fixture data and save a grab, so a state
can be compared with the Paper renders:

```sh
QT_QPA_PLATFORM=offscreen ./XSEmuLauncher --theme dark --size 1280x800 --state warmup-running --grab out.png
./XSEmuLauncher --list-states
```

The lever copies `tests/fixtures` to a temporary folder and points the launcher data, the emulator
data root and the shader cache there. It reads and writes nothing else on the machine. Without
`--grab` the window stays open in that state. Keep grabs out of the repository.

## Settings

Every control is backed by an `xcl.toml` key, an `XCL_*` variable or a launcher setting. Controls
XSEmu Core can't honour yet are shown disabled with the reason. The `xcl.toml` keys are launcher defaults
(`AppSettings::xclDefault`, under `xcl/`): `LaunchConfig::prepareTitle` writes them into the title's
`xcl.toml` at launch, and a game's own setting in Game details wins over the default. The `XCL_*`
variables come from `LaunchConfig::runEnvironment`.

| Section | Control | Backing |
| --- | --- | --- |
| Console | Device type | `device_type` (`lockhart` or `anaconda`), from `defaultDeviceType` |
| Network | Offline mode | `XCL_NETWORK=0` when on |
| Network | Store behaviour | `XCL_STORE=offline-error` (Offline error), unset (Not available) |
| Shaders | Offer a warm-up at Play | `xsemuWarmup` (`warmup/xsemu`), on by default: Play asks to warm up while XSEmu Core's `warm-up --check` finds pipelines no warm-up has tried; off, it never asks, and the Warm-up page and Game details offer no XSEmu Core warm-up |
| Shaders | Warm up when the translator changes | Disabled: XSEmu Core doesn't report its translator version yet |
| Shaders | RAM floor | Read only, 1 GB (`EmulatorController::kRamFloorMb`), with the admission rule |
| Shaders | Cache folder | `XCL_DXIL_CACHE`; a value already in the environment wins |
| Shaders | Clear cache | Deletes the cache folder's contents when it looks like an XSEmu Core cache; never the driver's cache |
| Run profile | Variables, reset to defaults | `runProfile` (`KEY=VALUE` lines, `AppSettings::defaultRunProfile` until edited), in the environment of Play and of XSEmu Core's warm-up alike; `XCL_NETWORK`, `XCL_STORE`, `XCL_FULL_DUMP` and `XCL_DXIL_CACHE` lines are not used |
| Game details | Use a custom run profile for this game | The game's `runProfile` override, replacing the global profile for its Play and warm-up |
| Overlay | Stall and performance overlay | `overlayDefault`, sent over the control pipe at launch |
| Overlay | Position, size, metrics | Disabled: not in the protocol |
| Game folders | Folders, rescan | `gameFolders` |
| Game folders | Download game art (on by default), clear downloaded art, personal SteamGridDB key | `artLookups`, `CoverArtService::clearCache`, `steamGridDbKey` |
| Game details | Artwork: SteamGridDB match (Change...), Choose image... / Reset per kind, Refresh artwork | the cover cache's `pinned` and `custom` entries (`CoverArtService::setMatch`, `setCustomImage`) |
| Saves | Bring saves over at Play | `saveSync` (`saves/autoSync`), on by default: before Play and when a game's Runs with changes, `LaunchErrors::syncSaves` brings newer saves from the other runners' folders into the playing runner (`SaveSync`, [docs/launcher-saves.md](../docs/launcher-saves.md#automatic-sync)); off, no folder is touched |
| Game folders | Runners folder (free space, warning under 20 GB; `XSEMU_RUNNERS_DIR` wins) | `runnersFolder` (`RunnerManager::setRunnersFolder`) |
| Runners page | Change location on a runner's card (Move or Rebuild there) | `runnerLocations` (`RunnerManager::relocate`) |
| Input | Keyboard and mouse as gamepad | `keyboard_mouse` |
| Input | Mouse sensitivity | `mouse_sensitivity` |
| Input | Controller | XInput state (Windows only) |
| Graphics | Theme, game bar in a window | `theme`, `ingame/windowBarAutoHide` |
| Graphics | Show the game image | `present` (`auto` or `off`) |
| Graphics | Display mode, D3D12 adapter, raytracing | `display_mode`, `d3d12_adapter`, `raytracing`; each is disabled while the run profile or the launcher's environment sets `XCL_DISPLAY_MODE`, `XCL_ADAPTER` or `XCL_RAYTRACING` |
| Graphics | Start games in, scaling, low-latency present | Disabled: not in this build |
| Logs | Log detail | `log_level` (`info` or `debug`) |
| Logs | Keep logs for | Disabled: XSEmu Core keeps `xcl.log` and `xcl.prev.log` |
| Logs | Crash reports | `XCL_FULL_DUMP=<data root>/<title>/logs/dumps` when on |
| About | XSEmu.exe version | `XSEmu.exe --version` |
| About | Emulator, Choose | `emulator/path`; `XSEMU_EMULATOR` wins |
| Linux (Linux builds only) | Runs Windows runners with, Proton build, umu-run, Wine | `linux/tool` (`auto`, `umu`, `proton`, `wine`), `linux/proton`, `linux/umuRun`, `linux/wine` (`WineLauncher`) |

## Layout

| Path | Contents |
| --- | --- |
| `src/core` | Services without UI, built as the `xsemu_core` library and unit tested: paths, the game library, `MicrosoftGame.config`, `xcl.toml` and Core settings file handling, the protocol (v1 and v2's settings), settings, the process gate and tree, the emulator and warm-up controllers, cover art, the shader cache. |
| `src/theme` | Design tokens, light and dark palettes, the global style sheet. |
| `src/widgets` | The component kit: Label, Button, Badge, Toggle, SegmentedControl, SearchBox, CoverTile, ProgressBlock, Card, Dialog, InfoNote, ChoiceCard, NavItem, PageHeader, Spinner, icons and the app mark. |
| `src/shell` | The frameless main window, title bar, sidebar, in-game view and error dialogs. |
| `src/pages` | Library, Saves, Mods, Warm-up, Runners, Settings, Game details and First launch. Each Settings section is a file in `src/pages/settings`. |
| `src/app` | Service wiring and the screenshot lever. |
| `cmake` | `EmbedFile.cmake`, which builds `runners/catalog.json` into the launcher. |
| `resources` | Line icons as SVG, the Qt resource file and the Windows `.rc`. The app logo comes from `assets/logo` at the repository root. |
| `tools/fake-xsemu` | The protocol stand-in used by the tests and on Linux. |
| `tests` | Unit tests, controller tests against `fake-xsemu`, and text fixtures. |

The repository's PR check refuses binary files and game file names, so fixtures are text files
with a `.fixture` suffix. `DevFixtures::materialize` copies them to their real names at test time.

## What works today

- Library scan and watch, cover tiles, locked tiles while a game or warm-up runs, search, the paused
  banner and NOW PLAYING.
- Launch checks (emulator missing, game files missing, busy, another XSEmu Core process running, not enough RAM)
  with their dialogs, and the crash, GPU-removed and boot-error dialogs.
- Warm-up start, cancel and per-phase progress from `--progress-json`, plus the recent runs.
- Resumable pre-render: a warm-up that fails, is cancelled or stops at the RAM floor or its time
  budget keeps every pipeline it built (XSEmu Core keeps the driver blobs on disk), and the Warm-up
  page shows how many are left and offers Continue, which runs the same pass again and builds only
  those. A launcher that closes or dies mid-pass leaves a checkpoint (`warmup/inFlight` in
  `settings.ini`), so Continue is offered after a restart too.
- Settings for console model, network, giant-compile cap, overlay, game folders and theme
  (light, dark or system, switched live).
- First launch guides you through console, network, game folders and runner choice, and shows the
  runners it found already on the PC with Use in place and Copy into XSEmu. It recommends
  larp on NVIDIA systems and larp (Community, AMD) on AMD systems, with larp (AMD) where that cannot be
  installed (the first runner in the catalog for the GPU's vendor that the PC can install; a low-VRAM card
  gets VIctory-LITE; on Linux, larp (Community) for both). You can choose another runner, install it
  with confirmation, or skip. The choice applies only to the selected game and doesn't start it.
- Cover, banner, logo and icon art from SteamGridDB for every game, through XSEmu's proxy
  (`tools/sgdb-proxy`, no key needed; hosted on Unkey Compute at
  `https://xsemu-sgdb-zortos.unkey.app`) or with a personal key; cached under
  `<launcher data>\covers`, with the SteamGridDB answers beside the images in `covers\api`, and
  fetched again only on Refresh artwork, with a per-game match and per-kind local images. A game
  whose art is cached makes no request at all; a game whose match is known but lacks a kind asks
  for that kind alone. `XSEMU_SGDB_PROXY` overrides the proxy host. If the proxy cannot be
  reached (a connection error or a 5xx), the run falls back to the old Workers host
  (`xsemu-sgdb.zortosgames293.workers.dev`) for the rest of it.

Not done yet: the game window is not docked into the in-game view (the launcher starts XSEmu
without `--host-hwnd`, so the game opens its own window), and there is no in-game overlay control,
key handling or fullscreen. Those come with the in-game view.
