//! The Core's library loader functions (`LoadLibrary*`, `GetModuleHandle*`, `GetProcAddress`,
//! `GetModuleFileName*`, `FreeLibrary`), which the title's images bind to instead of the host's.
//! The host's loader never saw the title's images, so these answer for them: a DLL the title ships
//! is loaded through the kernel (mapped, bound, started), `GetModuleHandle(NULL)` is the title's
//! executable, and `GetProcAddress` resolves through the binder, so the title finds the Core's own
//! functions there as well. Everything else goes to the host, by bare name from System32 only.

use windows::Win32::Foundation::{FreeLibrary, HMODULE, SetLastError, WIN32_ERROR};
use windows::Win32::Globalization::{CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar, WideCharToMultiByte};
use windows::Win32::System::LibraryLoader::{
    DisableThreadLibraryCalls, GetModuleFileNameW, GetModuleHandleW, LOAD_LIBRARY_FLAGS, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::HSTRING;
use xsemu_loader::Export as ImageExport;

use crate::{Export, Name, Route, Source, file_name, is_bare_name, source, title};

/// `LoadLibraryEx` flags that open a module as data or resources: no code of it runs.
const AS_DATA: u32 = 0x2 | 0x20 | 0x40;
/// `DONT_RESOLVE_DLL_REFERENCES`: mapped without its imports or `DllMain`. Not supported.
const DONT_RESOLVE: u32 = 0x1;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_NOT_SUPPORTED: u32 = 50;

const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_MOD_NOT_FOUND: u32 = 126;
const ERROR_PROC_NOT_FOUND: u32 = 127;
const ERROR_DLL_INIT_FAILED: u32 = 1114;

/// The families and names these functions take over.
pub fn exports() -> Vec<Export> {
    let functions: [(&'static str, u64); 11] = [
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
        ("DisableThreadLibraryCalls", disable_thread_library_calls as *const () as u64),
    ];
    let families = ["api-ms-win-core-libraryloader", "kernel32", "kernelbase"];
    let rtl = ["api-ms-win-core-rtlsupport", "kernel32", "kernelbase", "ntdll"].map(|family| Export {
        family,
        name: "RtlPcToFileHeader",
        address: rtl_pc_to_file_header as *const () as u64,
    });
    families.iter().flat_map(|&family| functions.iter().map(move |&(name, address)| Export { family, name, address })).chain(rtl).collect()
}

/// `RtlPcToFileHeader(pc, base out)`: the base of the image that holds `pc`, or null. A title image the Core mapped
/// answers here, since the host's loader never saw it; MSVC's runtime asks this of a C++ exception's throw
/// information to find the image its offsets are relative to, and without it a title's exceptions can't be caught.
/// Any other address goes to the host.
unsafe extern "system" fn rtl_pc_to_file_header(pc: *const core::ffi::c_void, base: *mut *mut core::ffi::c_void) -> *mut core::ffi::c_void {
    let found = match xsemu_loader::map::image_holding(pc as u64) {
        Some(b) => b as *mut core::ffi::c_void,
        // SAFETY: the title's arguments, passed on as the host function takes them.
        None => return unsafe { windows::Win32::System::Diagnostics::Debug::RtlPcToFileHeader(pc, base) },
    };
    if !base.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *base = found };
    }
    found
}

fn fail<T: Default>(code: u32) -> T {
    // SAFETY: sets this thread's last-error value.
    unsafe { SetLastError(WIN32_ERROR(code)) };
    T::default()
}

/// A NUL-terminated UTF-16 string, or `None` for a null pointer.
pub(crate) fn wide(p: *const u16) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: the caller passed a NUL-terminated string, as the Windows function requires.
    let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
    // SAFETY: `len` code units precede the NUL.
    Some(String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) }))
}

