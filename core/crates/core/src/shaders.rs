//! `xsemu-core shaders`: the shader census over files and folders. Prints counts only, never a shader's bytes, name or
//! hash, so it can run over a title's files on the PC and its output can leave the PC.

use std::path::{Path, PathBuf};

use xsemu_shader::census::Census;
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

pub fn run(paths: &[PathBuf]) -> Result<String, String> {
    let _owner = owner_scope(Owner::ShaderCache);
    let mut census = Census::default();
    let mut files = 0u64;
    for path in paths {
        let mut stack = vec![path.clone()];
        while let Some(p) = stack.pop() {
            let link = std::fs::symlink_metadata(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            let meta = std::fs::metadata(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            if meta.is_dir() {
                // A linked folder could lead back to one being scanned; only the folders given are followed.
                if link.is_symlink() && p != *path {
                    continue;
                }
                let entries = std::fs::read_dir(&p).map_err(|e| format!("{}: {e}", p.display()))?;
                stack.extend(entries.filter_map(|e| e.ok().map(|e| e.path())));
            } else {
                scan(&mut census, &p)?;
                files += 1;
            }
        }
    }
    Ok(format!("files {files}\n{census}"))
}

fn scan(census: &mut Census, p: &Path) -> Result<(), String> {
    let file = std::fs::File::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
    census.scan_reader(std::io::BufReader::new(file)).map_err(|e| format!("{}: {e}", p.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_without_shaders_counts_nothing() {
        let dir = std::env::temp_dir().join(format!("xsemu-shaders-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.bin"), b"no containers here, only DXBC as text").unwrap();
        std::fs::write(dir.join("sub").join("b.bin"), [0u8; 64]).unwrap();
        let report = run(std::slice::from_ref(&dir)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(report.starts_with("files 2\ncontainers 0 (0 duplicates), parsed 0, failed 0"), "{report}");
        assert!(run(&[dir]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_linking_back_to_itself_is_scanned_once() {
        let dir = std::env::temp_dir().join(format!("xsemu-shaders-loop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.bin"), [0u8; 8]).unwrap();
        std::os::unix::fs::symlink(&dir, dir.join("again")).unwrap();
        let report = run(std::slice::from_ref(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(report.unwrap().starts_with("files 1\n"));
    }
}
