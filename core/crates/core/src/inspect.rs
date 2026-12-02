//! `xsemu-core inspect <exe>`: what the loader makes of a title's executable, without running it.
//! Maps the image in a buffer at its preferred base and binds nothing yet (the kernel's export
//! tables come in Phase 3), so the census lists every import the title needs.

use std::fmt::Write as _;
use std::path::Path;

use xsemu_loader::{Binding, Import, Loaded, Pe, Resolver};

struct NoKernel;

impl Resolver for NoKernel {
    fn resolve(&self, _: &Import, _: usize) -> Binding {
        Binding::Trap(0)
    }
}

pub fn run(path: &Path) -> Result<String, String> {
    let file = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    report(&file).map_err(|e| format!("{}: {e}", path.display()))
}

fn report(file: &[u8]) -> Result<String, xsemu_loader::Error> {
    let pe = Pe::parse(file)?;
    let mut image = vec![0; pe.size_of_image as usize];
    let loaded = xsemu_loader::load(&pe, file, &mut image, pe.image_base, &NoKernel)?;
    Ok(describe(&pe, &loaded))
}

fn describe(pe: &Pe, l: &Loaded) -> String {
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
    s
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_file_that_isnt_an_image_is_named_in_the_error() {
        let dir = std::env::temp_dir().join(format!("xsemu-inspect-{}", std::process::id()));
        std::fs::write(&dir, b"not an image").unwrap();
        let err = super::run(&dir).unwrap_err();
        std::fs::remove_file(&dir).unwrap();
        assert!(err.contains("not a PE image"), "{err}");
    }

    #[cfg(windows)]
    #[test]
    fn this_executable_inspects_and_its_imports_are_listed() {
        let exe = std::env::current_exe().unwrap();
        let out = super::run(&exe).unwrap();
        assert!(out.contains("kernel32.dll"), "{out}");
        assert!(out.contains("relocatable"), "{out}");
    }
}
