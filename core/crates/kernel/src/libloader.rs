//! The Core's library loader functions (`LoadLibrary*`, `GetModuleHandle*`, `GetProcAddress`,
//! `GetModuleFileName*`, `FreeLibrary`), which the title's images bind to instead of the host's.
//! The host's loader never saw the title's images, so these answer for them: a DLL the title ships
//! is loaded through the kernel (mapped, bound, started), `GetModuleHandle(NULL)` is the title's
//! executable, and `GetProcAddress` resolves through the binder, so the title finds the Core's own
//! functions there as well. Everything else goes to the host, by bare name from System32 only.

use windows::Win32::Foundation::{FreeLibrary, HMODULE, SetLastError, WIN32_ERROR};
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::HSTRING;

use crate::{Export, Name, Route, Source, file_name, is_bare_name, source, title};

const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_MOD_NOT_FOUND: u32 = 126;
const ERROR_PROC_NOT_FOUND: u32 = 127;
const ERROR_DLL_INIT_FAILED: u32 = 1114;

/// The families and names these functions take over.
pub fn exports() -> Vec<Export> {
    let functions: [(&'static str, u64); 10] = [
        ("LoadLibraryA", load_library_a as *const () as u64),
        ("LoadLibraryW", load_library_w as *const () as u64),
        ("LoadLibraryExA", load_library_ex_a as *const () as u64),
        ("LoadLibraryExW", load_library_ex_w as *const () as u64),
        ("GetModuleHandleA", get_module_handle_a as *const () as u64),
        ("GetModuleHandleW", get_module_handle_w as *const () as u64),
        ("GetProcAddress", get_proc_address as *const () as u64),
        ("GetModuleFileNameA", get_module_file_name_a as *const () as u64),
        ("GetModuleFileNameW", get_module_file_name_w as *const () as u64),
        ("FreeLibrary", free_library as *const () as u64),
    ];
    let families = ["api-ms-win-core-libraryloader", "kernel32", "kernelbase"];
    families.iter().flat_map(|&family| functions.iter().map(move |&(name, address)| Export { family, name, address })).collect()
}

fn fail<T: Default>(code: u32) -> T {
    // SAFETY: sets this thread's last-error value.
    unsafe { SetLastError(WIN32_ERROR(code)) };
    T::default()
}

/// A NUL-terminated UTF-16 string, or `None` for a null pointer.
fn wide(p: *const u16) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: the caller passed a NUL-terminated string, as the Windows function requires.
    let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
    // SAFETY: `len` code units precede the NUL.
    Some(String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) }))
}

/// A NUL-terminated ANSI string, read as UTF-8 (module and function names are ASCII).
fn narrow(p: *const u8) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: the caller passed a NUL-terminated string, as the Windows function requires.
    Some(unsafe { std::ffi::CStr::from_ptr(p.cast()) }.to_string_lossy().into_owned())
}

/// The file name a path or module name ends in.
fn leaf(name: &str) -> &str {
    name.rsplit(['\\', '/']).next().unwrap_or(name)
}

