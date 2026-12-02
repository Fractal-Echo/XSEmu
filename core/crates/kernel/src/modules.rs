//! Where an imported module's functions come from, decided by the module's name alone and whether
//! the title ships a DLL of that name. Function-level exceptions are the Core's export table.

use std::sync::atomic::{AtomicU8, Ordering};

/// Console system modules: they exist only on the console, a PC DLL of the same name has another
/// ABI (`xaudio2_9`), or the Core stands in front of the PC's (`gameinput`), so the host's is never
/// bound directly. Every other module a title
/// doesn't ship is the host's: the API sets, the UCRT and the Windows DLLs. The list grows with each
/// title's import census (`xsemu-core inspect`).
const CONSOLE: &[&str] = &["acphal", "chad", "d3d12_xs", "gameinput", "xapu", "xaudio2_9", "xcrdapi", "xg_xs", "xmem"];

/// The game runtime's module. A title loads it by name and asks it for each API family's table;
/// whose runtime answers is the setting `kernel.gameruntime`.
const GAME_RUNTIME_MODULE: &str = "xgameruntime";

/// Whose game runtime answers the title (setting `kernel.gameruntime`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameRuntime {
    /// The PC's installed runtime (Gaming Services' `System32\xgameruntime.dll`); the Core's own
    /// functions stand in front of it where the console's runtime differs from the PC's.
    Host,
    /// Only the Core's own: the module is a console module, so a load of it fails until the Core
    /// implements it.
    Core,
}

impl GameRuntime {
    /// The setting's choices, in the order of its options.
    pub const OPTIONS: &[&str] = &["host", "core"];

    pub fn from_choice(choice: u32) -> GameRuntime {
        if choice == 1 { GameRuntime::Core } else { GameRuntime::Host }
    }
}

static GAME_RUNTIME: AtomicU8 = AtomicU8::new(0);

/// Sets whose game runtime answers, before the title starts.
pub fn set_game_runtime(runtime: GameRuntime) {
    GAME_RUNTIME.store(runtime as u8, Ordering::Relaxed);
}

pub fn game_runtime() -> GameRuntime {
    GameRuntime::from_choice(u32::from(GAME_RUNTIME.load(Ordering::Relaxed)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    /// The title ships the module in its folder; the loader maps the title's copy.
    Title,
    /// The host's Windows serves it.
    Host,
    /// A console system module: the Core implements it, or the import traps.
    Console,
}

/// The source of `module` (any case, with or without `.dll`). `shipped` says whether the title's
/// folder holds a DLL of that name; the title's copy wins over the host's.
pub fn source(module: &str, shipped: bool) -> Source {
    source_with(module, shipped, game_runtime())
}

fn source_with(module: &str, shipped: bool, runtime: GameRuntime) -> Source {
    if shipped {
        return Source::Title;
    }
    let m = module.to_ascii_lowercase();
    let m = m.strip_suffix(".dll").unwrap_or(&m);
    let console = CONSOLE.contains(&m) || (m == GAME_RUNTIME_MODULE && runtime == GameRuntime::Core);
    if console { Source::Console } else { Source::Host }
}

/// Whether `module` is a bare file name. A name with a directory or drive in it would make the
/// host load that file instead of searching System32, so it never reaches the host.
pub fn is_bare_name(module: &str) -> bool {
    !module.is_empty() && !module.contains(['\\', '/', ':'])
}

/// `module` as a lower-case file name: Windows appends `.dll` when an import names none.
pub fn file_name(module: &str) -> String {
    let m = module.to_ascii_lowercase();
    if m.ends_with(".dll") { m } else { m + ".dll" }
}

/// The DLLs in the title's folder by lower-case file name, with their paths. Only the folder's root:
/// titles ship their DLLs beside the executable.
pub fn shipped_dlls(folder: &std::path::Path) -> std::io::Result<std::collections::HashMap<String, std::path::PathBuf>> {
    let mut found = std::collections::HashMap::new();
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.ends_with(".dll") && entry.file_type()?.is_file() {
            found.insert(name, entry.path());
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reference_census_modules_land_where_the_census_says() {
        let host = [
            "api-ms-win-core-file-l1-1-0.dll",
            "api-ms-win-crt-math-l1-1-0.dll",
            "ext-ms-win-rtcore-ntuser-window-l1-1-0.dll",
            "advapi32.dll",
            "bcrypt.dll",
            "winhttp.dll",
            "ws2_32.dll",
            "mfplat.dll",
            "mfreadwrite.dll",
            "kernel32.dll",
            "crypt32.dll",
            "oleaut32.dll",
            "ntdll.dll",
        ];
        for m in host {
            assert_eq!(source(m, false), Source::Host, "{m}");
        }
        for m in
            ["xmem.dll", "d3d12_xs.dll", "xg_xs.dll", "xcrdapi.dll", "acphal.dll", "xapu.dll", "chad.dll", "gameinput.dll", "XAudio2_9.dll"]
        {
            assert_eq!(source(m, false), Source::Console, "{m}");
        }
        assert_eq!(source("MSVCP140.dll", false), Source::Host);
        assert_eq!(source("msvcp140.dll", true), Source::Title, "the title's own runtime wins");
        assert_eq!(source("libhttpclient.gdk.dll", true), Source::Title);
        assert_eq!(source("libhttpclient.gdk.dll", false), Source::Host, "not shipped: the host's, which lacks it, so it traps");
    }

    #[test]
    fn the_game_runtime_is_the_pcs_or_the_cores_by_the_setting() {
        assert_eq!(source_with("XGameRuntime.dll", false, GameRuntime::Host), Source::Host);
        assert_eq!(source_with("xgameruntime", false, GameRuntime::Core), Source::Console);
        assert_eq!(source_with("xgameruntime.dll", true, GameRuntime::Core), Source::Title, "a title's own copy still wins");
        assert_eq!(source_with("xmem.dll", false, GameRuntime::Host), Source::Console);
        assert_eq!(GameRuntime::from_choice(0), GameRuntime::Host);
        assert_eq!(GameRuntime::from_choice(1), GameRuntime::Core);
        assert_eq!(GameRuntime::OPTIONS[GameRuntime::Core as usize], "core");
        assert_eq!(game_runtime(), GameRuntime::Host, "the PC's runtime unless the setting says otherwise");
    }

    #[test]
    fn only_bare_names_go_to_the_host_and_every_name_has_its_dll_suffix() {
        for bad in [r"C:\temp\payload.dll", r"\\server\share\x.dll", r"..\x.dll", "dir/x.dll", "c:x.dll", ""] {
            assert!(!is_bare_name(bad), "{bad}");
        }
        assert!(is_bare_name("api-ms-win-core-file-l1-1-0.dll") && is_bare_name("libhttpclient.gdk.dll"));
        assert_eq!(file_name("MSVCP140"), "msvcp140.dll");
        assert_eq!(file_name("msvcp140.DLL"), "msvcp140.dll");
    }

    #[test]
    fn shipped_dlls_are_the_dll_files_in_the_folder_root() {
        let dir = std::env::temp_dir().join(format!("xsemu-shipped-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub.dll")).unwrap();
        std::fs::create_dir_all(dir.join("Redist")).unwrap();
        for f in ["MSVCP140.dll", "Game.exe", "Redist/inner.dll", "notes.dll.txt"] {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        let found = shipped_dlls(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, [("msvcp140.dll".to_owned(), dir.join("MSVCP140.dll"))].into());
    }
}
