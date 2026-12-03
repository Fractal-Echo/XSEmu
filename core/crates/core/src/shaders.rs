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

/// Largest `.xsp` file read: a captured pipeline's blocks are at most 1 MiB each.
const MAX_PIPELINE_FILE: u64 = 16 << 20;

/// Adds a file: a serialized pipeline captured by `gpu.capture_shaders` (`.xsp`), or any other file scanned for
/// containers.
fn scan(census: &mut Census, p: &Path) -> Result<(), String> {
    if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("xsp")) {
        let size = std::fs::metadata(p).map_err(|e| format!("{}: {e}", p.display()))?.len();
        if size > MAX_PIPELINE_FILE {
            census.pipeline_unread("a file over 16 MiB, not read");
            return Ok(());
        }
        let file = std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
        census.add_pipeline(&file, xsemu_gpu::xs::capture::programs);
        return Ok(());
    }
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

    #[test]
    fn captured_serialized_pipelines_are_counted_with_the_containers() {
        use xsemu_gpu::xs::capture::Pipeline;
        let words = |w: &[u32]| w.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>();
        let registers = words(&[0, 0, 0, 8 | 8 << 16, 1, 0x402C_0343, 0x1_0D8A]);
        let metadata = words(&[0x403, 0, 0, 0, 0, 0, 0x43, 0, 0, 0, 0, 0, 0, 0]);
        let code = words(&[0xBF81_0000]);
        let file = Pipeline::Compute { registers: &registers, metadata: &metadata, code: &code }.encode();
        let dir = std::env::temp_dir().join(format!("xsemu-shaders-xsp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.xsp"), &file).unwrap();
        std::fs::write(dir.join("again.xsp"), &file).unwrap();
        std::fs::write(dir.join("cut.xsp"), &file[..file.len() - 1]).unwrap();
        let short = Pipeline::Compute { registers: &registers[..20], metadata: &metadata, code: &code };
        std::fs::write(dir.join("short.xsp"), short.encode()).unwrap();
        std::fs::File::create(dir.join("big.xsp")).unwrap().set_len(MAX_PIPELINE_FILE + 1).unwrap();
        let report = run(std::slice::from_ref(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
        let report = report.unwrap();
        assert!(report.starts_with("files 5\ncontainers 0 (0 duplicates)"), "{report}");
        assert!(report.contains("serialized pipelines 4 (1 duplicates), parsed 1, failed 3; new programs in them 1"), "{report}");
        let failed = "serialized pipelines failed: a file over n MiB, not read 1, registers of n bytes, not n 1, the file: a cut block 1";
        assert!(report.contains(failed), "{report}");
        assert!(report.contains("native programs: cs w64 1"), "{report}");
        assert!(report.contains("translated: 1 of 1 native programs"), "{report}");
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
