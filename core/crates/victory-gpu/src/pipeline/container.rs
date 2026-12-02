//! The bytes of a shader container, kept in memory or, with
//! `VICTORY_CONTAINERS_LEAN` (on unless `0`), in a file until a pipeline
//! needs them.
//!
//! The title passes a container with each pipeline it creates, and
//! [`super::shader`] keeps one copy per content. Run 81 kept 19,126 of them
//! (188 MB) and translated 2,704: the title creates some 60,000 pipelines and
//! draws with a few thousand, so most containers are never read again. Any of
//! them may still be, though: a pipeline is made when a draw first wants it,
//! which may be an hour into the run, or ahead of it from the pipeline
//! library's list, and then its containers are translated, linked (a mesh
//! program's pixel signature), read for the programs they hold
//! (`crate::picked`), and written to the pipeline book.
//!
//! So with the switch on a container that is not a compute program's is
//! written to a file of its own at creation, and the process keeps its full
//! hash, its length and where it lies in the file. The first read brings the
//! bytes back for good (a container that is read once is the one a pipeline
//! uses, and is read again for its twin under the sample mask, for the mesh
//! link and for the book), and checks them against the hash. The file is a
//! temporary one in the system's temporary folder (refused, and the
//! containers kept in memory, when that folder lies in the source tree:
//! `victory_core::ensure_outside_repo`), deleted when its handle is closed
//! (at the latest when the process ends, however it ends), and Windows keeps a temporary file's pages
//! in its cache rather than writing them out while memory lasts: what was
//! committed private memory of the process becomes file pages the system can
//! drop or write out when it needs the room.
//!
//! Compute programs' containers stay in memory: every pipeline the title
//! creates with one has its bytes read again at creation, for program names
//! (`make::left_out`, `make::long_compute`) and for the structure
//! builder's spilled tables (`super::of_builder`), and reading them back from
//! the file each time would cost more than they hold.
//!
//! The bytes are not left where the title holds them (its address, checked
//! by hash when read back): nothing says the title keeps a container once
//! the pipeline is created (on PC the bytecode may be freed at once), and a
//! container whose bytes are gone could not be translated at all. A file the
//! process alone holds is there for as long as the process.
//!
//! With the switch at `0` every container is kept in memory, as before.

use std::borrow::Cow;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

/// For the memory census: containers written to the file and their bytes,
/// and how many of them were read back.
static SPILLED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Containers in the file, their bytes, and how many were read back.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn spilled() -> [u64; 3] {
    SPILLED.each_ref().map(|c| c.load(Relaxed))
}

/// A shader container's bytes, shared by a shader and its twin under the
/// sample mask while the switch is on.
pub(crate) struct Container {
    /// Its BLAKE3: the shader table's key, and what bytes read back must have.
    full: [u8; 32],
    len: usize,
    /// The bytes, once in memory: from the start when they are not put in
    /// the file, else from the first read on.
    here: OnceLock<Box<[u8]>>,
    /// Where they lie in the file.
    at: Option<u64>,
}

/// Whether a container of `stage` leaves memory with the switch on: all but
/// compute programs, whose bytes every creation of their pipelines reads.
pub(crate) fn leaves_memory(stage: &str) -> bool {
    stage != "compute"
}

/// `VICTORY_CONTAINERS_LEAN` (on unless `0`).
fn lean() -> bool {
    #[cfg(windows)]
    {
        crate::toggled!("VICTORY_CONTAINERS_LEAN")
    }
    #[cfg(not(windows))]
    {
        false
    }
}

impl Container {
    /// A container of `stage` with `bytes`, whose BLAKE3 is `full`; in the
    /// file if the switch is on, the stage's may leave memory and the write
    /// succeeds, else in memory.
    pub(crate) fn new(stage: &str, bytes: &[u8], full: [u8; 32]) -> Arc<Container> {
        let at = (lean() && leaves_memory(stage)).then(|| file().and_then(|f| put(f, bytes))).flatten();
        let here = OnceLock::new();
        match at {
            Some(_) => {
                SPILLED[0].fetch_add(1, Relaxed);
                SPILLED[1].fetch_add(bytes.len() as u64, Relaxed);
            }
            None => {
                let _ = here.set(bytes.into());
                super::KEPT[1].fetch_add(bytes.len() as u64, Relaxed);
            }
        }
        Arc::new(Container { full, len: bytes.len(), here, at })
    }

