//! Where the Core gets BCPack's tables (`storage.bcpack_tables`). They are constants of the
//! format that its decompressor carries; this repository keeps none of them. With `fetch` (the
//! default) the Core reads them from its data folder (`%LOCALAPPDATA%\XSEmu\core`), and the first
//! time downloads them from the source the project has used since 2026-11-23 and keeps them
//! there, on a thread of its own while the title starts; a BCPack request waits for them. A file
//! is used only when its SHA-256 is [`SHA256`]. With `off`, or without the file, BCPack requests are
//! refused by name.

use std::io::Write;
use std::path::{Path, PathBuf};

use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
};
use windows::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
use windows::core::{HSTRING, PCWSTR};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::thread::{Role, spawn};

use crate::bcpack::{self, TABLES_BYTES, Tables};

/// The table file's SHA-256: the same file VIctory shipped at `2849477` and Darner carries.
pub const SHA256: &str = "1f1d4760419202bb5672f0c428ce51e456b5d08fbaec8f371d043fd94e01c36b";
/// Where it is fetched from, in order: Darner at `a7d321b` (GPL-3.0-or-later), on the project's
/// own Git mirror, then on Codeberg.
const SOURCES: [(&str, &str); 2] = [
    (
        "git.gtahub.st",
        "/github/codeberg.org--TrustNo1-Coder--Darner/raw/commit/a7d321b149a42af233d7487b9656e1b61d27857b/crates/darner-formats/src/bcpack-tables.bin",
    ),
    (
        "codeberg.org",
        "/TrustNo1-Coder/Darner/raw/commit/a7d321b149a42af233d7487b9656e1b61d27857b/crates/darner-formats/src/bcpack-tables.bin",
    ),
];
const FILE: &str = "bcpack-tables.bin";

/// Readies the tables for `storage.bcpack_tables` (`fetch` true, or `off`) and logs what came of
/// it. Before the title starts, while the process may still write its data folder: the cached file
/// is read here, and when it is missing the file is opened here and written by the thread that
/// downloads it, once the process is confined to the sandbox.
pub fn start(fetch: bool) {
    let log = |line: String| eprintln!("xsemu-core: {line}");
    if !fetch {
        return log("BCPack: off (storage.bcpack_tables); BCPack requests are refused".into());
    }
    let Some(folder) = folder() else { return log("BCPack: no data folder (LOCALAPPDATA); BCPack requests are refused".into()) };
    let path = folder.join(FILE);
    let _scope = owner_scope(Owner::Storage);
    if let Some(bytes) = cached(&path) {
        return log(install(&bytes, "tables from the data folder"));
    }
    let file = std::fs::create_dir_all(&folder).and_then(|()| std::fs::File::create(&path)).ok();
    bcpack::expect();
    let started = spawn("storage.bcpack-tables", Role::Io, move || {
        let _scope = owner_scope(Owner::Storage);
        log(match download() {
            Ok(bytes) => {
                let kept = file.is_some_and(|mut f| f.write_all(&bytes).is_ok());
                install(&bytes, if kept { "tables fetched and kept in the data folder" } else { "tables fetched, kept in memory only" })
            }
            Err(e) => {
                bcpack::arrived(None);
                format!("BCPack: the tables couldn't be fetched ({e}); BCPack requests are refused")
            }
        });
    });
    if started.is_err() {
        bcpack::arrived(None);
        log("BCPack: no thread to fetch the tables; BCPack requests are refused".into());
    }
}

/// Gives the Core the tables in `bytes`, found `how`, and says what came of it.
fn install(bytes: &[u8], how: &str) -> String {
    match Tables::parse(bytes) {
        Ok(t) => {
            bcpack::arrived(Some(t));
            format!("BCPack: {how}; BC1 and BC3 to BC7 unpack on the CPU")
        }
        Err(e) => {
            bcpack::arrived(None);
            format!("BCPack: the tables don't parse ({e}); BCPack requests are refused")
        }
    }
}

