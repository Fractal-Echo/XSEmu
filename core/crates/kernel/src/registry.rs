//! The console's own registry values, where a title reads them: the console identity the OS
//! keeps under `HKLM\Software\Microsoft\Windows NT\CurrentVersion\OEM`. Its `ConsoleMode`
//! names the hardware, and titles read it, as the GDK's device-type check does, to size their
//! memory pools for the console they are on. The PC has no such key, so a title would read
//! itself as running on a PC and size its pools for a bigger console than the Core's profile.
//!
//! A title's `RegOpenKey`, `RegOpenKeyEx`, `RegQueryValueEx`, `RegGetValue` and `RegCloseKey`
//! (`A` and `W`) answer those keys from the table below, under handles of the Core's own.
//! Every other key goes to the host's registry as before; writes are withheld
//! ([`crate::withheld`]).

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::Mutex;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, ERROR_SUCCESS, ERROR_UNSUPPORTED_TYPE};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, REG_ROUTINE_FLAGS, REG_SAM_FLAGS, REG_VALUE_TYPE, RRF_RT_REG_DWORD, RRF_ZEROONFAILURE, RegCloseKey,
    RegGetValueA, RegGetValueW, RegOpenKeyA, RegOpenKeyExA, RegOpenKeyExW, RegOpenKeyW, RegQueryValueExA, RegQueryValueExW,
};
use windows::core::{PCSTR, PCWSTR};

use crate::Export;

const REG_DWORD: u32 = 4;

/// `ConsoleMode` on the Series S, the Core's console profile: the value the console's
/// device-type check reads as `XSystemDeviceType::XboxScarlettLockhart` (6).
pub const CONSOLE_MODE_SERIES_S: u32 = 0x60;

/// A key of the console's registry: its path under `HKEY_LOCAL_MACHINE` and its DWORD values.
struct Key {
    path: &'static str,
    values: &'static [(&'static str, u32)],
}

const KEYS: &[Key] =
    &[Key { path: r"Software\Microsoft\Windows NT\CurrentVersion\OEM", values: &[("ConsoleMode", CONSOLE_MODE_SERIES_S)] }];

/// The Core's handle for `KEYS[i]`: far above any handle value the host gives.
const HANDLES: usize = 0x5853_4b45_0000;

fn handle(i: usize) -> HKEY {
    HKEY((HANDLES + i) as *mut c_void)
}

fn console_key(key: HKEY) -> Option<&'static Key> {
    (key.0 as usize).checked_sub(HANDLES).and_then(|i| KEYS.get(i))
}

/// The console key at `path` under `parent`, if `parent` is `HKEY_LOCAL_MACHINE` or one of its
/// keys; an empty path is the key itself.
fn find(parent: HKEY, path: &str) -> Option<usize> {
    let full = path_of(parent, path)?;
    KEYS.iter().position(|k| k.path.eq_ignore_ascii_case(&full))
}

/// Host keys the title opened on the way to a console key, by handle, with their paths under
/// `HKEY_LOCAL_MACHINE`, so a console key opened relative to one is still the console's.
static ANCESTORS: Mutex<BTreeMap<usize, String>> = Mutex::new(BTreeMap::new());

fn ancestors() -> std::sync::MutexGuard<'static, BTreeMap<usize, String>> {
    ANCESTORS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The path under `HKEY_LOCAL_MACHINE` of `path` under `parent`, when the Core knows where
/// `parent` is.
fn path_of(parent: HKEY, path: &str) -> Option<String> {
    let path = path.trim_matches('\\');
    let base = match console_key(parent) {
        Some(key) => key.path.to_owned(),
        None if parent == HKEY_LOCAL_MACHINE => String::new(),
        None => ancestors().get(&(parent.0 as usize))?.clone(),
    };
    Some(match (base.is_empty(), path.is_empty()) {
        (true, _) => path.to_owned(),
        (false, true) => base,
        (false, false) => format!(r"{base}\{path}"),
    })
}