    /// A container held in memory, not counted with the title's: a test's.
    #[cfg(test)]
    pub(crate) fn here(bytes: Vec<u8>) -> Arc<Container> {
        let full = *blake3::hash(&bytes).as_bytes();
        Arc::new(Container { full, len: bytes.len(), here: OnceLock::from(bytes.into_boxed_slice()), at: None })
    }

    /// A container said to be in the file where nothing can be read back: a test's.
    #[cfg(test)]
    pub(crate) fn unreadable(len: usize) -> Arc<Container> {
        Arc::new(Container { full: [0; 32], len, here: OnceLock::new(), at: Some(u64::MAX - 1) })
    }

    /// The container for a pixel shader's twin under the sample mask: this
    /// one with the switch on, a copy of its bytes (as before) without.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn for_twin(self: &Arc<Self>) -> Arc<Container> {
        if lean() {
            self.clone()
        } else {
            Arc::new(Container { full: self.full, len: self.len, here: OnceLock::from(Box::<[u8]>::from(self.bytes())), at: None })
        }
    }

    /// The bytes, read back from the file (and kept from then on) the first
    /// time they are asked for. Bytes that cannot be read back or do not
    /// have the container's hash are said in the log and are empty: the
    /// container then does not parse, and its pipelines' draws are skipped
    /// as an untranslatable shader's are.
    pub(crate) fn bytes(&self) -> &[u8] {
        self.here.get_or_init(|| {
            let back = self.read_back().unwrap_or_default();
            SPILLED[2].fetch_add(1, Relaxed);
            super::KEPT[1].fetch_add(back.len() as u64, Relaxed);
            back.into_boxed_slice()
        })
    }

    /// The bytes for one use, not kept in memory when they are in the file
    /// (the pipeline book writes each container once).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn copy(&self) -> Cow<'_, [u8]> {
        match self.here.get() {
            Some(bytes) => Cow::Borrowed(bytes),
            None => Cow::Owned(self.read_back().unwrap_or_default()),
        }
    }

    fn read_back(&self) -> Option<Vec<u8>> {
        let at = self.at?;
        let back = file().and_then(|f| get(f, at, self.len, &self.full));
        if back.is_none() {
            tracing::warn!(
                hash = %blake3::Hash::from_bytes(self.full).to_hex(),
                at,
                len = self.len,
                "shader container could not be read back from its file (VICTORY_CONTAINERS_LEAN); its pipelines' draws are dropped"
            );
        }
        back
    }

    /// Its BLAKE3.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn full(&self) -> &[u8; 32] {
        &self.full
    }

    /// Its length in bytes, wherever the bytes are.
    pub(crate) fn len(&self) -> usize {
        self.len
    }
}

/// The file containers are put in, and where its end is.
pub(crate) struct Spill<F> {
    file: F,
    end: u64,
}

/// The file, made on first use; `None` (said once) when no temporary file
/// can be made outside the source tree, and then every container stays in
/// memory.
fn file() -> Option<&'static Mutex<Spill<std::fs::File>>> {
    static FILE: OnceLock<Option<Mutex<Spill<std::fs::File>>>> = OnceLock::new();
    FILE.get_or_init(|| {
        let dir = std::env::temp_dir();
        if let Err(error) = victory_pipeline::ensure_outside_repo(&dir) {
            tracing::warn!(%error, "no file for shader containers (VICTORY_CONTAINERS_LEAN): they stay in memory");
            return None;
        }
        match tempfile::tempfile_in(&dir) {
            Ok(file) => Some(Mutex::new(Spill { file, end: 0 })),
            Err(error) => {
                tracing::warn!(%error, "no file for shader containers (VICTORY_CONTAINERS_LEAN): they stay in memory");
                None
            }
        }
    })
    .as_ref()
}

