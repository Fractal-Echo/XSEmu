# XSEmu third-party sources

XSEmu is licensed under **GPL-3.0-or-later** (`LICENSE`). Below is everything in this repository that
comes from outside, and every program the launcher fetches for the user, with its licence and how it
is used. A file that carries logic ported from another project says so in its header, with the date
of the changes (GPL-3.0 §5a).

The XCL-based Core (`crates/`) and the VIctory-NVIDIA import (`core/`) were removed on 2026-12-02,
and their entries with them; `git show 987651c:THIRD_PARTY.md` has the list as it was. The new
XSEmu Core adds its own entries here as it brings in outside code.

| Source | License | What in XSEmu | How |
|---|---|---|---|
| Rust crates of the XSEmu Core (`core/Cargo.lock`): [egui](https://github.com/emilk/egui) (the F3 overlay's UI), [windows](https://github.com/microsoft/windows-rs) (Win32, D3D12, DXGI bindings), serde_json, toml and their dependencies | MIT or Apache-2.0 (dual), and other GPL-compatible licences listed in each crate | `core/` | Cargo dependencies, statically linked |
| [miniz](https://github.com/richgel999/miniz) 3.1.2 | MIT | native save ZIP reading and Deflate decompression (`launcher/src/core/SaveNativeZip.cpp`) | vendored amalgamation pinned in `launcher/third_party/miniz/PROVENANCE.md` |
| [Qt](https://www.qt.io/) 6 | LGPL-3.0 | the launcher's UI toolkit (`launcher/`) | linked dynamically; the Windows launcher bundles the Qt DLLs |
| [Iconsax](https://github.com/rendinjast/iconsax-react) (`iconsax-reactjs`) | MIT | the launcher's line and bold icons (`launcher/resources/icons/*.svg`, except `check`, `close`, `pending`, `window`, `network-off` and `win-*`) | SVGs rendered from the package's components, recoloured at runtime |
| Launcher runners: [VIctory 7900 XTX](https://github.com/avatarmanz/VIctory-7900XTX), [VIctory (DexNom)](https://github.com/DexNom/VIctory), [Kelvaroq](https://github.com/stellarr-studio/kelvaroq), [cool_fox](https://github.com/codec-d/cool_fox) | GPL-3.0 | no code; the launcher builds or downloads them at a pinned commit or release on the user's PC (`launcher/src/core/Runner.cpp`) | **not** distributed with XSEmu |
| Launcher runner: [Mandy](https://github.com/ProjectLeonida/mandy/tree/b589e0fe0b627cb39402c30d60a7b17da66e8023) (the continuation of ItsNotRexed's Leonida) | GPL-3.0 | no code; the launcher builds its Direct3D 12 runtime (`d3d12/`, `leonida.exe`) from the pinned commit `b589e0f` on the user's PC and runs it as a separate program (`launcher/src/core/Runner.cpp`) | **not** distributed with XSEmu; built from source on the user's PC |
| Launcher runner: [VIctory-LITE](https://github.com/vix0e0e/VIctory-LITE/tree/f702b8022a9f525787af5f804e97ec0b4cb2e5dd) | GPL-3.0 | no code; the launcher builds it from the pinned commit `f702b80` on the user's PC and runs it as a separate program (`launcher/src/core/Runner.cpp`) | **not** distributed with XSEmu; built from source on the user's PC |
| Launcher runners: [VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA/tree/v2026.11.28.03) ([licence](https://github.com/trustno1-coder/VIctory-NVIDIA/blob/v2026.11.28.03/LICENSE)), [XValkyrie](https://github.com/sammwyy/xvalkyrie/tree/0.0.8) ([licence](https://github.com/sammwyy/xvalkyrie/blob/0.0.8/LICENSE)) | GPL-3.0 | separate programs fetched from their pinned upstream releases on request | **not** distributed with XSEmu |
| Launcher runners: Whiplash (AMD) and Whiplash (NVIDIA), by the Whiplash team, forks of [Marvisak/VIctory](https://github.com/Marvisak/VIctory) by way of [fxceless/victory-fork](https://github.com/fxceless/victory-fork) and (NVIDIA) [VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA) | GPL-3.0-or-later | no code; with no Git home of their own, each tree is mirrored unchanged as a source archive at `files.zortos.me/whiplash/<version>/` (prebuilt programs and macOS metadata removed, a `PROVENANCE.txt` added; `scripts/whiplash_mirror.py`), and the launcher builds it from the pinned archive, checked against its SHA-256, on the user's PC (`launcher/src/core/Runner.cpp`) | **not** distributed with XSEmu; built from source on the user's PC |
| Launcher runner: [OpenScarlett](https://github.com/californiaAlmonds/OpenScarlett/tree/v0.6.0-alpha) ([licence](https://github.com/californiaAlmonds/OpenScarlett/blob/v0.6.0-alpha/LICENSE)) | MIT | separate program fetched from its pinned upstream release on request | **not** distributed with XSEmu |
| Launcher runner: [Foxhound](https://github.com/readmet3xt-lab/foxhound/tree/v0.8.2) ([licence](https://github.com/readmet3xt-lab/foxhound/blob/v0.8.2/LICENSE)), a fork of [cool_fox](https://github.com/codec-d/cool_fox) | GPL-3.0 | separate program fetched from its pinned upstream release on request | **not** distributed with XSEmu |
| Launcher runner: [Darner](https://codeberg.org/TrustNo1-Coder/Darner/releases/tag/v2026.12.01.02) (VIctory-NVIDIA under its new name, by TrustNo1-Coder) | GPL-3.0 | no code; the launcher downloads `darner.exe` from the pinned Codeberg release `v2026.12.01.02`, checked against its SHA-256, and runs it as a separate program (`launcher/src/core/Runner.cpp`) | **not** distributed with XSEmu |
| Launcher runner: [VIctory-SandBar](https://github.com/SandBar-developer/VIctory-SandBar/releases/tag/v0.3.0) (VIctory-NVIDIA continued, by SandBar-developer) | GPL-3.0-or-later | no code; the launcher downloads `VIctory-SandBar-0.3.0-e8d65e5a.zip` from the pinned GitHub release `v0.3.0`, checked against its SHA-256, unpacks `victory.exe` and runs it as a separate program (`launcher/src/core/Runner.cpp`) | **not** distributed with XSEmu |
| Launcher runner: [PercyScarlett](https://github.com/rpatty-dev/PercyScarlett/tree/v1.0.0) | GPL-3.0 | no code; separate program fetched from its pinned upstream release on request (`launcher/src/core/Runner.cpp`) | **not** distributed with XSEmu |

When adding dependencies: compatible with GPL-3.0-or-later are MIT, BSD, Zlib, ISC, Unlicense,
Apache-2.0, LGPL-2.1(+), LGPL-3.0(+), GPL-2.0-or-later, GPL-3.0(+), MPL-2.0. Incompatible: GPL-2.0-only,
proprietary licences. AGPL-3.0 can be combined
(§13) but its terms would cover the combination: ask first.