fn load(name: Option<String>) -> u64 {
    let Some(name) = name else { return fail(ERROR_MOD_NOT_FOUND) };
    if let Some(t) = title::get()
        && t.binder.title().ships(leaf(&name))
    {
        return t.load_dll(leaf(&name)).unwrap_or_else(|_| fail(ERROR_DLL_INIT_FAILED));
    }
    if !is_bare_name(&name) || source(&name, false) == Source::Console {
        return fail(ERROR_MOD_NOT_FOUND);
    }
    // SAFETY: loads a host module by bare name from System32.
    match unsafe { LoadLibraryExW(&HSTRING::from(name.as_str()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) } {
        Ok(h) => h.0 as u64,
        Err(e) => fail(e.code().0 as u32 & 0xffff),
    }
}

extern "system" fn load_library_a(name: *const u8) -> u64 {
    load(narrow(name))
}

extern "system" fn load_library_w(name: *const u16) -> u64 {
    load(wide(name))
}

extern "system" fn load_library_ex_a(name: *const u8, _file: usize, _flags: u32) -> u64 {
    load(narrow(name))
}

extern "system" fn load_library_ex_w(name: *const u16, _file: usize, _flags: u32) -> u64 {
    load(wide(name))
}

fn module_handle(name: Option<String>) -> u64 {
    let title = title::get();
    let Some(name) = name else {
        return match title.and_then(|t| t.exe()) {
            Some(exe) => exe.base,
            // SAFETY: this process's own executable.
            None => unsafe { GetModuleHandleW(None) }.map_or(0, |h| h.0 as u64),
        };
    };
    if let Some(t) = title {
        if let Some(exe) = t.exe().filter(|e| e.path.file_name().is_some_and(|f| f.eq_ignore_ascii_case(leaf(&name)))) {
            return exe.base;
        }
        if t.binder.title().ships(leaf(&name)) {
            return t.binder.title().base(leaf(&name)).unwrap_or_else(|| fail(ERROR_MOD_NOT_FOUND));
        }
    }
    if !is_bare_name(&name) {
        return fail(ERROR_MOD_NOT_FOUND);
    }
    // SAFETY: looks up an already loaded host module by name.
    unsafe { GetModuleHandleW(&HSTRING::from(name.as_str())) }.map_or_else(|_| fail(ERROR_MOD_NOT_FOUND), |h| h.0 as u64)
}

extern "system" fn get_module_handle_a(name: *const u8) -> u64 {
    module_handle(narrow(name))
}

extern "system" fn get_module_handle_w(name: *const u16) -> u64 {
    module_handle(wide(name))
}

/// The file name of a title image or host module, by handle.
fn module_name(module: u64) -> Option<String> {
    if let Some(t) = title::get() {
        if let Some(exe) = t.exe().filter(|e| e.base == module) {
            return exe.path.file_name().map(|f| f.to_string_lossy().into_owned());
        }
        if let Some((file, _)) = t.binder.title().at(module) {
            return Some(file);
        }
    }
    let path = host_file_name(module)?;
    Some(leaf(&path).to_owned())
}

fn host_file_name(module: u64) -> Option<String> {
    let mut buf = vec![0u16; 1024];
    // SAFETY: fills our buffer with the path of a host module.
    let n = unsafe { GetModuleFileNameW(Some(HMODULE(module as *mut _)), &mut buf) } as usize;
    (n > 0 && n < buf.len()).then(|| String::from_utf16_lossy(&buf[..n]))
}

extern "system" fn get_proc_address(module: u64, name: *const u8) -> u64 {
    let Some(file) = module_name(module) else { return fail(ERROR_MOD_NOT_FOUND) };
    let owned;
    let symbol = if (name as usize) >> 16 == 0 {
        Name::Ordinal(name as usize as u16)
    } else {
        owned = narrow(name).unwrap_or_default();
        Name::Name(&owned)
    };
    let route = match title::get() {
        Some(t) => t.binder.route(&file_name(&file), symbol),
        None => crate::host::lookup(&file, symbol).map_or(Route::Missing(Source::Host), Route::Host),
    };
    match route {
        Route::Core(a) | Route::Title(a) | Route::Host(a) => a,
        Route::Missing(_) => fail(ERROR_PROC_NOT_FOUND),
    }
}

/// The path of a title image or host module, by handle; 0 is the title's executable.
fn module_path(module: u64) -> Option<String> {
    if let Some(t) = title::get() {
        if let Some(exe) = t.exe().filter(|e| module == 0 || e.base == module) {
            return Some(exe.path.to_string_lossy().into_owned());
        }
        if let Some((_, path)) = t.binder.title().at(module) {
            return Some(path.to_string_lossy().into_owned());
        }
    }
    host_file_name(module)
}

/// Copies `text` into a caller's buffer of `size` units as GetModuleFileName does: truncated and
/// NUL-terminated, returning the size with ERROR_INSUFFICIENT_BUFFER when it doesn't fit.
fn copy_out<T: Copy + Default>(text: &[T], out: *mut T, size: u32) -> u32 {
    let size = size as usize;
    if out.is_null() || size == 0 {
        return fail(ERROR_INSUFFICIENT_BUFFER);
    }
    let n = text.len().min(size - 1);
    // SAFETY: the caller's buffer holds `size` units; we write `n + 1 <= size`.
    unsafe {
        std::ptr::copy_nonoverlapping(text.as_ptr(), out, n);
        *out.add(n) = T::default();
    }
    if n < text.len() {
        let _: u32 = fail(ERROR_INSUFFICIENT_BUFFER);
        size as u32
    } else {
        n as u32
    }
}

extern "system" fn get_module_file_name_w(module: u64, out: *mut u16, size: u32) -> u32 {
    let Some(path) = module_path(module) else { return fail(ERROR_MOD_NOT_FOUND) };
    copy_out(&path.encode_utf16().collect::<Vec<_>>(), out, size)
}

extern "system" fn get_module_file_name_a(module: u64, out: *mut u8, size: u32) -> u32 {
    let Some(path) = module_path(module) else { return fail(ERROR_MOD_NOT_FOUND) };
    copy_out(path.as_bytes(), out, size)
}

extern "system" fn free_library(module: u64) -> i32 {
    if title::get().is_some_and(|t| module_name_is_title(t, module)) {
        return 1;
    }
    // SAFETY: releases a host module the title loaded through `load`.
    unsafe { FreeLibrary(HMODULE(module as *mut _)) }.map_or_else(|_| 0, |_| 1)
}

fn module_name_is_title(t: &title::Title, module: u64) -> bool {
    t.exe().is_some_and(|e| e.base == module) || t.binder.title().at(module).is_some()
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::{Binder, TitleDlls, core_exports};

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn counter(base: u64, rva: u64) -> u32 {
        // SAFETY: a counter in the sample's .data.
        unsafe { *((base + rva) as *const u32) }
    }

    #[test]
    fn the_title_loads_finds_and_names_its_modules_through_the_core() {
        let dir = std::env::temp_dir().join(format!("xsemu-libloader-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sample = xsemu_loader::testpe::Builder::sample().build();
        std::fs::write(dir.join("First.dll"), &sample).unwrap();
        std::fs::write(dir.join("second.dll"), &sample).unwrap();
        let binder = Binder::new(core_exports(), TitleDlls::mapped(&dir).unwrap(), crate::host::lookup, Box::new(|_| 0xdead));
        let t = title::install(binder).unwrap();
        t.set_exe(title::Exe { path: dir.join("Game.exe"), base: 0x7ff0_0000_0000 });

        // A title thread already running when a DLL with TLS is loaded.
        let (go, wait) = mpsc::channel::<u64>();
        let reader = xsemu_telemetry::thread::spawn("test-title", xsemu_telemetry::thread::Role::Title, move || {
            crate::start::prepare_thread().unwrap();
            let base = wait.recv().unwrap();
            // SAFETY: the sample's TLS reader, on a prepared thread, for an image loaded since.
            let f: unsafe extern "system" fn() -> u32 = unsafe { std::mem::transmute((base + 0x1040) as usize) };
            // SAFETY: as above.
            unsafe { f() }
        })
        .unwrap();

        let first = load_library_w(w("first.dll").as_ptr());
        assert_ne!(first, 0);
        assert_eq!(load_library_ex_a(c"FIRST.DLL".as_ptr().cast(), 0, 0), first, "loaded once, any case");
        assert_eq!((counter(first, 0x2108), counter(first, 0x210c)), (1, 1), "its TLS callback and DllMain ran once");

        assert_eq!(get_module_handle_w(std::ptr::null()), 0x7ff0_0000_0000, "NULL is the title's executable");
        assert_eq!(get_module_handle_a(c"game.exe".as_ptr().cast()), 0x7ff0_0000_0000);
        assert_eq!(get_module_handle_w(w("first.dll").as_ptr()), first);
        assert_eq!(get_module_handle_w(w("second.dll").as_ptr()), 0, "shipped but not loaded yet");
        assert_ne!(get_module_handle_w(w("kernel32.dll").as_ptr()), 0, "the host's");

        assert_eq!(get_proc_address(first, c"Entry".as_ptr().cast()), first + 0x1000);
        assert_eq!(get_proc_address(first, 5 as *const u8), first + 0x1000, "by ordinal");
        assert_eq!(get_proc_address(first, c"Nope".as_ptr().cast()), 0);
        let kernel32 = get_module_handle_w(w("kernel32.dll").as_ptr());
        assert_eq!(get_proc_address(kernel32, c"LoadLibraryW".as_ptr().cast()), load_library_w as *const () as u64, "the Core's own");
        assert_eq!(get_proc_address(kernel32, c"Sleep".as_ptr().cast()), crate::host::lookup("kernel32.dll", Name::Name("Sleep")).unwrap());

        let mut buf = [0u16; 260];
        let n = get_module_file_name_w(0, buf.as_mut_ptr(), buf.len() as u32) as usize;
        assert_eq!(String::from_utf16_lossy(&buf[..n]), dir.join("Game.exe").to_string_lossy());
        let n = get_module_file_name_w(first, buf.as_mut_ptr(), buf.len() as u32) as usize;
        assert_eq!(String::from_utf16_lossy(&buf[..n]), dir.join("First.dll").to_string_lossy(), "the file's own case");
        let mut small = [0u8; 4];
        assert_eq!(get_module_file_name_a(first, small.as_mut_ptr(), 4), 4, "truncated: the buffer's size");
        assert_eq!(small[3], 0);

        let second = load_library_w(w("second.dll").as_ptr());
        assert!(second != 0 && second != first);
        go.send(second).unwrap();
        assert_eq!(reader.join().unwrap(), 0x0707_0707, "a thread already running gets the late DLL's TLS block");

        assert_eq!(free_library(first), 1);
        assert_eq!(load_library_w(w(r"C:\elsewhere\payload.dll").as_ptr()), 0, "never a path outside the title");
        assert_eq!(load_library_w(w("xmem.dll").as_ptr()), 0, "console modules aren't the host's");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
