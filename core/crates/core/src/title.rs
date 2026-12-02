//! The title's address space, taken when the process starts. `run` reserves the image range of the
//! executable the game folder's package starts, before the window, the pipe and the GPU driver
//! exist, so nothing else can sit where the title expects its image. Phase 2 only holds the
//! reservation; the kernel maps the title into it in Phase 3.

use std::io::Read;
use std::path::Path;

use xsemu_loader::map::{Reserved, reserve};
use xsemu_loader::{Package, Pe};

const HEADER_BYTES: u64 = 64 * 1024;

/// The executable's headers: the first 64 KiB, or the whole file when its headers are larger.
fn headers(exe: &Path) -> Result<Pe, String> {
    let mut first = Vec::new();
    let mut f = std::fs::File::open(exe).map_err(|e| e.to_string())?;
    f.by_ref().take(HEADER_BYTES).read_to_end(&mut first).map_err(|e| e.to_string())?;
    match Pe::parse(&first) {
        Err(xsemu_loader::Error::Truncated(_)) => Pe::parse(&std::fs::read(exe).map_err(|e| e.to_string())?).map_err(|e| e.to_string()),
        other => other.map_err(|e| e.to_string()),
    }
}

/// Reserves the title's image range and says what happened on stderr. A folder without a package
/// isn't an error yet: Phase 2 runs the harness either way.
pub fn reserve_early(game: &Path) -> Option<Reserved> {
    let attempt = || -> Result<Reserved, String> {
        let package = Package::open(game).map_err(|e| e.to_string())?;
        let pe = headers(&package.exe).map_err(|e| format!("{}: {e}", package.exe.display()))?;
        reserve(&pe).map_err(|e| e.to_string())
    };
    match attempt() {
        Ok(r) => {
            let place = if r.at_preferred_base { "its preferred base" } else { "a new base: the preferred one is taken" };
            eprintln!("xsemu-core: title image reserved at 0x{:x} (0x{:x} bytes), {place}", r.base(), r.len());
            Some(r)
        }
        Err(e) => {
            eprintln!("xsemu-core: no title image reserved: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_title_folder_reserves_its_image_range() {
        let dir = std::env::temp_dir().join(format!("xsemu-title-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(std::env::current_exe().unwrap(), dir.join("Game.exe")).unwrap();
        std::fs::write(dir.join("MicrosoftGame.config"), r#"<Executable Name="Game.exe"/>"#).unwrap();
        let reserved = super::reserve_early(&dir);
        let nothing = super::reserve_early(&dir.join("missing"));
        std::fs::remove_dir_all(&dir).unwrap();
        let reserved = reserved.unwrap();
        assert!(!reserved.is_empty() && reserved.base().is_multiple_of(0x10000));
        assert!(nothing.is_none());
    }
}