/// Writes `bytes` at the end of the file; where, or `None` when the write
/// fails (said once; the end stays where it was, so a torn write is written
/// over by the next).
pub(crate) fn put<F: Write + Seek>(spill: &Mutex<Spill<F>>, bytes: &[u8]) -> Option<u64> {
    let mut s = spill.lock().unwrap_or_else(|e| e.into_inner());
    let at = s.end;
    let written = s.file.seek(SeekFrom::Start(at)).and_then(|_| s.file.write_all(bytes));
    match written {
        Ok(()) => {
            s.end = at + bytes.len() as u64;
            Some(at)
        }
        Err(error) => {
            static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(%error, "a shader container could not be written to its file (VICTORY_CONTAINERS_LEAN): kept in memory");
            }
            None
        }
    }
}

/// The `len` bytes at `at` in the file, if they can be read and their
/// BLAKE3 is `full`.
pub(crate) fn get<F: Read + Seek>(spill: &Mutex<Spill<F>>, at: u64, len: usize, full: &[u8; 32]) -> Option<Vec<u8>> {
    let mut bytes = vec![0; len];
    {
        let mut s = spill.lock().unwrap_or_else(|e| e.into_inner());
        if at.checked_add(len as u64)? > s.end {
            return None;
        }
        s.file.seek(SeekFrom::Start(at)).ok()?;
        s.file.read_exact(&mut bytes).ok()?;
    }
    (blake3::hash(&bytes).as_bytes() == full).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn spill() -> Mutex<Spill<Cursor<Vec<u8>>>> {
        Mutex::new(Spill { file: Cursor::new(Vec::new()), end: 0 })
    }

    fn hash(bytes: &[u8]) -> [u8; 32] {
        *blake3::hash(bytes).as_bytes()
    }

    #[test]
    fn containers_lean_read_back_what_was_put() {
        let s = spill();
        let a = b"DXBC first container".as_slice();
        let b = b"DXBC second, longer container".as_slice();
        let at_a = put(&s, a).unwrap();
        let at_b = put(&s, b).unwrap();
        assert_eq!((at_a, at_b), (0, a.len() as u64));
        assert_eq!(get(&s, at_b, b.len(), &hash(b)).as_deref(), Some(b));
        assert_eq!(get(&s, at_a, a.len(), &hash(a)).as_deref(), Some(a));
    }

    #[test]
    fn containers_lean_refuse_bytes_without_their_hash() {
        let s = spill();
        let a = b"DXBC container".as_slice();
        let at = put(&s, a).unwrap();
        s.lock().unwrap().file.get_mut()[3] ^= 1;
        assert_eq!(get(&s, at, a.len(), &hash(a)), None, "changed bytes are not handed out");
        assert_eq!(get(&s, at + 1, a.len(), &hash(a)), None, "nor bytes past the end");
    }

    #[test]
    fn containers_lean_a_failed_write_leaves_the_end() {
        struct Full(Cursor<Vec<u8>>, usize);
        impl Write for Full {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                if self.0.get_ref().len() + b.len() > self.1 {
                    return Err(std::io::Error::other("full"));
                }
                self.0.write(b)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl Seek for Full {
            fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
                self.0.seek(to)
            }
        }
        let s = Mutex::new(Spill { file: Full(Cursor::new(Vec::new()), 8), end: 0 });
        assert_eq!(put(&s, b"1234"), Some(0));
        assert_eq!(put(&s, b"too long"), None);
        assert_eq!(s.lock().unwrap().end, 4);
        assert_eq!(put(&s, b"5678"), Some(4));
    }

    #[test]
    fn containers_lean_a_title_container_reads_back_whole() {
        // With the switch on (the default) a pixel container goes to the file; either way its
        // bytes, its copy for the book and its twin's are the title's.
        let bytes = b"DXBC containers lean: a pixel container".to_vec();
        let c = Container::new("pixel", &bytes, hash(&bytes));
        assert_eq!(c.len(), bytes.len());
        assert_eq!(c.full(), &hash(&bytes));
        assert_eq!(c.copy().as_ref(), bytes.as_slice());
        assert_eq!(c.bytes(), bytes.as_slice());
        assert_eq!(c.for_twin().bytes(), bytes.as_slice());
    }

    #[test]
    fn containers_lean_keep_compute_programs_in_memory() {
        assert!(!leaves_memory("compute"));
        for stage in ["vertex", "pixel", "domain", "hull", "geometry", "amplification", "mesh"] {
            assert!(leaves_memory(stage), "{stage}");
        }
    }
}