/// A NUL-terminated string in the ANSI code page, as the `A` functions take module names and paths.
pub(crate) fn ansi(p: *const u8) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: the caller passed a NUL-terminated string, as the Windows function requires.
    let bytes = unsafe { std::ffi::CStr::from_ptr(p.cast()) }.to_bytes();
    if bytes.is_empty() {
        return Some(String::new());
    }
    // SAFETY: converts our byte slice into a buffer sized by the first call.
    let wide = unsafe {
        let n = MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, None);
        let mut out = vec![0u16; n.max(0) as usize];
        let n = MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, Some(&mut out));
        out.truncate(n.max(0) as usize);
        out
    };
    Some(String::from_utf16_lossy(&wide))
}

/// `text` in the ANSI code page, for the `A` functions' output.
fn to_ansi(text: &str) -> Vec<u8> {
    let wide: Vec<u16> = text.encode_utf16().collect();
    if wide.is_empty() {
        return Vec::new();
    }
    // SAFETY: converts our UTF-16 slice into a buffer sized by the first call.
    unsafe {
        let n = WideCharToMultiByte(CP_ACP, 0, &wide, None, None, None);
        let mut out = vec![0u8; n.max(0) as usize];
        let n = WideCharToMultiByte(CP_ACP, 0, &wide, Some(&mut out), None, None);
        out.truncate(n.max(0) as usize);
        out
    }
}

/// A function name: bytes, not code-page text, as export names are.
fn function_name(p: *const u8) -> String {
    // SAFETY: the caller passed a NUL-terminated name, as GetProcAddress requires.
    unsafe { std::ffi::CStr::from_ptr(p.cast()) }.to_string_lossy().into_owned()
}

/// The file name a path or module name ends in.
fn leaf(name: &str) -> &str {
    name.rsplit(['\\', '/']).next().unwrap_or(name)
}

/// Loads `name` as `LoadLibraryEx` with `flags` does. A DLL the title ships runs, so it can't be
/// opened as data; a host module may be, from System32 like any other. Search-path flags give way
/// to System32.
fn load(name: Option<String>, flags: u32) -> u64 {
    let Some(name) = name else { return fail(ERROR_INVALID_PARAMETER) };
    if flags & DONT_RESOLVE != 0 {
        return fail(ERROR_NOT_SUPPORTED);
    }
    if let Some(t) = title::get()
        && t.binder.title().ships(leaf(&name))
    {
        if flags & AS_DATA != 0 {
            return fail(ERROR_NOT_SUPPORTED);
        }
        return t.load_dll(leaf(&name)).unwrap_or_else(|_| fail(ERROR_DLL_INIT_FAILED));
    }
    if !is_bare_name(&name) || source(&name, false) == Source::Console {
        return fail(ERROR_MOD_NOT_FOUND);
    }
    let flags = LOAD_LIBRARY_FLAGS(flags & AS_DATA) | LOAD_LIBRARY_SEARCH_SYSTEM32;
    // SAFETY: loads a host module by bare name from System32.
    match unsafe { LoadLibraryExW(&HSTRING::from(name.as_str()), None, flags) } {
        Ok(h) => h.0 as u64,
        Err(e) => fail(e.code().0 as u32 & 0xffff),
    }
}

extern "system" fn load_library_a(name: *const u8) -> u64 {
    load(ansi(name), 0)
}

extern "system" fn load_library_w(name: *const u16) -> u64 {
    load(wide(name), 0)
}

extern "system" fn load_library_ex_a(name: *const u8, file: usize, flags: u32) -> u64 {
    if file != 0 {
        return fail(ERROR_INVALID_PARAMETER);
    }
    load(ansi(name), flags)
}

