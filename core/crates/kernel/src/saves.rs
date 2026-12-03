//! The title's saves (`XGameSave`), kept by the Core in the title's save folder in the sandbox, in
//! the layout the launcher's Saves page reads (docs/launcher-saves.md). A provider's folder is
//! `<save folder>\gamesave\<SCID>`, and each container in it is a folder whose `b\~xclsave.current`
//! names its committed snapshot, `b\~xclsave.0` or `b\~xclsave.1`. A snapshot holds `display` (the
//! display name, UTF-8) and `b\<blob>` for each blob, names percent-encoded. An update writes the
//! other snapshot whole, then switches the marker, so a crash leaves the last commit standing.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What one provider (a title, a user, a SCID) may store.
pub const QUOTA: u64 = 256 << 20;
/// What one update may write.
pub const MAX_UPDATE: u64 = 16 << 20;
pub const MAX_CONTAINER_NAME: usize = 256;
pub const MAX_DISPLAY_NAME: usize = 128;

const MARKER: &str = "~xclsave.current";
const SLOTS: [&str; 2] = ["~xclsave.0", "~xclsave.1"];
const STAGED: &str = "~xcltmp.current";

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    InvalidContainerName,
    InvalidBlobName,
    UpdateTooBig,
    QuotaExceeded,
    BlobNotFound,
    Io(io::ErrorKind),
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e.kind())
    }
}

/// A container's committed snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Container {
    pub name: String,
    pub display: String,
    /// Blob names and sizes, by name.
    pub blobs: BTreeMap<String, u64>,
    pub modified: SystemTime,
}

impl Container {
    pub fn total(&self) -> u64 {
        self.blobs.values().sum()
    }
}

/// An update to submit: the blobs to write and delete, and the display name to set.
#[derive(Clone, Debug, Default)]
pub struct Update {
    pub display: Option<String>,
    pub writes: BTreeMap<String, Vec<u8>>,
    pub deletes: Vec<String>,
}

/// The documented container names: a path of letters, digits, `_` and `/`, then a name of
/// letters, digits, `_`, `.` and `-` that neither ends in `.` nor holds `..`.
pub fn valid_container_name(name: &str) -> bool {
    let (path, leaf) = name.rsplit_once('/').unwrap_or(("", name));
    name.len() <= MAX_CONTAINER_NAME
        && path.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '/')
        && !leaf.is_empty()
        && leaf.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
        && !leaf.ends_with('.')
        && !leaf.contains("..")
}

/// A blob name the layout can hold as a file name.
pub fn valid_blob_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('\0') && encode(name).len() <= 255
}

/// A name as a file name: letters, digits, `-`, `_`, `.` and space stay, every other byte is
/// `%XX`, and so are a leading device name's first byte and a trailing `.` or space.
pub fn encode(name: &str) -> String {
    let escape = |b: u8| format!("%{b:02X}");
    let mut out: String = name
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_. ".contains(&b) { char::from(b).to_string() } else { escape(b) })
        .collect();
    if name.is_empty() {
        return out;
    }
    let base = name.split('.').next().unwrap_or("").trim_end_matches(' ').to_ascii_uppercase();
    let numbered = base.len() == 4 && (base.starts_with("COM") || base.starts_with("LPT")) && base.as_bytes()[3].is_ascii_digit();
    let device = ["CON", "PRN", "AUX", "NUL"].contains(&base.as_str()) || numbered;
    if device || name.bytes().all(|b| b == b'.') {
        out.replace_range(..1, &escape(name.as_bytes()[0]));
    }
    if out.ends_with(['.', ' ']) {
        let last = out.pop().map_or(0, |c| c as u8);
        out.push_str(&escape(last));
    }
    out
}

pub fn decode(file: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(file.len());
    let mut rest = file.as_bytes();
    while let Some((&b, tail)) = rest.split_first() {
        if b == b'%' {
            let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            rest = &tail[2..];
        } else {
            bytes.push(b);
            rest = tail;
        }
    }
    String::from_utf8(bytes).ok().filter(|s| !s.contains('\0'))
}