/// Remembers the host key the title just opened, when a console key is under it.
fn remember(parent: HKEY, path: Option<String>, status: u32, out: *mut HKEY) -> u32 {
    if status != ERROR_SUCCESS.0 || out.is_null() {
        return status;
    }
    let Some(full) = path_of(parent, path.as_deref().unwrap_or("")) else { return status };
    let prefix = format!(r"{}\", full.to_ascii_lowercase());
    if KEYS.iter().any(|k| k.path.to_ascii_lowercase().starts_with(&prefix)) {
        // SAFETY: the handle the host just wrote to the title's out-parameter.
        ancestors().insert(unsafe { out.read() }.0 as usize, full);
    }
    status
}

fn wide(s: PCWSTR) -> Option<String> {
    // SAFETY: the title's NUL-terminated string, when it passed one.
    (!s.is_null()).then(|| unsafe { s.to_string() }.unwrap_or_default())
}

fn narrow(s: PCSTR) -> Option<String> {
    // SAFETY: as above.
    (!s.is_null()).then(|| unsafe { s.to_string() }.unwrap_or_default())
}

/// Opens `path` under `parent` when it is a console key; `None` when it is the host's.
fn open(parent: HKEY, path: Option<String>, out: *mut HKEY) -> Option<u32> {
    let i = find(parent, path.as_deref().unwrap_or(""))?;
    if out.is_null() {
        return Some(ERROR_INVALID_PARAMETER.0);
    }
    // SAFETY: the title's out-parameter.
    unsafe { out.write(handle(i)) };
    Some(ERROR_SUCCESS.0)
}

/// Writes a DWORD value out as `RegQueryValueEx` does: its type, and its bytes when `*size` has
/// room, else `ERROR_MORE_DATA`; with no buffer, only the size it needs.
fn answer(value: u32, kind: *mut u32, data: *mut u8, size: *mut u32) -> u32 {
    if !kind.is_null() {
        // SAFETY: the title's out-parameter.
        unsafe { kind.write(REG_DWORD) };
    }
    if size.is_null() {
        return if data.is_null() { ERROR_SUCCESS.0 } else { ERROR_INVALID_PARAMETER.0 };
    }
    // SAFETY: the title's in-out size.
    let room = unsafe { size.read() };
    // SAFETY: as above.
    unsafe { size.write(4) };
    if data.is_null() {
        return ERROR_SUCCESS.0;
    }
    if room < 4 {
        return ERROR_MORE_DATA.0;
    }
    // SAFETY: `*size` said the buffer holds at least 4 bytes.
    unsafe { data.cast::<u32>().write_unaligned(value) };
    ERROR_SUCCESS.0
}

fn value(key: &Key, name: Option<String>) -> Option<u32> {
    let name = name.unwrap_or_default();
    key.values.iter().find(|(n, _)| n.eq_ignore_ascii_case(&name)).map(|&(_, v)| v)
}

fn query(key: &Key, name: Option<String>, kind: *mut u32, data: *mut u8, size: *mut u32) -> u32 {
    match value(key, name) {
        Some(v) => answer(v, kind, data, size),
        None => ERROR_FILE_NOT_FOUND.0,
    }
}

/// `RegGetValue`'s type filter: a DWORD passes any filter with `RRF_RT_REG_DWORD` in it.
/// With `RRF_ZEROONFAILURE`, a failure clears the buffer the title passed.
fn get(key: &Key, name: Option<String>, flags: u32, kind: *mut u32, data: *mut u8, size: *mut u32) -> u32 {
    // SAFETY: the title's in-out size, read before the answer changes it.
    let room = if size.is_null() { 0 } else { unsafe { size.read() } };
    let status = match value(key, name) {
        None => ERROR_FILE_NOT_FOUND.0,
        Some(_) if flags & RRF_RT_REG_DWORD.0 == 0 => ERROR_UNSUPPORTED_TYPE.0,
        Some(v) => answer(v, kind, data, size),
    };
    if status != ERROR_SUCCESS.0 && flags & RRF_ZEROONFAILURE.0 != 0 && !data.is_null() {
        // SAFETY: the title's buffer of `room` bytes.
        unsafe { data.write_bytes(0, room as usize) };
    }
    status
}

extern "system" fn reg_open_key_w(parent: HKEY, path: PCWSTR, out: *mut HKEY) -> u32 {
    let name = wide(path);
    open(parent, name.clone(), out).unwrap_or_else(|| {
        // SAFETY: the host's function with the title's arguments.
        let status = unsafe { RegOpenKeyW(parent, path, out) }.0;
        remember(parent, name, status, out)
    })
}

extern "system" fn reg_open_key_a(parent: HKEY, path: PCSTR, out: *mut HKEY) -> u32 {
    let name = narrow(path);
    open(parent, name.clone(), out).unwrap_or_else(|| {
        // SAFETY: the host's function with the title's arguments.
        let status = unsafe { RegOpenKeyA(parent, path, out) }.0;
        remember(parent, name, status, out)
    })
}

extern "system" fn reg_open_key_ex_w(parent: HKEY, path: PCWSTR, options: u32, sam: u32, out: *mut HKEY) -> u32 {
    let name = wide(path);
    open(parent, name.clone(), out).unwrap_or_else(|| {
        // SAFETY: the host's function with the title's arguments.
        let status = unsafe { RegOpenKeyExW(parent, path, Some(options), REG_SAM_FLAGS(sam), out) }.0;
        remember(parent, name, status, out)
    })
}

extern "system" fn reg_open_key_ex_a(parent: HKEY, path: PCSTR, options: u32, sam: u32, out: *mut HKEY) -> u32 {
    let name = narrow(path);
    open(parent, name.clone(), out).unwrap_or_else(|| {
        // SAFETY: the host's function with the title's arguments.
        let status = unsafe { RegOpenKeyExA(parent, path, Some(options), REG_SAM_FLAGS(sam), out) }.0;
        remember(parent, name, status, out)
    })
}

extern "system" fn reg_query_value_ex_w(
    key: HKEY,
    name: PCWSTR,
    reserved: *const u32,
    kind: *mut u32,
    data: *mut u8,
    size: *mut u32,
) -> u32 {
    match console_key(key) {
        Some(k) => query(k, wide(name), kind, data, size),
        // SAFETY: as above.
        None => unsafe { RegQueryValueExW(key, name, Some(reserved), Some(kind.cast::<REG_VALUE_TYPE>()), Some(data), Some(size)) }.0,
    }
}

extern "system" fn reg_query_value_ex_a(
    key: HKEY,
    name: PCSTR,
    reserved: *const u32,
    kind: *mut u32,
    data: *mut u8,
    size: *mut u32,
) -> u32 {
    match console_key(key) {
        Some(k) => query(k, narrow(name), kind, data, size),
        // SAFETY: as above.
        None => unsafe { RegQueryValueExA(key, name, Some(reserved), Some(kind.cast::<REG_VALUE_TYPE>()), Some(data), Some(size)) }.0,
    }
}

extern "system" fn reg_get_value_w(
    key: HKEY,
    path: PCWSTR,
    name: PCWSTR,
    flags: u32,
    kind: *mut u32,
    data: *mut c_void,
    size: *mut u32,
) -> u32 {
    match find(key, &wide(path).unwrap_or_default()) {
        Some(i) => get(&KEYS[i], wide(name), flags, kind, data.cast(), size),
        // SAFETY: as above.
        None => unsafe { RegGetValueW(key, path, name, REG_ROUTINE_FLAGS(flags), Some(kind.cast()), Some(data), Some(size)) }.0,
    }
}

extern "system" fn reg_get_value_a(
    key: HKEY,
    path: PCSTR,
    name: PCSTR,
    flags: u32,
    kind: *mut u32,
    data: *mut c_void,
    size: *mut u32,
) -> u32 {
    match find(key, &narrow(path).unwrap_or_default()) {
        Some(i) => get(&KEYS[i], narrow(name), flags, kind, data.cast(), size),
        // SAFETY: as above.
        None => unsafe { RegGetValueA(key, path, name, REG_ROUTINE_FLAGS(flags), Some(kind.cast()), Some(data), Some(size)) }.0,
    }
}

extern "system" fn reg_close_key(key: HKEY) -> u32 {
    ancestors().remove(&(key.0 as usize));
    match console_key(key) {
        Some(_) => ERROR_SUCCESS.0,
        // SAFETY: as above.
        None => unsafe { RegCloseKey(key) }.0,
    }
}

pub fn exports() -> Vec<Export> {
    let functions: [(&'static str, u64); 9] = [
        ("RegOpenKeyW", reg_open_key_w as *const () as u64),
        ("RegOpenKeyA", reg_open_key_a as *const () as u64),
        ("RegOpenKeyExW", reg_open_key_ex_w as *const () as u64),
        ("RegOpenKeyExA", reg_open_key_ex_a as *const () as u64),
        ("RegQueryValueExW", reg_query_value_ex_w as *const () as u64),
        ("RegQueryValueExA", reg_query_value_ex_a as *const () as u64),
        ("RegGetValueW", reg_get_value_w as *const () as u64),
        ("RegGetValueA", reg_get_value_a as *const () as u64),
        ("RegCloseKey", reg_close_key as *const () as u64),
    ];
    let families = ["advapi32", "api-ms-win-core-registry", "kernelbase"];
    families.iter().flat_map(|&family| functions.iter().map(move |&(name, address)| Export { family, name, address })).collect()
}

#[cfg(test)]
mod tests {
    use windows::core::{s, w};

    use super::*;

    #[test]
    fn the_console_identity_reads_as_a_series_s() {
        let mut key = HKEY::default();
        assert_eq!(reg_open_key_w(HKEY_LOCAL_MACHINE, w!(r"Software\Microsoft\Windows NT\CurrentVersion\OEM"), &mut key), 0);
        let (mut kind, mut mode, mut size) = (0u32, 0u32, 4u32);
        let read = reg_query_value_ex_w(key, w!("ConsoleMode"), std::ptr::null(), &mut kind, (&raw mut mode).cast(), &mut size);
        assert_eq!((read, kind, mode, size), (0, REG_DWORD, CONSOLE_MODE_SERIES_S, 4));
        let mut small = 2u32;
        assert_eq!(
            reg_query_value_ex_w(key, w!("ConsoleMode"), std::ptr::null(), &mut kind, (&raw mut mode).cast(), &mut small),
            ERROR_MORE_DATA.0
        );
        assert_eq!(small, 4);
        assert_eq!(
            reg_query_value_ex_w(key, w!("Other"), std::ptr::null(), &mut kind, std::ptr::null_mut(), &mut size),
            ERROR_FILE_NOT_FOUND.0
        );
        assert_eq!(reg_close_key(key), 0);
    }

    #[test]
    fn the_key_is_found_by_any_route() {
        let mut key = HKEY::default();
        assert_eq!(
            reg_open_key_ex_a(HKEY_LOCAL_MACHINE, s!(r"software\microsoft\windows nt\currentversion\oem\"), 0, 0x2_0019, &mut key),
            0
        );
        let mut again = HKEY::default();
        assert_eq!(reg_open_key_w(key, PCWSTR::null(), &mut again), 0, "the key itself");
        assert_eq!(again, key);
        let (mut kind, mut mode, mut size) = (0u32, 0u32, 4u32);
        let read = reg_get_value_w(
            HKEY_LOCAL_MACHINE,
            w!(r"Software\Microsoft\Windows NT\CurrentVersion\OEM"),
            w!("ConsoleMode"),
            RRF_RT_REG_DWORD.0,
            &mut kind,
            (&raw mut mode).cast(),
            &mut size,
        );
        assert_eq!((read, mode), (0, CONSOLE_MODE_SERIES_S));
        let wrong = reg_get_value_a(key, PCSTR::null(), s!("ConsoleMode"), 0x2, &mut kind, (&raw mut mode).cast(), &mut size);
        assert_eq!(wrong, ERROR_UNSUPPORTED_TYPE.0, "asked for a string");
    }

    #[test]
    fn the_key_opened_under_its_parent_is_still_the_consoles() {
        let mut parent = HKEY::default();
        assert_eq!(reg_open_key_ex_w(HKEY_LOCAL_MACHINE, w!(r"Software\Microsoft\Windows NT\CurrentVersion"), 0, 0x2_0019, &mut parent), 0);
        let mut key = HKEY::default();
        assert_eq!(reg_open_key_w(parent, w!("OEM"), &mut key), 0);
        assert!(console_key(key).is_some());
        let (mut kind, mut mode, mut size) = (0u32, 0u32, 4u32);
        assert_eq!(
            reg_get_value_w(parent, w!("OEM"), w!("ConsoleMode"), RRF_RT_REG_DWORD.0, &mut kind, (&raw mut mode).cast(), &mut size),
            0
        );
        assert_eq!(mode, CONSOLE_MODE_SERIES_S);
        assert_eq!(reg_close_key(parent), 0);
        assert!(!ancestors().contains_key(&(parent.0 as usize)), "forgotten once closed");
    }

    #[test]
    fn a_failed_get_clears_the_buffer_when_asked() {
        let mut key = HKEY::default();
        assert_eq!(reg_open_key_w(HKEY_LOCAL_MACHINE, w!(r"Software\Microsoft\Windows NT\CurrentVersion\OEM"), &mut key), 0);
        let (mut kind, mut data, mut size) = (0u32, [0xffu8; 8], 8u32);
        let read = reg_get_value_w(
            key,
            PCWSTR::null(),
            w!("Missing"),
            RRF_RT_REG_DWORD.0 | RRF_ZEROONFAILURE.0,
            &mut kind,
            data.as_mut_ptr().cast(),
            &mut size,
        );
        assert_eq!((read, data), (ERROR_FILE_NOT_FOUND.0, [0; 8]));
    }

    #[test]
    fn other_keys_are_the_hosts() {
        let mut key = HKEY::default();
        assert_eq!(reg_open_key_ex_w(HKEY_LOCAL_MACHINE, w!(r"Software\Microsoft\Windows NT\CurrentVersion"), 0, 0x2_0019, &mut key), 0);
        assert!(console_key(key).is_none());
        let mut size = 0u32;
        assert_eq!(
            reg_query_value_ex_w(key, w!("CurrentBuild"), std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), &mut size),
            0
        );
        assert!(size > 0);
        assert_eq!(reg_close_key(key), 0);
    }
}