extern "system" fn load_library_ex_w(name: *const u16, file: usize, flags: u32) -> u64 {
    if file != 0 {
        return fail(ERROR_INVALID_PARAMETER);
    }
    load(wide(name), flags)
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
            let base = t.binder.title().base(leaf(&name)).filter(|&b| t.refused(b).is_none());
            return base.unwrap_or_else(|| fail(ERROR_MOD_NOT_FOUND));
        }
    }
    if !is_bare_name(&name) {
        return fail(ERROR_MOD_NOT_FOUND);
    }
    // SAFETY: looks up an already loaded host module by name.
    unsafe { GetModuleHandleW(&HSTRING::from(name.as_str())) }.map_or_else(|_| fail(ERROR_MOD_NOT_FOUND), |h| h.0 as u64)
}

extern "system" fn get_module_handle_a(name: *const u8) -> u64 {
    module_handle(ansi(name))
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
    let owned;
    let symbol = if (name as usize) >> 16 == 0 {
        Name::Ordinal(name as usize as u16)
    } else {
        owned = function_name(name);
        Name::Name(&owned)
    };
    let title = title::get();
    if title.is_some_and(|t| t.refused(module).is_some()) {
        return fail(ERROR_MOD_NOT_FOUND);
    }
    if let Some(exe) = title.and_then(|t| t.exe()).filter(|e| e.base == module) {
        let export = match symbol {
            Name::Name(n) => exe.exports.by_name(n),
            Name::Ordinal(o) => exe.exports.by_ordinal(o),
        };
        return match export {
            Some(ImageExport::Rva(rva)) => exe.base + u64::from(*rva),
            Some(ImageExport::Forward(to)) => forward(to),
            None => fail(ERROR_PROC_NOT_FOUND),
        };
    }
    let Some(file) = module_name(module) else { return fail(ERROR_MOD_NOT_FOUND) };
    let route = match title {
        Some(t) => {
            if !t.binder.title().ships(&file) {
                crate::host::warm(&file);
            }
            t.locked(|| t.binder.route(&file_name(&file), symbol))
        }
        None => crate::host::lookup(&file, symbol).map_or(Route::Missing(Source::Host), Route::Host),
    };
    match route {
        Route::Core(a) | Route::Title(a) | Route::Host(a) => a,
        Route::Missing(_) | Route::Withheld => fail(ERROR_PROC_NOT_FOUND),
    }
}

