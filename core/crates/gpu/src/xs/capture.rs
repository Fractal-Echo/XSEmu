//! `gpu.capture_shaders` (diagnostics, off by default): each distinct shader container the title
//! hands to pipeline creation is written to a folder on the PC running it, named by the container's
//! own hash, so `xsemu-core shaders` can count the programs a title only makes as it runs (ones it
//! loads from its data, which a scan of its binaries doesn't see). A container that can't be written
//! is logged once. Plain Rust.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

struct Capture {
    folder: PathBuf,
    seen: HashSet<String>,
    failed: bool,
}

static CAPTURE: Mutex<Option<Capture>> = Mutex::new(None);

/// Captures into `folder` from now on (made if missing), or stops with `None`.
pub fn set_folder(folder: Option<PathBuf>) -> std::io::Result<()> {
    let _scope = owner_scope(Owner::TitleGraphics);
    let capture = match folder {
        Some(folder) => {
            std::fs::create_dir_all(&folder)?;
            Some(Capture { folder, seen: HashSet::new(), failed: false })
        }
        None => None,
    };
    *CAPTURE.lock().unwrap_or_else(|e| e.into_inner()) = capture;
    Ok(())
}

/// Writes `container` to the capture folder, once per distinct container, while capturing.
pub fn capture(container: &[u8]) {
    let _scope = owner_scope(Owner::TitleGraphics);
    let mut guard = CAPTURE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = guard.as_mut() else { return };
    let name = name(container);
    if !c.seen.insert(name.clone()) {
        return;
    }
    if let Err(e) = std::fs::write(c.folder.join(format!("{name}.dxbc")), container)
        && !std::mem::replace(&mut c.failed, true)
    {
        eprintln!("xsemu-core: gpu.capture_shaders: writing a container: {e}");
    }
}

/// A container's file name: its own hash (the 16 bytes after `DXBC`), or for one too short to hold
/// one, its length and an FNV-1a hash of its bytes.
fn name(container: &[u8]) -> String {
    match container.get(4..20) {
        Some(h) => h.iter().map(|b| format!("{b:02x}")).collect(),
        None => {
            let h = container.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
            format!("short-{}-{h:016x}", container.len())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_distinct_container_is_written_once() {
        let folder = std::env::temp_dir().join(format!("xsemu-capture-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        set_folder(Some(folder.clone())).unwrap();
        let mut a = b"DXBC".to_vec();
        a.extend(1..=16u8);
        a.extend(b"rest of a");
        let mut b = a.clone();
        b[4] = 0xFF;
        for c in [&a[..], &b[..], &a[..], b"DXB"] {
            capture(c);
        }
        set_folder(None).unwrap();
        capture(&a);
        let mut files: Vec<String> = std::fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        files.sort();
        assert_eq!(files.len(), 3, "{files:?}");
        assert_eq!(files[0], "0102030405060708090a0b0c0d0e0f10.dxbc");
        assert!(files[2].starts_with("short-3-"), "{files:?}");
        assert_eq!(std::fs::read(folder.join(&files[0])).unwrap(), a);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
