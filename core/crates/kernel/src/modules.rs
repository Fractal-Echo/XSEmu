//! Where an imported module's functions come from, decided by the module's name alone and whether
//! the title ships a DLL of that name. Function-level exceptions are the Core's export table.

/// Console system modules: they exist only on the console, or a PC DLL of the same name has another
/// ABI (`xaudio2_9`, `gameinput`, and `xgameruntime`, which a title loads by name and asks for
/// its API table), so the host's never stands in for them. Every other module a title
/// doesn't ship is the host's: the API sets, the UCRT and the Windows DLLs. The list grows with each
/// title's import census (`xsemu-core inspect`).
const CONSOLE: &[&str] = &["acphal", "chad", "d3d12_xs", "gameinput", "xapu", "xaudio2_9", "xcrdapi", "xg_xs", "xgameruntime", "xmem"];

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
    if shipped {
        return Source::Title;
    }
    let m = module.to_ascii_lowercase();
    let m = m.strip_suffix(".dll").unwrap_or(&m);
    if CONSOLE.contains(&m) { Source::Console } else { Source::Host }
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
        for m in [
            "xmem.dll",
            "d3d12_xs.dll",
            "xg_xs.dll",
            "xcrdapi.dll",
            "acphal.dll",
            "xapu.dll",
            "chad.dll",
            "gameinput.dll",
            "XAudio2_9.dll",
            "XGameRuntime.dll",
        ] {
            assert_eq!(source(m, false), Source::Console, "{m}");
        }
        assert_eq!(source("MSVCP140.dll", false), Source::Host);
        assert_eq!(source("msvcp140.dll", true), Source::Title, "the title's own runtime wins");
        assert_eq!(source("libhttpclient.gdk.dll", true), Source::Title);
        assert_eq!(source("libhttpclient.gdk.dll", false), Source::Host, "not shipped: the host's, which lacks it, so it traps");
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