/// Where an executable's forwarder (`module.function` or `module.#N`) leads.
fn forward(to: &str) -> u64 {
    let (Some(t), Some((module, function))) = (title::get(), to.rsplit_once('.')) else { return fail(ERROR_PROC_NOT_FOUND) };
    let ordinal = function.strip_prefix('#').and_then(|n| n.parse().ok());
    let name = ordinal.map_or(Name::Name(function), Name::Ordinal);
    if !t.binder.title().ships(module) {
        crate::host::warm(module);
    }
    match t.locked(|| t.binder.route(&file_name(module), name)) {
        Route::Core(a) | Route::Title(a) | Route::Host(a) => a,
        Route::Missing(_) | Route::Withheld => fail(ERROR_PROC_NOT_FOUND),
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
    copy_out(&to_ansi(&path), out, size)
}

extern "system" fn free_library(module: u64) -> i32 {
    if title::get().is_some_and(|t| module_name_is_title(t, module)) {
        return 1;
    }
    // SAFETY: releases a host module the title loaded through `load`.
    unsafe { FreeLibrary(HMODULE(module as *mut _)) }.map_or_else(|_| 0, |_| 1)
}

/// Turns a title image's thread calls off; a host module's go to the host.
extern "system" fn disable_thread_library_calls(module: u64) -> i32 {
    if let Some(t) = title::get().filter(|t| module_name_is_title(t, module)) {
        // As on Windows, an image with TLS of its own keeps its thread calls (its TLS needs them),
        // and the call fails.
        if t.binder.title().images().iter().any(|i| i.base == module && i.tls.is_some()) {
            return fail(ERROR_INVALID_PARAMETER);
        }
        crate::start::disable_thread_calls(module);
        return 1;
    }
    // SAFETY: the host's function, given what the title passed.
    unsafe { DisableThreadLibraryCalls(HMODULE(module as *mut _)) }.map_or_else(|_| 0, |_| 1)
}

fn module_name_is_title(t: &title::Title, module: u64) -> bool {
    t.exe().is_some_and(|e| e.base == module) || t.binder.title().at(module).is_some()
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{GetExitCodeThread, INFINITE, WaitForSingleObject};

    use super::*;
    use xsemu_loader::testpe::{DLL_MAIN_CALLS, DLL_MAIN_RESULT, TLS_CALLBACK_CALLS};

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
        let mut refusing = sample.clone();
        refusing[DLL_MAIN_RESULT] = 0;
        std::fs::write(dir.join("nodll.dll"), &refusing).unwrap();
        let mut needs = sample.clone();
        needs[0xa00..0xa0a].copy_from_slice(b"nodll.dll\0");
        std::fs::write(dir.join("needs.dll"), &needs).unwrap();
        std::fs::write(dir.join("quiet.dll"), xsemu_loader::testpe::Builder::sample().without_tls().build()).unwrap();
        let binder = Binder::new(core_exports(), TitleDlls::mapped(&dir).unwrap(), crate::host::lookup, Box::new(|_| 0xdead));
        let t = title::install(binder).unwrap();
        // This thread loads and starts title DLLs, whose start-up code reads their TLS: a title thread.
        crate::start::prepare_thread().unwrap();
        let pe = xsemu_loader::Pe::parse(&sample).unwrap();
        let mut image = vec![0; pe.size_of_image as usize];
        let exports = xsemu_loader::lay_out(&pe, &sample, &mut image, 0x7ff0_0000_0000).unwrap().exports;
        t.set_exe(title::Exe { path: dir.join("Game.exe"), base: 0x7ff0_0000_0000, len: 0x1000, exports });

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
        assert_eq!(
            (counter(first, TLS_CALLBACK_CALLS + 4), counter(first, DLL_MAIN_CALLS + 4)),
            (1, 1),
            "its TLS callback and DllMain ran once"
        );

        let mut held = std::ptr::null_mut();
        // SAFETY: an address inside the DLL just mapped, and an out pointer of ours.
        let found = unsafe { rtl_pc_to_file_header((first + 0x1040) as *const _, &mut held) } as u64;
        assert_eq!((found, held as u64), (first, first), "a title image's address is in that image");
        let ours = rtl_pc_to_file_header as *const core::ffi::c_void;
        // SAFETY: an address in this test's own executable, which the host loaded.
        let host = unsafe { rtl_pc_to_file_header(ours, &mut held) } as u64;
        // SAFETY: the host's handle of this process's executable.
        assert_eq!(host, unsafe { GetModuleHandleW(None) }.unwrap().0 as u64, "any other address is the host's");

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

        let quiet = load_library_w(w("quiet.dll").as_ptr());
        assert_ne!(quiet, 0);
        assert_eq!(disable_thread_library_calls(quiet), 1);
        assert_eq!(disable_thread_library_calls(first), 0, "an image with TLS keeps its thread calls");
        let calls = |base: u64, reason: u64| (counter(base, DLL_MAIN_CALLS + reason * 4), counter(base, TLS_CALLBACK_CALLS + reason * 4));
        let (attached, detached, quiet_before) = (calls(first, 2), calls(first, 3), calls(quiet, 2).0);
        let plain = xsemu_telemetry::thread::spawn("test-plain", xsemu_telemetry::thread::Role::Title, move || {
            // SAFETY: the sample's TLS reader, on a thread nobody prepared by hand.
            let f: unsafe extern "system" fn() -> u32 = unsafe { std::mem::transmute((first + 0x1040) as usize) };
            // SAFETY: as above.
            unsafe { f() }
        })
        .unwrap();
        assert_eq!(plain.join().unwrap(), 0x0707_0707, "every new thread gets the title's TLS");
        let (now_attached, now_detached) = (calls(first, 2), calls(first, 3));
        assert!(now_attached.0 > attached.0 && now_attached.1 > attached.1, "thread attach: {attached:?} → {now_attached:?}");
        assert!(now_detached.0 > detached.0 && now_detached.1 > detached.1, "thread detach: {detached:?} → {now_detached:?}");
        assert_eq!(calls(quiet, 2).0, quiet_before, "no thread calls after DisableThreadLibraryCalls");

        // A title thread that starts while an image starts (a DllMain starting a worker) waits for
        // that start, then gets the image's thread attach before its own code runs.
        unsafe extern "system" fn attaches(base: *mut std::ffi::c_void) -> u32 {
            counter(base as u64, DLL_MAIN_CALLS + 8)
        }
        let image = t.binder.title().images().into_iter().find(|i| i.base == second).unwrap();
        let before = calls(second, 2).0;
        let worker = t.locked(|| {
            crate::start::starting(second);
            // SAFETY: a start routine of the right shape, with the image's base as its parameter.
            let worker =
                unsafe { crate::threads::create_thread(std::ptr::null(), 0, Some(attaches), second as *mut _, 0, std::ptr::null_mut()) };
            assert_ne!(worker, 0);
            // SAFETY: the handle create_thread returned.
            let waited = unsafe { WaitForSingleObject(HANDLE(worker as *mut _), 200) };
            assert_eq!(waited, WAIT_TIMEOUT, "it waits for the start to end");
            crate::start::started(&image, false);
            worker
        });
        let mut seen = 0;
        // SAFETY: the handle create_thread returned, waited on and closed once.
        unsafe {
            assert_eq!(WaitForSingleObject(HANDLE(worker as *mut _), INFINITE), WAIT_OBJECT_0);
            GetExitCodeThread(HANDLE(worker as *mut _), &mut seen).unwrap();
            CloseHandle(HANDLE(worker as *mut _)).unwrap();
        }
        assert!(seen >= before + 2, "its attach as it started and the one it missed: {before} → {seen}");

        assert_eq!(get_proc_address(0x7ff0_0000_0000, c"Entry".as_ptr().cast()), 0x7ff0_0000_1000, "the executable's own export");
        assert_eq!(get_proc_address(0x7ff0_0000_0000, 7 as *const u8), 0, "a forwarder to a module nobody has");

        assert_eq!(
            t.binder.title().host_imports("needs.dll"),
            ["gfx.dll", "kernel.dll"],
            "the host modules a load binds to, its shipped DLL's too, read before the title's lock"
        );
        assert_eq!(load_library_w(w("nodll.dll").as_ptr()), 0, "its DllMain returned FALSE");
        assert_eq!(load_library_w(w("nodll.dll").as_ptr()), 0, "and it stays refused");
        assert_eq!(get_module_handle_w(w("nodll.dll").as_ptr()), 0);
        assert_eq!(t.binder.route("nodll.dll", Name::Name("Entry")), Route::Missing(Source::Title), "nor any export");
        assert_eq!(load_library_w(w("needs.dll").as_ptr()), 0, "a DLL importing from a refused one is refused too");

        assert_eq!(load_library_ex_w(w("second.dll").as_ptr(), 0, 0x2), 0, "a title DLL can't be opened as data");
        assert_ne!(load_library_ex_w(w("kernel32.dll").as_ptr(), 0, 0x2), 0, "a host module can");
        assert_eq!(load_library_ex_w(w("kernel32.dll").as_ptr(), 0, 0x1), 0, "no load without its references");

        assert_eq!(free_library(first), 1);
        assert_eq!(load_library_w(w(r"C:\elsewhere\payload.dll").as_ptr()), 0, "never a path outside the title");
        assert_eq!(load_library_w(w("xmem.dll").as_ptr()), 0, "console modules aren't the host's");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
