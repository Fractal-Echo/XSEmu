//! Host passthrough: an import the host's Windows serves is bound to the host's own function.
//! Modules load from System32 only (API sets resolve there too), never from the title's folder or
//! the current directory, and each loads once.

use std::collections::HashMap;
use std::ffi::CString;
use std::sync::Mutex;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetModuleHandleExW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{HSTRING, PCSTR};

use crate::Name;

/// Loaded host modules by lower-case name; `None` when the host doesn't have one.
static MODULES: Mutex<Option<HashMap<String, Option<usize>>>> = Mutex::new(None);

fn module_handle(name: &str) -> Option<HMODULE> {
    let key = name.to_ascii_lowercase();
    let cached = |key: &str| MODULES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).get(key).copied();
    let handle = match cached(&key) {
        Some(handle) => handle,
        // Loaded with no lock held: the host's loader waits for threads that are starting, and a
        // starting thread may wait for a lock of ours. Two threads may both load it; the second
        // load only counts the module again, and it is kept for the process either way.
        None => {
            let name = HSTRING::from(name);
            let mut handle = HMODULE::default();
            // A module the process already has is only counted again, which needs no load. The
            // handle is kept for the process.
            // SAFETY: looks up a loaded module by name into `handle`.
            let loaded = if unsafe { GetModuleHandleExW(0, &name, &mut handle) }.is_ok() {
                Some(handle.0 as usize)
            } else {
                // SAFETY: loads a system module by name from System32.
                unsafe { LoadLibraryExW(&name, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok().map(|h| h.0 as usize)
            };
            *MODULES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).entry(key).or_insert(loaded)
        }
    };
    handle.map(|h| HMODULE(h as *mut _))
}

/// Loads the host module `module` now (never a name the title ships: the caller checks), so a later lookup under
/// the title's loader lock finds it loaded and makes no host load there.
pub fn warm(module: &str) {
    if crate::is_bare_name(module) && crate::source(module, false) == crate::Source::Host {
        let _ = module_handle(module);
    }
}

/// The host's address of `name` in `module`, or `None` when the host doesn't have it.
pub fn lookup(module_name: &str, name: Name<'_>) -> Option<u64> {
    if !crate::is_bare_name(module_name) {
        return None;
    }
    let m = module_handle(module_name)?;
    let found = match name {
        Name::Name(n) => {
            let c = CString::new(n).ok()?;
            // SAFETY: a lookup in a loaded module by a NUL-terminated name.
            unsafe { GetProcAddress(m, PCSTR(c.as_ptr().cast())) }
        }
        // SAFETY: a lookup by ordinal, passed in the low word as GetProcAddress documents.
        Name::Ordinal(o) => unsafe { GetProcAddress(m, PCSTR(usize::from(o) as *const u8)) },
    };
    found.map(|f| f as usize as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_sets_and_dlls_resolve_on_the_host_and_missing_ones_do_not() {
        assert!(lookup("api-ms-win-core-synch-l1-2-0.dll", Name::Name("Sleep")).is_some());
        assert!(lookup("API-MS-WIN-CRT-MATH-L1-1-0.DLL", Name::Name("cosf")).is_some());
        assert!(lookup("ws2_32.dll", Name::Ordinal(3)).is_some(), "closesocket by ordinal");
        assert!(lookup("kernel32.dll", Name::Name("NoSuchFunctionAnywhere")).is_none());
        assert!(lookup("xmem.dll", Name::Name("XMemAlloc")).is_none(), "console modules aren't on the host");
        assert!(lookup(r"C:\Windows\System32\kernel32.dll", Name::Name("Sleep")).is_none(), "a path is never loaded");
    }
}
