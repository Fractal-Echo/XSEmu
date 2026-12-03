//! The title's saves (`XGameSave`), kept by the Core in the title's save folder in the sandbox, in
//! the layout the launcher's Saves page reads (docs/launcher-saves.md). A provider's folder is
//! `<save folder>\gamesave\<SCID>`, and each container in it is a folder whose `b\~xclsave.current`
//! names its committed snapshot, `b\~xclsave.0` or `b\~xclsave.1`. A snapshot holds `display` (the
//! display name, UTF-8) and `b\<blob>` for each blob, names percent-encoded. An update writes the
//! other snapshot whole, then switches the marker, so a crash leaves the last commit standing.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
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

/// A container folder's name: the encoded name, or for a name whose encoding is too long for one
/// path component, `~n` and a hash of it, with the name itself in the folder's `name` file. An
/// encoded name never starts with `~`.
fn folder_name(container: &str) -> String {
    let encoded = encode(container);
    if encoded.len() <= MAX_FOLDER_NAME {
        return encoded;
    }
    let fnv = |seed: u64| container.bytes().fold(seed, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("{HASHED}{:016x}{:016x}", fnv(0xcbf2_9ce4_8422_2325), fnv(0x6c62_272e_07bb_0142))
}

const MAX_FOLDER_NAME: usize = 240;
const HASHED: &str = "~n";
const NAME: &str = "name";
/// The name file as it is written, then renamed over `name`: a rename replaces a link where a write
/// would follow it.
const STAGED_NAME: &str = "~name.tmp";

/// Whether `path` is a link, or on Windows any reparse point (junctions included).
fn is_link(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

/// One provider's containers. Commits and deletions are one at a time; a read sees one commit
/// whole, never part of the next.
pub struct Store {
    root: PathBuf,
    lock: RwLock<()>,
}

impl Store {
    pub fn new(root: PathBuf) -> Store {
        Store { root, lock: RwLock::new(()) }
    }

    fn shared(&self) -> RwLockReadGuard<'_, ()> {
        self.lock.read().unwrap_or_else(|e| e.into_inner())
    }

    fn exclusive(&self) -> RwLockWriteGuard<'_, ()> {
        self.lock.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Refuses a path under the root that passes through a link or junction: a save never leads
    /// out of its folder. The parts that don't exist yet are fine.
    fn guard(&self, path: &Path) -> Result<(), Error> {
        let rest = path.strip_prefix(&self.root).map_err(|_| Error::Io(io::ErrorKind::PermissionDenied))?;
        let mut at = self.root.clone();
        for part in rest.components() {
            at.push(part);
            match std::fs::symlink_metadata(&at) {
                Ok(meta) if is_link(&meta) => return Err(Error::Io(io::ErrorKind::PermissionDenied)),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn folder(&self, container: &str) -> PathBuf {
        self.root.join(folder_name(container))
    }

    /// The committed snapshot's folder: None for a container that isn't there, an error for one
    /// that can't be read or isn't this name's (a hashed folder of another name).
    fn committed(&self, container: &str) -> Result<Option<PathBuf>, Error> {
        let folder = self.folder(container);
        let b = folder.join("b");
        self.guard(&b.join(MARKER))?;
        let slot = match std::fs::read_to_string(b.join(MARKER)) {
            Ok(slot) => slot,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if folder_name(container).starts_with(HASHED)
            && self.guard(&folder.join(NAME)).and_then(|()| Ok(std::fs::read_to_string(folder.join(NAME))?))? != container
        {
            return Err(Error::InvalidContainerName);
        }
        let snapshot = SLOTS.contains(&slot.as_str()).then(|| b.join(slot)).ok_or(Error::Io(io::ErrorKind::InvalidData))?;
        self.guard(&snapshot.join("b"))?;
        Ok(Some(snapshot))
    }

    /// The committed snapshot, read whole: an error when any of it can't be read.
    fn inventory(&self, name: &str) -> Result<Option<Container>, Error> {
        let Some(snapshot) = self.committed(name)? else { return Ok(None) };
        let display = match std::fs::read_to_string(snapshot.join("display")) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => name.to_owned(),
            Err(e) => return Err(e.into()),
        };
        let mut blobs = BTreeMap::new();
        let mut modified = std::fs::metadata(&snapshot)?.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        for entry in std::fs::read_dir(snapshot.join("b"))? {
            let entry = entry?;
            let meta = std::fs::symlink_metadata(entry.path())?;
            let blob = entry.file_name().to_str().and_then(decode);
            match blob {
                Some(blob) if meta.is_file() && !is_link(&meta) => {
                    modified = modified.max(meta.modified().unwrap_or(modified));
                    blobs.insert(blob, meta.len());
                }
                _ => return Err(Error::Io(io::ErrorKind::InvalidData)),
            }
        }
        Ok(Some(Container { name: name.to_owned(), display, blobs, modified }))
    }

    pub fn container(&self, name: &str) -> Option<Container> {
        let _read = self.shared();
        self.inventory(name).ok().flatten()
    }

    /// The containers' names, from their folders: an error for a hashed folder whose name can't be
    /// read, which may still hold a container.
    fn names(&self) -> Vec<Result<String, Error>> {
        let Ok(entries) = std::fs::read_dir(&self.root) else { return Vec::new() };
        entries
            .flatten()
            .filter_map(|e| {
                let file = e.file_name().to_str()?.to_owned();
                if file.starts_with(HASHED) {
                    if !e.path().join(NAME).exists() && !e.path().join("b").join(MARKER).exists() {
                        return None;
                    }
                    let named = self.guard(&e.path().join(NAME)).and_then(|()| Ok(std::fs::read_to_string(e.path().join(NAME))?));
                    Some(named.and_then(|n| if valid_container_name(&n) { Ok(n) } else { Err(Error::InvalidContainerName) }))
                } else {
                    decode(&file).filter(|n| valid_container_name(n)).map(Ok)
                }
            })
            .collect()
    }

    fn all(&self) -> Vec<Container> {
        let mut all: Vec<Container> = self.names().into_iter().flatten().filter_map(|n| self.inventory(&n).ok().flatten()).collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        all
    }

    /// What every other container holds: an error when one of them can't be read whole, so the
    /// quota is never checked against less than is stored.
    fn others(&self, container: &str) -> Result<u64, Error> {
        let mut total = 0;
        for name in self.names() {
            let name = name?;
            if name != container {
                total += self.inventory(&name)?.as_ref().map_or(0, Container::total);
            }
        }
        Ok(total)
    }

    /// Every container with a committed snapshot, by name.
    pub fn containers(&self) -> Vec<Container> {
        let _read = self.shared();
        self.all()
    }

    pub fn used(&self) -> u64 {
        self.containers().iter().map(Container::total).sum()
    }

    /// Blobs of one commit: those named, or every blob when `names` is None.
    pub fn read(&self, container: &str, names: Option<&[String]>) -> Result<Vec<(String, Vec<u8>)>, Error> {
        let _read = self.shared();
        let Some(c) = self.inventory(container)? else { return Err(Error::BlobNotFound) };
        let snapshot = self.committed(container)?.ok_or(Error::BlobNotFound)?;
        let names: Vec<String> = names.map_or_else(|| c.blobs.keys().cloned().collect(), <[String]>::to_vec);
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            if !c.blobs.contains_key(&name) {
                return Err(Error::BlobNotFound);
            }
            let bytes = std::fs::read(snapshot.join("b").join(encode(&name)))?;
            out.push((name, bytes));
        }
        Ok(out)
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
        let _write = self.exclusive();
        let current = self.inventory(container)?;
        let kept: BTreeMap<&String, u64> = current
            .iter()
            .flat_map(|c| &c.blobs)
            .filter(|(b, _)| !update.deletes.contains(b) && !update.writes.contains_key(*b))
            .map(|(b, &n)| (b, n))
            .collect();
        let after = kept.values().sum::<u64>() + written;
        let others = self.others(container)?;
        if others + after > QUOTA {
            return Err(Error::QuotaExceeded);
        }
        let folder = self.folder(container);
        let b = folder.join("b");
        let from = self.committed(container)?;
        let slot = if from.as_ref().is_some_and(|f| f.ends_with(SLOTS[0])) { SLOTS[1] } else { SLOTS[0] };
        let next = b.join(slot);
        self.guard(&next.join("b"))?;
        if folder_name(container).starts_with(HASHED) {
            std::fs::create_dir_all(&folder)?;
            self.guard(&folder.join(NAME))?;
            match std::fs::remove_file(folder.join(STAGED_NAME)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            std::fs::OpenOptions::new().write(true).create_new(true).open(folder.join(STAGED_NAME))?.write_all(container.as_bytes())?;
            std::fs::rename(folder.join(STAGED_NAME), folder.join(NAME))?;
        }
        match std::fs::remove_dir_all(&next) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        std::fs::create_dir_all(next.join("b"))?;
        self.guard(&next.join("b"))?;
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
        let _write = self.exclusive();
        let folder = self.folder(container);
        self.guard(&folder)?;
        if folder_name(container).starts_with(HASHED)
            && (self.guard(&folder.join(NAME)).is_err() || std::fs::read_to_string(folder.join(NAME)).is_ok_and(|n| n != container))
        {
            return Err(Error::InvalidContainerName);
        }
        match std::fs::remove_dir_all(folder) {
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
        assert_eq!(store.read("slot1", Some(&["Header".to_owned()])).unwrap(), [("Header".to_owned(), b"h1".to_vec())], "kept");
        assert_eq!(store.read("slot1", None).unwrap(), [("Data".to_owned(), b"data-two".to_vec()), ("Header".to_owned(), b"h1".to_vec())]);

        store.submit("slot1", &update(None, &[], &["Header"])).unwrap();
        assert_eq!(store.read("slot1", Some(&["Header".to_owned()])), Err(Error::BlobNotFound));
        assert_eq!(store.containers().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["slot1"]);
        store.delete("slot1").unwrap();
        assert!(store.containers().is_empty());
        store.delete("slot1").unwrap();
    }

    #[test]
    fn a_name_too_long_for_a_folder_is_hashed_and_kept_beside_it() {
        let f = Folder::new("long");
        let store = Store::new(f.0.clone());
        let long = format!("{}/x", "a/".repeat(100));
        assert!(valid_container_name(&long) && encode(&long).len() > MAX_FOLDER_NAME);
        store.submit(&long, &update(None, &[("d", b"1")], &[])).unwrap();
        let folder = folder_name(&long);
        assert!(folder.starts_with(HASHED) && folder.len() < 64);
        assert_eq!(std::fs::read_to_string(f.0.join(&folder).join(NAME)).unwrap(), long);
        assert_eq!(store.containers().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), [long.as_str()]);
        assert_eq!(store.read(&long, None).unwrap(), [("d".to_owned(), b"1".to_vec())]);
        std::fs::write(f.0.join(&folder).join(NAME), "another").unwrap();
        assert_eq!(store.read(&long, None), Err(Error::InvalidContainerName), "a hash of another name");
        assert_eq!(store.submit(&long, &update(None, &[], &[])), Err(Error::InvalidContainerName));
    }

    #[test]
    fn an_update_never_drops_blobs_it_couldnt_read() {
        let f = Folder::new("unreadable");
        let store = Store::new(f.0.clone());
        store.submit("s", &update(None, &[("keep", b"k")], &[])).unwrap();
        let blobs = f.0.join("s").join("b").join("~xclsave.0").join("b");
        std::fs::create_dir(blobs.join("not-a-blob")).unwrap();
        assert!(store.submit("s", &update(None, &[("new", b"n")], &[])).is_err(), "refused, not committed without `keep`");
        assert_eq!(std::fs::read_to_string(f.0.join("s").join("b").join(MARKER)).unwrap(), "~xclsave.0");
    }

    #[test]
    fn the_quota_counts_every_container_or_refuses() {
        let f = Folder::new("quota");
        let store = Store::new(f.0.clone());
        store.submit("a", &update(None, &[("x", b"1")], &[])).unwrap();
        std::fs::create_dir(f.0.join("a").join("b").join("~xclsave.0").join("b").join("not-a-blob")).unwrap();
        assert!(store.submit("b", &update(None, &[("y", b"2")], &[])).is_err(), "a's size is unknown, so b can't be checked");
        assert_eq!(store.container("b"), None);

        let g = Folder::new("quota-hashed");
        let store = Store::new(g.0.clone());
        let long = format!("{}/x", "a/".repeat(100));
        store.submit(&long, &update(None, &[("x", b"1")], &[])).unwrap();
        std::fs::remove_file(g.0.join(folder_name(&long)).join(NAME)).unwrap();
        assert!(store.submit("b", &update(None, &[("y", b"2")], &[])).is_err(), "a hashed folder with no name still counts");
        std::fs::remove_dir_all(g.0.join(folder_name(&long))).unwrap();
        std::fs::create_dir_all(g.0.join(folder_name(&long)).join("b").join("~xclsave.0")).unwrap();
        store.submit("b", &update(None, &[("y", b"2")], &[])).expect("a first save cut short before its name holds nothing yet");
        store.submit(&long, &update(None, &[("x", b"1")], &[])).expect("and the same container saves again");
    }

    #[test]
    fn a_save_never_follows_a_link_out_of_its_folder() {
        let f = Folder::new("link");
        let outside = Folder::new("link-outside");
        let store = Store::new(f.0.clone());
        let inner = Store::new(outside.0.clone());
        inner.submit("s", &update(None, &[("secret", b"x")], &[])).unwrap();
        std::fs::create_dir_all(&f.0).unwrap();
        #[cfg(windows)]
        let made = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(f.0.join("s"))
            .arg(outside.0.join("s"))
            .status()
            .unwrap()
            .success();
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(outside.0.join("s"), f.0.join("s")).is_ok();
        assert!(made, "the link");
        assert_eq!(store.container("s"), None);
        assert!(store.containers().is_empty());
        assert!(store.read("s", None).is_err());
        assert!(store.submit("s", &update(None, &[("w", b"w")], &[])).is_err());
        assert!(!outside.0.join("s").join("b").join("~xclsave.1").exists(), "nothing written through the link");
        assert!(store.delete("s").is_err());
        assert!(outside.0.join("s").exists(), "nor deleted");
        #[cfg(windows)]
        let _ = std::fs::remove_dir(f.0.join("s"));
        #[cfg(unix)]
        let _ = std::fs::remove_file(f.0.join("s"));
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
