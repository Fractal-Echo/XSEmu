# Saves in XSEmu Launcher

Open **Saves** to find slots by runner. The page shows the saves of one game from the library; when the library holds more than one, pick it at the top. The launcher finds a game's save folders from its `MicrosoftGame.config`: the identity name, and the `<TitleId>`, which also gives the service config id (`00000000-0000-0000-0000-0000<title id>`). A game whose config has no `<TitleId>` isn't listed. The launcher shows the container name, the display name supplied by the game, the last modification time and the size of its stored blobs. The save adapters don't decode the game's mission, completion percentage, playtime or saved game version. The time is the last write, not playtime. If your game library has one installed version, the ZIP lists it separately as the installation version.

Use **Transfer** to copy a slot to another supported runner, or **Share ZIP** to save an archive you can send. Share ZIPs contain the selected slot's original payload and can include private game state. The launcher never uploads them.

Use **Import saves** and choose a ZIP or a folder. Select the destination runner. The launcher detects the format, imports the slots from a single save provider, and leaves the source untouched. If a folder contains more than one provider, choose the specific profile or save folder instead.

Keep the game and runner closed during a transfer, import or restore. When a slot already exists at the destination, the launcher writes and verifies a backup before publishing the new slot. **Restore** copies that backup back and makes a new backup of the slot it replaces. Backups are grouped under the runner and save folder that they came from. A slot transfer doesn't copy other slots, including settings or player containers.

## Import formats

- **XSEmu:** Share ZIPs and native folders, including both current and legacy Core containers. If a legacy copy has no display file, keep its `gamesave/<SCID>` path or include both of the title's named blobs, `Save Game Header` and `Save Game Data`. A loose `b/` folder on its own does not identify a save.
- **VIctory family:** Native folders and ordinary Store or Deflate ZIP exports, including the `saves/` folder layout used by VIctory-NVIDIA with unrelated `storage/` settings beside it. Imports copy the save blobs, not the runner settings. Encrypted, split and ZIP64 archives are not supported.
- **Xbox connected storage:** Copied Windows WGS profiles and decrypted exports with the same [version 14 index and local blob layout](launcher-wgs-format.md). The launcher does not open encrypted console volumes, fetch cloud-only data or invent missing blobs. If a listed slot is incomplete, import stops without writing any slots from that source.

## Runner save locations

| Runner | Save location used by launcher installs | On-disk format |
| --- | --- | --- |
| XSEmu Core | `%LOCALAPPDATA%/XCL/<package>/gamesave/<SCID>` by default. Honors `XCL_DATA_ROOT`, including the game's launch profile. | The container's `b/~xclsave.current` names its committed snapshot. It contains the game's display name and named blobs. |
| Kelvaroq, VIctory (DexNom), VIctory 7900 XTX, VIctory-NVIDIA, PercyScarlett, cool_fox, and custom VIctory-fork runners | `<runner folder>/data/<title id>/saves/<XUID>/<SCID>` | The container has numbered generations. Each has a manifest naming the blobs and a numbered file for each blob. Transfers preserve the names and bytes, not the source runner's file names. |
| XValkyrie | Its generic save API uses a profile under `%APPDATA%/xvalkyrie/profiles/`. | Save discovery and transfer are unverified. The launcher doesn't expose import for it. |
| OpenScarlett | Its generic save API uses the title's virtual `S:` mount. | Save discovery and transfer are unverified. The launcher doesn't expose import for it. |

A custom runner is a VIctory-compatible source build, so its profile is a save location like the curated ones: it appears in Saves as a transfer source and destination, and the format conversion is the same. A runner whose environment names no profile folder (XValkyrie, OpenScarlett) still has no verified layout and is not offered.

The Core adapter follows [the legacy Core's save implementation](https://github.com/zortos293/XSEmu/blob/987651c15558d1f2d3fc28c9f26344fd9a58a5ac/crates/xcl/src/hle/xgameruntime/gamesave.rs) (removed; the launcher still reads this layout from the legacy Core's save folder). The six VIctory runners use the same manifest and blob layout at the pins in [the runner catalog](../runners/catalog.json). The earlier VIctory-to-Core conversion was proven in a game run. The automatic importer and WGS conversion are verified with synthetic payloads, not with an in-game WGS sample.