/// `%LOCALAPPDATA%\XSEmu\core`.
fn folder() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(|v| Path::new(&v).join("XSEmu").join("core"))
}

/// The file at `path` when it is the right one.
fn cached(path: &Path) -> Option<Vec<u8>> {
    std::fs::read(path).ok().filter(|b| b.len() == TABLES_BYTES && sha256_hex(b).as_deref() == Some(SHA256))
}

fn download() -> Result<Vec<u8>, String> {
    let mut last = String::new();
    for (host, path) in SOURCES {
        match get(host, path) {
            Ok(bytes) if sha256_hex(&bytes).as_deref() == Some(SHA256) => return Ok(bytes),
            Ok(bytes) => last = format!("{host}: {} bytes, not the expected file", bytes.len()),
            Err(e) => last = format!("{host}: {e}"),
        }
    }
    Err(last)
}

/// An HTTPS GET of `path` on `host`, through WinHTTP, the system's proxy settings and 15 s
/// timeouts; the body of a 200.
fn get(host: &str, path: &str) -> Result<Vec<u8>, String> {
    struct Handle(*mut std::ffi::c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: a handle WinHTTP gave, closed once.
            let _ = unsafe { WinHttpCloseHandle(self.0) };
        }
    }
    let open = |h: *mut std::ffi::c_void, what: &str| {
        if h.is_null() { Err(format!("{what}: {}", windows::core::Error::from_thread())) } else { Ok(Handle(h)) }
    };
    // SAFETY: plain WinHTTP calls on handles this function owns, with buffers that outlive them.
    unsafe {
        let session = open(
            WinHttpOpen(&HSTRING::from("XSEmu-Core/1"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0),
            "session",
        )?;
        WinHttpSetTimeouts(session.0, 15_000, 15_000, 15_000, 15_000).map_err(|e| e.to_string())?;
        let connection = open(WinHttpConnect(session.0, &HSTRING::from(host), 443, 0), "connect")?;
        let request = open(
            WinHttpOpenRequest(
                connection.0,
                &HSTRING::from("GET"),
                &HSTRING::from(path),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_OPEN_REQUEST_FLAGS(WINHTTP_FLAG_SECURE.0),
            ),
            "request",
        )?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(|e| e.to_string())?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(|e| e.to_string())?;
        let mut status = 0u32;
        let mut size = size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &mut size,
            std::ptr::null_mut(),
        )
        .map_err(|e| e.to_string())?;
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }
        let mut body = Vec::new();
        loop {
            let mut available = 0u32;
            WinHttpQueryDataAvailable(request.0, &mut available).map_err(|e| e.to_string())?;
            if available == 0 || body.len() > 4 * TABLES_BYTES {
                return Ok(body);
            }
            let at = body.len();
            body.resize(at + available as usize, 0);
            let mut read = 0u32;
            WinHttpReadData(request.0, body[at..].as_mut_ptr().cast(), available, &mut read).map_err(|e| e.to_string())?;
            body.truncate(at + read as usize);
        }
    }
}

/// SHA-256 of `bytes`, lowercase hex, through the system's CNG.
fn sha256_hex(bytes: &[u8]) -> Option<String> {
    let mut digest = [0u8; 32];
    // SAFETY: CNG's SHA-256 pseudo-handle over our own buffers.
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, bytes, &mut digest) }.ok().ok()?;
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_is_the_standards() {
        assert_eq!(sha256_hex(b"abc").as_deref(), Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
    }

    #[test]
    fn a_file_that_isnt_the_tables_is_not_used() {
        let dir = std::env::temp_dir().join(format!("xsemu-bcpack-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE);
        std::fs::write(&path, vec![0u8; TABLES_BYTES]).unwrap();
        assert!(cached(&path).is_none(), "the right size, the wrong bytes");
        assert!(cached(&dir.join("missing")).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
