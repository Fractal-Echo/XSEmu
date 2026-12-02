//! Host passthrough: an import the host's Windows serves is bound to the host's own function.
//! Modules load from System32 only (API sets resolve there too), never from the title's folder or
//! the current directory, and each loads once.

use std::collections::HashMap;
use std::ffi::CString;
use std::sync::Mutex;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{HSTRING, PCSTR};

use crate::Name;

/// Loaded host modules by lower-case name; `None` when the host doesn't have one.
static MODULES: Mutex<Option<HashMap<String, Option<usize>>>> = Mutex::new(None);

fn module(name: &str) -> Option<HMODULE> {
    let mut guard = MODULES.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let handle = *map.entry(name.to_ascii_lowercase()).or_insert_with(|| {
        // SAFETY: loads a system module by name from System32; the handle is kept for the process.
        unsafe { LoadLibraryExW(&HSTRING::from(name), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok().map(|h| h.0 as usize)
    });
    handle.map(|h| HMODULE(h as *mut _))
}

/// The host's address of `name` in `module`, or `None` when the host doesn't have it.
pub fn lookup(module_name: &str, name: Name<'_>) -> Option<u64> {
    if !crate::is_bare_name(module_name) {
        return None;
    }
    let m = module(module_name)?;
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