/// One provider's containers.
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: PathBuf) -> Store {
        Store { root }
    }

    fn folder(&self, container: &str) -> PathBuf {
        self.root.join(encode(container))
    }

    /// The committed snapshot's folder, if the container has one.
    fn committed(&self, container: &str) -> Option<PathBuf> {
        let b = self.folder(container).join("b");
        let slot = std::fs::read_to_string(b.join(MARKER)).ok()?;
        SLOTS.contains(&slot.as_str()).then(|| b.join(slot)).filter(|p| p.is_dir())
    }

    pub fn container(&self, name: &str) -> Option<Container> {
        let snapshot = self.committed(name)?;
        let display = std::fs::read_to_string(snapshot.join("display")).unwrap_or_else(|_| name.to_owned());
        let mut blobs = BTreeMap::new();
        let mut modified = std::fs::metadata(&snapshot).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
        for entry in std::fs::read_dir(snapshot.join("b")).ok()?.flatten() {
            let (Some(blob), Ok(meta)) = (entry.file_name().to_str().and_then(decode), entry.metadata()) else { continue };
            if meta.is_file() {
                modified = modified.max(meta.modified().unwrap_or(modified));
                blobs.insert(blob, meta.len());
            }
        }
        Some(Container { name: name.to_owned(), display, blobs, modified })
    }

    /// Every container with a committed snapshot, by name.
    pub fn containers(&self) -> Vec<Container> {
        let Ok(entries) = std::fs::read_dir(&self.root) else { return Vec::new() };
        let mut all: Vec<Container> = entries
            .flatten()
            .filter_map(|e| e.file_name().to_str().and_then(decode))
            .filter(|n| valid_container_name(n))
            .filter_map(|n| self.container(&n))
            .collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        all
    }

    pub fn used(&self) -> u64 {
        self.containers().iter().map(Container::total).sum()
    }

    pub fn read(&self, container: &str, blob: &str) -> Result<Vec<u8>, Error> {
        let snapshot = self.committed(container).ok_or(Error::BlobNotFound)?;
        std::fs::read(snapshot.join("b").join(encode(blob))).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => Error::BlobNotFound,
            k => Error::Io(k),
        })
    }

    /// Writes the update as the container's next snapshot and commits it.
    pub fn submit(&self, container: &str, update: &Update) -> Result<(), Error> {
        if !valid_container_name(container) {
            return Err(Error::InvalidContainerName);
        }
        if update.writes.keys().chain(&update.deletes).any(|b| !valid_blob_name(b)) {
            return Err(Error::InvalidBlobName);
        }
        let written: u64 = update.writes.values().map(|v| v.len() as u64).sum();
        if written > MAX_UPDATE {
            return Err(Error::UpdateTooBig);
        }
        let current = self.container(container);
        let kept: BTreeMap<&String, u64> = current
            .iter()
            .flat_map(|c| &c.blobs)
            .filter(|(b, _)| !update.deletes.contains(b) && !update.writes.contains_key(*b))
            .map(|(b, &n)| (b, n))
            .collect();
        let after = kept.values().sum::<u64>() + written;
        let others = self.used() - current.as_ref().map_or(0, Container::total);
        if others + after > QUOTA {
            return Err(Error::QuotaExceeded);
        }
        let b = self.folder(container).join("b");
        let from = self.committed(container);
        let slot = if from.as_ref().is_some_and(|f| f.ends_with(SLOTS[0])) { SLOTS[1] } else { SLOTS[0] };
        let next = b.join(slot);
        match std::fs::remove_dir_all(&next) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        std::fs::create_dir_all(next.join("b"))?;
        if let Some(from) = &from {
            for blob in kept.keys() {
                std::fs::copy(from.join("b").join(encode(blob)), next.join("b").join(encode(blob)))?;
            }
        }
        for (blob, bytes) in &update.writes {
            std::fs::write(next.join("b").join(encode(blob)), bytes)?;
        }
        let display = update.display.clone().or_else(|| current.map(|c| c.display)).unwrap_or_else(|| container.to_owned());
        std::fs::write(next.join("display"), display)?;
        std::fs::write(b.join(STAGED), slot)?;
        std::fs::rename(b.join(STAGED), b.join(MARKER))?;
        if let Some(from) = from {
            let _ = std::fs::remove_dir_all(from);
        }
        Ok(())
    }

    pub fn delete(&self, container: &str) -> Result<(), Error> {
        if !valid_container_name(container) {
            return Err(Error::InvalidContainerName);
        }
        match std::fs::remove_dir_all(self.folder(container)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(tag: &str) -> Folder {
            let p = std::env::temp_dir().join(format!("xsemu-saves-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            Folder(p)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn update(display: Option<&str>, writes: &[(&str, &[u8])], deletes: &[&str]) -> Update {
        Update {
            display: display.map(str::to_owned),
            writes: writes.iter().map(|(n, b)| ((*n).to_owned(), b.to_vec())).collect(),
            deletes: deletes.iter().map(|d| (*d).to_owned()).collect(),
        }
    }

    #[test]
    fn names_encode_as_the_launcher_reads_them() {
        assert_eq!(encode("Save Game Data"), "Save Game Data");
        assert_eq!(encode("a/b:c"), "a%2Fb%3Ac");
        assert_eq!(encode("con.txt"), "%63on.txt");
        assert_eq!(encode("slot."), "slot%2E");
        assert_eq!(encode(".."), "%2E%2E");
        for name in ["Save Game Header", "a/b:c", "con.txt", "slot.", "é"] {
            assert_eq!(decode(&encode(name)).as_deref(), Some(name));
        }
        assert!(valid_container_name("profile/slot_1.sav") && valid_container_name("Slot-2"));
        assert!(
            !valid_container_name("bad name")
                && !valid_container_name("a..b")
                && !valid_container_name("slot.")
                && !valid_container_name("")
        );
        assert!(!valid_container_name(&"a".repeat(257)));
    }

    #[test]
    fn an_update_commits_a_new_snapshot_and_keeps_the_blobs_it_doesnt_touch() {
        let f = Folder::new("commit");
        let store = Store::new(f.0.clone());
        assert_eq!(store.container("slot1"), None);
        store.submit("slot1", &update(Some("Slot 1"), &[("Header", b"h1"), ("Data", b"data-1")], &[])).unwrap();
        let b = f.0.join("slot1").join("b");
        assert_eq!(std::fs::read_to_string(b.join(MARKER)).unwrap(), "~xclsave.0");
        assert_eq!(std::fs::read_to_string(b.join("~xclsave.0").join("display")).unwrap(), "Slot 1");
        assert_eq!(std::fs::read(b.join("~xclsave.0").join("b").join("Data")).unwrap(), b"data-1");

        store.submit("slot1", &update(None, &[("Data", b"data-two")], &[])).unwrap();
        assert_eq!(std::fs::read_to_string(b.join(MARKER)).unwrap(), "~xclsave.1");
        assert!(!b.join("~xclsave.0").exists(), "the old snapshot is gone once the new one is committed");
        let c = store.container("slot1").unwrap();
        assert_eq!((c.display.as_str(), c.total()), ("Slot 1", 10));
        assert_eq!(store.read("slot1", "Header").unwrap(), b"h1", "kept");
        assert_eq!(store.read("slot1", "Data").unwrap(), b"data-two");

        store.submit("slot1", &update(None, &[], &["Header"])).unwrap();
        assert_eq!(store.read("slot1", "Header"), Err(Error::BlobNotFound));
        assert_eq!(store.containers().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["slot1"]);
        store.delete("slot1").unwrap();
        assert!(store.containers().is_empty());
        store.delete("slot1").unwrap();
    }

    #[test]
    fn limits_are_the_consoles() {
        let f = Folder::new("limits");
        let store = Store::new(f.0.clone());
        let big = vec![0u8; MAX_UPDATE as usize + 1];
        assert_eq!(store.submit("s", &update(None, &[("x", &big)], &[])), Err(Error::UpdateTooBig));
        assert_eq!(store.submit("bad name", &update(None, &[], &[])), Err(Error::InvalidContainerName));
        assert_eq!(store.submit("s", &update(None, &[("", b"x")], &[])), Err(Error::InvalidBlobName));
        assert!(store.containers().is_empty(), "nothing written");
    }
}
