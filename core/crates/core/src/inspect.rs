//! `xsemu-core inspect [--map] <exe | game folder>`: what the loader makes of a title, without
//! running it. Given a folder, it reads the package's `MicrosoftGame.config` first and inspects the
//! executable the title starts with. The image is laid out in a buffer at its preferred base, or
//! with `--map` (Windows) mapped into this process as a title would be: at its base, with section
//! protections and its unwind table. Imports are bound by the kernel's binder: the census lists the
//! ones that trap, a line says where every import went (the Core, the title's DLLs, the host, a
//! trap), and the DLLs of the title's folder that its imports needed are listed with their bases
//! (laid out at their preferred bases, or with `--map` mapped and bound in turn).

use std::fmt::Write as _;
use std::path::Path;

use xsemu_kernel::{Binder, TitleDlls};
use xsemu_loader::{Loaded, Package, Pe};

pub fn run(path: &Path, map: bool) -> Result<String, String> {
    let mut out = String::new();
    let exe = if path.is_dir() {
        let p = Package::open(path).map_err(|e| e.to_string())?;
        let _ = writeln!(out, "package: {} {} ({})", p.identity, p.version, p.display_name);
        let _ = writeln!(out, "executables: {}", p.executables.join(", "));
        let _ = writeln!(out, "starts: {}", p.exe.strip_prefix(path).unwrap_or(&p.exe).display());
        p.exe
    } else {
        path.to_owned()
    };
    let file = std::fs::read(&exe).map_err(|e| format!("{}: {e}", exe.display()))?;
    let folder = exe.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    out.push_str(&report(&file, map, folder).map_err(|e| format!("{}: {e}", exe.display()))?);
    Ok(out)
}

fn report(file: &[u8], map: bool, folder: &Path) -> Result<String, xsemu_loader::Error> {
    let pe = Pe::parse(file)?;
    if map {
        return mapped(&pe, file, folder);
    }
    // Laid out in a buffer, the image never runs: traps need no code behind them.
    let title = TitleDlls::laid_out(folder).map_err(|e| xsemu_loader::Error::Os(format!("{}: {e}", folder.display())))?;
    let binder = Binder::new(xsemu_kernel::core_exports(), title, host_lookup(), Box::new(|_| 0));
    let mut image = vec![0; pe.size_of_image as usize];
    let loaded = xsemu_loader::load(&pe, file, &mut image, pe.image_base, &binder)?;
    Ok(describe(&pe, &loaded, &binder))
}

#[cfg(windows)]
fn host_lookup() -> xsemu_kernel::HostLookup {
    xsemu_kernel::host::lookup
}

#[cfg(not(windows))]
fn host_lookup() -> xsemu_kernel::HostLookup {
    |_, _| None
}

#[cfg(windows)]
fn mapped(pe: &Pe, file: &[u8], folder: &Path) -> Result<String, xsemu_loader::Error> {
    let title = TitleDlls::mapped(folder).map_err(|e| xsemu_loader::Error::Os(format!("{}: {e}", folder.display())))?;
    let binder = Binder::live(xsemu_kernel::core_exports(), title);
    let m = xsemu_loader::map::map(pe, file, &binder)?;
    let place = if m.at_preferred_base { "its preferred base" } else { "a new base: the preferred one is taken" };
    let mut s = format!("mapped: at 0x{:x}, {place}; sections protected; {} unwind entries registered\n", m.loaded.base, m.unwind_entries);
    s.push_str(&describe(pe, &m.loaded, &binder));
    Ok(s)
}

#[cfg(not(windows))]
fn mapped(_: &Pe, _: &[u8], _: &Path) -> Result<String, xsemu_loader::Error> {
    Err(xsemu_loader::Error::Os("--map runs on Windows only".into()))
}

fn describe(pe: &Pe, l: &Loaded, binder: &Binder) -> String {
    let mut s = String::new();
    let kind = if pe.is_dll() { "DLL" } else { "executable" };
    let _ = writeln!(s, "image: PE32+ x64 {kind}, base 0x{:x}, size 0x{:x}, subsystem {}", pe.image_base, pe.size_of_image, pe.subsystem);
    match l.entry {
        Some(e) => _ = writeln!(s, "entry: +0x{:x}", e - l.base),
        None => _ = writeln!(s, "entry: none"),
    }
    let _ = writeln!(s, "stack: reserve 0x{:x}, commit 0x{:x}", pe.stack_reserve, pe.stack_commit);
    let _ = writeln!(s, "sections: {}", pe.sections.len());
    for sec in &pe.sections {
        let _ = writeln!(s, "  {:<8} +0x{:08x} 0x{:08x} {}", sec.name, sec.virtual_address, sec.span(), sec.protection());
    }
    let r = &l.relocations;
    let movable = if pe.relocatable() { "relocatable" } else { "fixed at its base" };
    let _ = writeln!(s, "relocations: {} in {} blocks, {movable}", r.entries, r.blocks);
    match &l.tls {
        Some(t) => {
            let _ = writeln!(
                s,
                "tls: template 0x{:x} bytes, zero fill 0x{:x}, {} callbacks",
                t.raw_data.end - t.raw_data.start,
                t.zero_fill,
                t.callbacks.len()
            );
        }
        None => _ = writeln!(s, "tls: none"),
    }
    s.push_str(&l.census.to_string());
    let _ = writeln!(s, "{}", binder.tally());
    for (dll, at) in binder.title().loaded() {
        match at {
            Ok(base) => _ = writeln!(s, "title dll: {dll} at 0x{base:x}"),
            Err(e) => _ = writeln!(s, "title dll: {dll} failed: {e}"),
        }
    }
    s
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_file_that_isnt_an_image_is_named_in_the_error() {
        let dir = std::env::temp_dir().join(format!("xsemu-inspect-{}", std::process::id()));
        std::fs::write(&dir, b"not an image").unwrap();
        let err = super::run(&dir, false).unwrap_err();
        std::fs::remove_file(&dir).unwrap();
        assert!(err.contains("not a PE image"), "{err}");
    }

    #[test]
    fn a_game_folder_is_inspected_through_its_package() {
        let dir = std::env::temp_dir().join(format!("xsemu-inspect-pkg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("MicrosoftGame.config"), r#"<Identity Name="T" Version="1.0"/><Executable Name="T.exe"/>"#).unwrap();
        std::fs::write(dir.join("T.exe"), b"MZ").unwrap();
        let err = super::run(&dir, false).unwrap_err();
        std::fs::write(dir.join("MicrosoftGame.config"), "<Game/>").unwrap();
        let none = super::run(&dir, false).unwrap_err();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(err.contains("T.exe: truncated"), "{err}");
        assert!(none.contains("names no executable"), "{none}");
    }

    #[cfg(windows)]
    #[test]
    fn this_executable_maps_as_a_title_would() {
        let exe = std::env::current_exe().unwrap();
        let out = super::run(&exe, true).unwrap();
        assert!(out.starts_with("mapped: at 0x") && out.contains("unwind entries registered"), "{out}");
    }

    #[cfg(windows)]
    #[test]
    fn this_executable_inspects_and_its_imports_are_listed() {
        let exe = std::env::current_exe().unwrap();
        let out = super::run(&exe, false).unwrap();
        assert!(out.contains("kernel32.dll"), "{out}");
        assert!(out.contains("relocatable"), "{out}");
        assert!(out.contains("bound: ") && out.contains("host Windows"), "the host's own DLLs bind to the host: {out}");
    }
}
