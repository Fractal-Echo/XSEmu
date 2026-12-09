# Mods in XSEmu Launcher

Open **Mods** to keep mods for the games in your library. Pick the game at the top, then **Add ZIP…** or **Add folder…**, and give the mod a name and, if it has one, a version. The launcher copies the mod into its own data (`<launcher data>\mods\library\<id>`) with its name, version, the game it is for (by the package identity in the game's `MicrosoftGame.config`) and the list of files it carries. The ZIP or folder you chose is only read.

A mod's files are kept by their path relative to the game's root, the folder holding `MicrosoftGame.config`. A mod packed in a wrapper folder (`Sharper Signs v2\Content\...`), in the folder layout one runner wants (`mods\<game>\...`), or next to the game's executable is mapped onto the game's own paths when it is added: of the folders every file shares and the executable's folder, the launcher takes the mapping that lands the most files on files the game has. When none lands on one (a mod that only adds files), it takes off the one folder they all sit in, unless the game's root has a folder of that name. A mod whose files are all DLLs (`.dll`, `.asi`) that the game doesn't have is a **plugin**: a runner loads it into its own process, so it is placed by file name where that runner loads plugins.

Each game's mods have a **load order**, shown on the Mods page and in the **Mods** card on Game details. Switch a mod on or off for that game, or move it up or down. When two enabled mods carry the same file (compared without case, as Windows opens files), the later one wins it; both rows say so, and the one that loses files is marked **Conflict**. Removing a mod deletes it from the launcher's data.

## At Play

No runner in the catalog redirects the title's file reads: each one mounts the folder it is given as the console's game drive and opens nothing else. So the launcher gives the runner a different folder (`ModDeploy`, `src/core/ModDeploy.cpp`):

- **Game files.** `<the game's parent folder>\.xsemu-mods\<game>` mirrors the game's folder with a hard link to each of its files, and the enabled mods' winning files in place of the ones they replace. The run gets it as `{gameDir}`, `{gameExe}` and `{gameExeDir}`, so every runner's arguments, environment and config file name it. Hard links need the game on an NTFS drive (on Linux, ext4, Btrfs, XFS or another file system that keeps them) whose parent folder can be written to; without them Play stops and says so. The folder is deleted after the run, and the library never lists it as a game.
- **Plugins.** Each winning plugin is copied by file name into the folder the runner loads plugins from (the catalog's `mods.plugins.into`), when its extension is one the runner loads. A file of that name already there is moved aside to `<launcher data>\mods\applied\<game>-backup` first and put back after the run.

`<launcher data>\mods\applied\<game>.json` records each step before it is taken, so everything is undone after the run, before any game plays again with this runner or another, and at the next start of the launcher if it stopped mid-run. What a launcher that is still running put in place (a second window of the launcher on the same data) is left alone, and Play refuses until that launcher has closed. The game's own folder is never written. Warm-up runs on the game's own folder, without mods.

A runner that loads no mods (the protocol Core in development, a custom runner) says **This runner doesn't load mods** on Game details, and Play starts the game without them; the run's log names what was left out. The same happens to plugins under a runner that loads none, and to a plugin whose extension the runner doesn't load.

## How each runner loads them

Each catalog entry declares it in `mods` (`runners/catalog.schema.json`): `gameFiles: "linkedFolder"` for the linked folder above, and `plugins` with the folder (`into`, inside `{runnerDir}/` or `{installDir}/`) and the extensions it loads. Without `mods`, a runner loads no mods. What each runner does, from its source, scripts and package:

| Runner | Game files | Plugins | Evidence |
|---|---|---|---|
| larp | Linked folder | None: no plugin loader | Mounts the folder it is given as the game drive (`crates/larp-hle/src/modules/files.rs`, `apps/larp/src/run.rs`); no mods code in its source or strings in larp.exe |
| larp (AMD) | Linked folder | `.dll`, `.asi` in `{installDir}/mods` | `apps/larp/src/mods.rs` loads every `.dll`/`.asi` in `<package>\mods`, `bin\mods` and `%LOCALAPPDATA%\larp\mods` before the title starts (`LARP_NO_MODS=1` turns it off); its larp.exe carries the strings |
| larp (GIMZZY) | Linked folder | `.dll` beside larp.exe (`{installDir}/Gimzzy-Larp1/bin`) | No plugin folder: a proxy DLL beside larp.exe, such as a `dxgi.dll`, is what Windows loads in place of the system one (2.0.0's menu put the ultrawide mod's there; 3.0.0's menu deletes a `dxgi.dll` there before each start, as clashing with its built-in ultrawide sizes). Its MFG switch reads `bin\mfg\MFGUnlocker.dll` (`LARP_MFG_UNLOCKER_DLL`) |
| larp (Community) | Linked folder | `.dll`, `.asi` in `{installDir}/Larp/mods` | The same loader in newer code (`mods.rs`), plus a `winmm.dll` proxy beside larp.exe |
| larp (Community, AMD) | Linked folder | `.dll`, `.asi` in `{installDir}/Larp/mods` | larp (Community)'s AMD build from the same release: the same loader |
| SandBar | Linked folder | `.dll` in `{runnerDir}/mods` | Loads every `.dll` in `<home>\mods` before the title starts, home being `VICTORY_HOME`, which the catalog sets to `{runnerDir}` (`apps/victory/src/play.rs`) |
| Darner | Linked folder | `.dll` in `{runnerDir}/mods` | The same under `DARNER_HOME` (`apps/darner/src/play.rs`, README) |
| LITE 4 GB (VIctory-LITE) | Linked folder | None: no plugin loader | Mounts the folder it is given (`run.rs`); no mods, plugin or proxy code at the pin |

The MFG Unlocker switches that SandBar and Darner offer stay off in the catalog, as before.

Not covered: an online mod catalog or downloads, editing a mod's files, and whether a runner's shader or pipeline cache keys on the game's folder path (a run from the linked folder may build its cache again once).
