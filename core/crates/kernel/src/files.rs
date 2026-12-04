//! The file functions titles use, owned by the Core so every path lands where [`Sandbox`] says:
//! the package read-only, everything else under the sandbox folder. The other path-taking file
//! functions are withheld ([`crate::withheld`]), so none reaches the PC's files unmapped.
//!
//! [`confine`] is the backstop: the sandbox folder gets a low mandatory label, and the process
//! drops to low integrity before the title runs. From then on the OS refuses writes to anything
//! not labelled low, whatever code makes them: the UCRT's own calls, host DLLs, COM.

use std::ffi::c_void;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::Export;
use crate::libloader::{ansi, wide};
use crate::sandbox::{Place, Sandbox};
use crate::{Name, host};

const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_ALREADY_EXISTS: u32 = 183;
const INVALID_HANDLE: isize = -1;
const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;
const EACCES: i32 = 13;

/// Access rights that write, delete or change a file or its security.
const WRITE_ACCESS: u32 = 0x4000_0000 // GENERIC_WRITE
    | 0x1000_0000 // GENERIC_ALL
    | 0x0200_0000 // MAXIMUM_ALLOWED
    | 0x0001_0000 // DELETE
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x2 // FILE_WRITE_DATA
    | 0x4 // FILE_APPEND_DATA
    | 0x10 // FILE_WRITE_EA
    | 0x40 // FILE_DELETE_CHILD
    | 0x100; // FILE_WRITE_ATTRIBUTES
const CREATE_NEW: u32 = 1;
const CREATE_ALWAYS: u32 = 2;
const OPEN_EXISTING: u32 = 3;
const OPEN_ALWAYS: u32 = 4;
const TRUNCATE_EXISTING: u32 = 5;
const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
const MOVEFILE_DELAY_UNTIL_REBOOT: u32 = 4;
const ERROR_IO_PENDING: u32 = 997;
const FILE_RENAME_INFO: u32 = 3;
const FILE_RENAME_INFO_EX: u32 = 22;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLastError() -> u32;
    fn ReadFile(file: isize, buffer: *mut c_void, len: u32, read: *mut u32, overlapped: *mut c_void) -> i32;
    fn ReadFileEx(file: isize, buffer: *mut c_void, len: u32, overlapped: *mut c_void, routine: *const c_void) -> i32;
    fn WriteFile(file: isize, buffer: *const c_void, len: u32, written: *mut u32, overlapped: *mut c_void) -> i32;
    fn WriteFileEx(file: isize, buffer: *const c_void, len: u32, overlapped: *mut c_void, routine: *const c_void) -> i32;
    fn ReadProcessMemory(process: isize, from: *const c_void, into: *mut c_void, len: usize, read: *mut usize) -> i32;
    fn GetFullPathNameW(name: *const u16, len: u32, buffer: *mut u16, file_part: *mut *mut u16) -> u32;
    fn CreateFileW(name: *const u16, access: u32, share: u32, sa: *const c_void, disposition: u32, flags: u32, template: isize) -> isize;
    fn CreateFile2(name: *const u16, access: u32, share: u32, disposition: u32, params: *const c_void) -> isize;
    fn DeleteFileW(name: *const u16) -> i32;
    fn CreateDirectoryW(name: *const u16, sa: *const c_void) -> i32;
    fn RemoveDirectoryW(name: *const u16) -> i32;
    fn SetFileAttributesW(name: *const u16, attributes: u32) -> i32;
    fn GetFileAttributesW(name: *const u16) -> u32;
    fn GetFileAttributesExW(name: *const u16, level: u32, info: *mut c_void) -> i32;
    fn FindFirstFileW(name: *const u16, data: *mut c_void) -> isize;
    fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    fn GetDiskFreeSpaceExW(dir: *const u16, available: *mut u64, total: *mut u64, free: *mut u64) -> i32;
    fn SetFileInformationByHandle(file: isize, class: u32, info: *const c_void, size: u32) -> i32;
    fn DeviceIoControl(
        device: isize,
        code: u32,
        input: *const c_void,
        input_len: u32,
        output: *mut c_void,
        output_len: u32,
        returned: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn SetLastError(code: u32);
    fn GetCurrentProcess() -> isize;
    fn CloseHandle(handle: isize) -> i32;
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(text: *const u16, revision: u32, sd: *mut *mut c_void, len: *mut u32) -> i32;
    fn GetSecurityDescriptorSacl(sd: *const c_void, present: *mut i32, sacl: *mut *mut c_void, defaulted: *mut i32) -> i32;
    fn GetSecurityDescriptorDacl(sd: *const c_void, present: *mut i32, dacl: *mut *mut c_void, defaulted: *mut i32) -> i32;
    fn SetNamedSecurityInfoW(
        name: *const u16,
        object: u32,
        info: u32,
        owner: *const c_void,
        group: *const c_void,
        dacl: *const c_void,
        sacl: *const c_void,
    ) -> u32;
    fn OpenProcessToken(process: isize, access: u32, token: *mut isize) -> i32;
    fn ConvertStringSidToSidW(text: *const u16, sid: *mut *mut c_void) -> i32;
    fn GetLengthSid(sid: *const c_void) -> u32;
    fn SetTokenInformation(token: isize, class: u32, info: *const c_void, len: u32) -> i32;
}

/// The families and names these functions take over.
pub fn exports() -> Vec<Export> {
    let win32: [(&'static str, u64); 15] = [
        ("CreateFileW", create_file_w as *const () as u64),
        ("CreateFile2", create_file_2 as *const () as u64),
        ("DeleteFileW", delete_file_w as *const () as u64),
        ("CreateDirectoryW", create_directory_w as *const () as u64),
        ("RemoveDirectoryW", remove_directory_w as *const () as u64),
        ("SetFileAttributesW", set_file_attributes_w as *const () as u64),
        ("GetFileAttributesW", get_file_attributes_w as *const () as u64),
        ("GetFileAttributesA", get_file_attributes_a as *const () as u64),
        ("GetFileAttributesExW", get_file_attributes_ex_w as *const () as u64),
        ("FindFirstFileW", find_first_file_w as *const () as u64),
        ("MoveFileExW", move_file_ex_w as *const () as u64),
        ("GetDiskFreeSpaceExW", get_disk_free_space_ex_w as *const () as u64),
        ("GetTempPathW", get_temp_path_w as *const () as u64),
        ("GetTempPath2W", get_temp_path_w as *const () as u64),
        ("SetFileInformationByHandle", set_file_information_by_handle as *const () as u64),
    ];
    let io = [("DeviceIoControl", device_io_control as *const () as u64)];
    let reads = [
        ("ReadFile", read_file as *const () as u64),
        ("ReadFileEx", read_file_ex as *const () as u64),
        ("WriteFile", write_file as *const () as u64),
        ("WriteFileEx", write_file_ex as *const () as u64),
    ];
    let ucrt: [(&'static str, u64); 4] = [
        ("fopen", fopen as *const () as u64),
        ("_wfopen", wfopen as *const () as u64),
        ("remove", remove as *const () as u64),
        ("_wstat64", wstat64 as *const () as u64),
    ];
    let of = |families: &'static [&'static str], functions: &[(&'static str, u64)]| -> Vec<Export> {
        families.iter().flat_map(|&family| functions.iter().map(move |&(name, address)| Export { family, name, address })).collect()
    };
    [
        of(&["api-ms-win-core-file", "kernel32", "kernelbase"], &win32),
        of(&["api-ms-win-core-io", "kernel32", "kernelbase"], &io),
        of(&["api-ms-win-core-file", "kernel32", "kernelbase"], &reads),
        of(&["api-ms-win-crt-stdio", "api-ms-win-crt-filesystem", "ucrtbase"], &ucrt),
    ]
    .concat()
}

static SANDBOX: OnceLock<Sandbox> = OnceLock::new();
/// The drive folders made under the sandbox so far, one bit per letter.
static DRIVES: AtomicU32 = AtomicU32::new(0);

/// Maps the title's paths from now on: `package` read-only, everything else under `root`, which is
/// made with its temporary folder. Once per process.
pub fn set_sandbox(package: &Path, root: &Path) -> Result<&'static Sandbox, String> {
    let sandbox = Sandbox::new(&package.to_string_lossy(), &root.to_string_lossy());
    std::fs::create_dir_all(sandbox.temp()).map_err(|e| format!("{}: {e}", root.display()))?;
    SANDBOX.set(sandbox).map_err(|_| "the sandbox is already set".to_owned())?;
    Ok(SANDBOX.get().expect("just set"))
}

/// Gives the sandbox folder a low mandatory label, inherited by everything made in it, then drops
/// this process to low integrity: from here on the OS refuses its writes anywhere else. Fails if a
/// write beside the sandbox still goes through.
pub fn confine(root: &Path) -> Result<(), String> {
    let os = |what: &str| format!("{what}: {}", std::io::Error::last_os_error());
    // A low mandatory label, inherited, no write up. Setting it takes the right to change the
    // owner, which a folder the PC made may not give even its owner: then the owner, who may
    // always change the permissions, gives itself full control first.
    let label = |root: &Path| apply_sddl(root, "S:(ML;OICI;NW;;;LW)", SACL);
    if let Err(e) =
        label(root).or_else(|e| if e == 5 { apply_sddl(root, "D:(A;OICI;FA;;;OW)", DACL).and_then(|()| label(root)) } else { Err(e) })
    {
        return Err(format!("labelling {}: {}", root.display(), std::io::Error::from_raw_os_error(e as i32)));
    }
    let mut sid = std::ptr::null_mut();
    let mut token = 0isize;
    // SAFETY: the low integrity SID, our own process token (adjust default), and a
    // TOKEN_MANDATORY_LABEL pointing at the SID, which lives until it's freed below.
    unsafe {
        if ConvertStringSidToSidW(to_wide("S-1-16-4096").as_ptr(), &mut sid) == 0 {
            return Err(os("the low integrity SID"));
        }
        let lowered = if OpenProcessToken(GetCurrentProcess(), 0x0080 | 0x0008, &mut token) == 0 {
            Err(os("opening the process token"))
        } else {
            let label: [usize; 2] = [sid as usize, 0x20];
            let ok = SetTokenInformation(token, 25, label.as_ptr().cast(), 16 + GetLengthSid(sid));
            let result = if ok == 0 { Err(os("lowering the process to low integrity")) } else { Ok(()) };
            CloseHandle(token);
            result
        };
        LocalFree(sid);
        lowered?;
    }
    backstop_holds(root)?;
    CONFINED.store(true, Ordering::Relaxed);
    Ok(())
}

/// Whether the process is confined to the sandbox, its backstop checked ([`confine`]).
static CONFINED: AtomicBool = AtomicBool::new(false);

pub fn confined() -> bool {
    CONFINED.load(Ordering::Relaxed)
}

const DACL: u32 = 0x4;
const SACL: u32 = 0x10;

/// Sets the folder `root`'s DACL or label (`what`) from an SDDL string; the error is the
/// system's.
fn apply_sddl(root: &Path, sddl: &str, what: u32) -> Result<(), u32> {
    let root_w = to_wide(&root.to_string_lossy());
    let mut sd = std::ptr::null_mut();
    let (mut present, mut defaulted, mut acl) = (0, 0, std::ptr::null_mut());
    // SAFETY: converts a constant descriptor into memory freed below; the ACL points into it.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(to_wide(sddl).as_ptr(), 1, &mut sd, std::ptr::null_mut()) == 0 {
            return Err(GetLastError());
        }
        let found = if what == SACL {
            GetSecurityDescriptorSacl(sd, &mut present, &mut acl, &mut defaulted)
        } else {
            GetSecurityDescriptorDacl(sd, &mut present, &mut acl, &mut defaulted)
        };
        let result = if found == 0 {
            Err(GetLastError())
        } else {
            let (dacl, sacl) = if what == SACL { (std::ptr::null(), acl.cast_const()) } else { (acl.cast_const(), std::ptr::null()) };
            match SetNamedSecurityInfoW(root_w.as_ptr(), 1, what, std::ptr::null(), std::ptr::null(), dacl, sacl) {
                0 => Ok(()),
                e => Err(e),
            }
        };
        LocalFree(sd);
        result
    }
}

/// Checks that the process can no longer write beside its sandbox, where it could before.
fn backstop_holds(root: &Path) -> Result<(), String> {
    let Some(beside) = root.parent() else { return Ok(()) };
    let probe = beside.join(format!(".xsemu-backstop-{}", std::process::id()));
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            Err(format!("the process still writes outside its sandbox ({})", beside.display()))
        }
        Err(_) => Ok(()),
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `path` made absolute against the current folder, as Windows resolves a title's relative paths.
fn full_path(path: &str) -> Option<String> {
    let w = to_wide(path);
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: `w` is NUL-terminated; `buf` holds `buf.len()` code units.
        let n = unsafe { GetFullPathNameW(w.as_ptr(), buf.len() as u32, buf.as_mut_ptr(), std::ptr::null_mut()) } as usize;
        match n {
            0 => return None,
            n if n < buf.len() => return Some(String::from_utf16_lossy(&buf[..n])),
            n => buf.resize(n, 0),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    Read,
    Write,
}

/// Where `path` goes on the PC for this use, as a NUL-terminated UTF-16 path, or the error to fail
/// with.
fn host_path(path: Option<String>, used: Use) -> Result<(Vec<u16>, Place), u32> {
    let (Some(sandbox), Some(full)) = (SANDBOX.get(), path.as_deref().and_then(full_path)) else {
        return Err(ERROR_ACCESS_DENIED);
    };
    let place = sandbox.place(&full);
    let (mapped, base) = match &place {
        Place::Writable(p) => {
            drive_folder(sandbox, p);
            (p, sandbox.root())
        }
        Place::ReadOnly(p) if used == Use::Read => (p, sandbox.package()),
        Place::ReadOnly(_) | Place::Denied => return Err(ERROR_ACCESS_DENIED),
    };
    if crosses_link(base, mapped) {
        return Err(ERROR_ACCESS_DENIED);
    }
    Ok((to_wide(mapped), place))
}

/// Whether a folder or file on the way from `base` down to `mapped` is a junction or link, which
/// would lead outside the package or the sandbox. The title can't make one (the reparse-point
/// controls are refused, link creation is withheld), so the ones it could meet are the PC's own.
pub(crate) fn crosses_link(base: &str, mapped: &str) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let Some(rest) = mapped.get(base.len()..) else { return true };
    let mut at = base.to_owned();
    for part in rest.split('\\').filter(|p| !p.is_empty()) {
        at.push('\\');
        at.push_str(part);
        // SAFETY: a NUL-terminated path.
        match unsafe { GetFileAttributesW(to_wide(&at).as_ptr()) } {
            INVALID_FILE_ATTRIBUTES => return false,
            a if a & FILE_ATTRIBUTE_REPARSE_POINT != 0 => return true,
            _ => {}
        }
    }
    false
}

/// Makes the sandbox's folder for the drive `mapped` is on, once.
fn drive_folder(sandbox: &Sandbox, mapped: &str) {
    let Some(rest) = mapped.get(sandbox.root().len()..).and_then(|r| r.strip_prefix('\\')) else { return };
    let b = rest.as_bytes();
    if b.is_empty() || !b[0].is_ascii_uppercase() || b.get(1).is_some_and(|&c| c != b'\\') {
        return;
    }
    let bit = 1 << (b[0] - b'A');
    if DRIVES.load(Ordering::Relaxed) & bit == 0 && std::fs::create_dir_all(format!("{}\\{}", sandbox.root(), b[0] as char)).is_ok() {
        DRIVES.fetch_or(bit, Ordering::Relaxed);
    }
}

/// Where a path the title reads goes on the PC, as a NUL-terminated UTF-16 path, or the Windows
/// error to fail with: for the Core's own readers of title files (DirectStorage).
pub fn read_path(path: &str) -> Result<Vec<u16>, u32> {
    host_path(Some(path.to_owned()), Use::Read).map(|(p, _)| p)
}

fn read<T>(path: Option<String>, failed: T, call: impl FnOnce(*const u16) -> T) -> T {
    match host_path(path, Use::Read) {
        Ok((p, _)) => call(p.as_ptr()),
        Err(e) => fail_with(e, failed),
    }
}

fn write<T>(path: Option<String>, failed: T, call: impl FnOnce(*const u16) -> T) -> T {
    match host_path(path, Use::Write) {
        Ok((p, _)) => call(p.as_ptr()),
        Err(e) => fail_with(e, failed),
    }
}

fn fail_with<T>(code: u32, value: T) -> T {
    // SAFETY: sets this thread's last-error value.
    unsafe { SetLastError(code) };
    value
}

/// Opens a file: a package file only to read, an existing one; anything else in the sandbox.
fn open(name: *const u16, access: u32, disposition: u32, flags: u32, call: impl FnOnce(*const u16, u32) -> isize) -> isize {
    let writes = access & WRITE_ACCESS != 0
        || matches!(disposition, CREATE_NEW | CREATE_ALWAYS | TRUNCATE_EXISTING)
        || flags & FILE_FLAG_DELETE_ON_CLOSE != 0;
    let used = if writes { Use::Write } else { Use::Read };
    match host_path(wide(name), used) {
        Ok((p, Place::ReadOnly(_))) if disposition == OPEN_ALWAYS => {
            let h = call(p.as_ptr(), OPEN_EXISTING);
            if h != INVALID_HANDLE { fail_with(ERROR_ALREADY_EXISTS, h) } else { h }
        }
        Ok((p, _)) => call(p.as_ptr(), disposition),
        Err(e) => fail_with(e, INVALID_HANDLE),
    }
}

extern "system" fn create_file_w(
    name: *const u16,
    access: u32,
    share: u32,
    sa: *const c_void,
    disposition: u32,
    flags: u32,
    template: isize,
) -> isize {
    // SAFETY: the title's arguments, passed on with the path mapped.
    open(name, access, disposition, flags, |p, d| unsafe { CreateFileW(p, access, share, sa, d, flags, template) })
}

extern "system" fn create_file_2(name: *const u16, access: u32, share: u32, disposition: u32, params: *const c_void) -> isize {
    // SAFETY: CREATEFILE2_EXTENDED_PARAMETERS holds its file flags at offset 8.
    let flags = if params.is_null() { 0 } else { unsafe { params.cast::<u32>().add(2).read_unaligned() } };
    // SAFETY: as `create_file_w`.
    open(name, access, disposition, flags, |p, d| unsafe { CreateFile2(p, access, share, d, params) })
}

extern "system" fn delete_file_w(name: *const u16) -> i32 {
    // SAFETY: a mapped, NUL-terminated path.
    write(wide(name), 0, |p| unsafe { DeleteFileW(p) })
}

extern "system" fn create_directory_w(name: *const u16, sa: *const c_void) -> i32 {
    // SAFETY: as above.
    write(wide(name), 0, |p| unsafe { CreateDirectoryW(p, sa) })
}

extern "system" fn remove_directory_w(name: *const u16) -> i32 {
    // SAFETY: as above.
    write(wide(name), 0, |p| unsafe { RemoveDirectoryW(p) })
}

extern "system" fn set_file_attributes_w(name: *const u16, attributes: u32) -> i32 {
    // SAFETY: as above.
    write(wide(name), 0, |p| unsafe { SetFileAttributesW(p, attributes) })
}

extern "system" fn get_file_attributes_w(name: *const u16) -> u32 {
    // SAFETY: as above.
    read(wide(name), INVALID_FILE_ATTRIBUTES, |p| unsafe { GetFileAttributesW(p) })
}

extern "system" fn get_file_attributes_a(name: *const u8) -> u32 {
    // SAFETY: as above.
    read(ansi(name), INVALID_FILE_ATTRIBUTES, |p| unsafe { GetFileAttributesW(p) })
}

extern "system" fn get_file_attributes_ex_w(name: *const u16, level: u32, info: *mut c_void) -> i32 {
    // SAFETY: as above; `info` is the title's.
    read(wide(name), 0, |p| unsafe { GetFileAttributesExW(p, level, info) })
}

extern "system" fn find_first_file_w(name: *const u16, data: *mut c_void) -> isize {
    // SAFETY: as above; `data` is the title's.
    read(wide(name), INVALID_HANDLE, |p| unsafe { FindFirstFileW(p, data) })
}

extern "system" fn move_file_ex_w(from: *const u16, to: *const u16, flags: u32) -> i32 {
    if flags & MOVEFILE_DELAY_UNTIL_REBOOT != 0 || to.is_null() {
        return fail_with(ERROR_ACCESS_DENIED, 0);
    }
    match (host_path(wide(from), Use::Write), host_path(wide(to), Use::Write)) {
        // SAFETY: two mapped, NUL-terminated paths.
        (Ok((f, _)), Ok((t, _))) => unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), flags) },
        (Err(e), _) | (_, Err(e)) => fail_with(e, 0),
    }
}

extern "system" fn get_disk_free_space_ex_w(dir: *const u16, available: *mut u64, total: *mut u64, free: *mut u64) -> i32 {
    let Some(sandbox) = SANDBOX.get() else { return fail_with(ERROR_ACCESS_DENIED, 0) };
    let dir = if dir.is_null() { Some(sandbox.root().to_owned()) } else { wide(dir) };
    match host_path(dir, Use::Read) {
        Ok((_, place)) => {
            // Asked about the folder that holds the place, which exists.
            let at = if matches!(place, Place::ReadOnly(_)) { sandbox.package() } else { sandbox.root() };
            // SAFETY: an existing folder; the counts are the title's.
            unsafe { GetDiskFreeSpaceExW(to_wide(at).as_ptr(), available, total, free) }
        }
        Err(e) => fail_with(e, 0),
    }
}

/// The disk under `at`, an existing folder: the bytes free to this process, the disk's size and
/// its free bytes.
pub(crate) fn disk_space(at: &str) -> Option<(u64, u64, u64)> {
    let (mut available, mut total, mut free) = (0, 0, 0);
    // SAFETY: a NUL-terminated path and three out-values of ours.
    (unsafe { GetDiskFreeSpaceExW(to_wide(at).as_ptr(), &mut available, &mut total, &mut free) } != 0).then_some((available, total, free))
}

/// The sandbox's temporary folder, as `GetTempPathW` and `GetTempPath2W` give it.
extern "system" fn get_temp_path_w(len: u32, buffer: *mut u16) -> u32 {
    let Some(sandbox) = SANDBOX.get() else { return fail_with(ERROR_ACCESS_DENIED, 0) };
    let temp: Vec<u16> = to_wide(&sandbox.temp());
    if buffer.is_null() || (len as usize) < temp.len() {
        return temp.len() as u32;
    }
    // SAFETY: the title's buffer holds `len` >= `temp.len()` code units.
    unsafe { std::ptr::copy_nonoverlapping(temp.as_ptr(), buffer, temp.len()) };
    temp.len() as u32 - 1
}

/// The host's, except making a junction or link, which could lead outside the sandbox.
/// `ReadFile`, the host's, with the buffer counted written first where it is watched for writes
/// (`xsemu_memory::watch`): the OS writes it from the kernel, which can't write an armed page.
/// A read that returns before the OS has written its buffer holds the buffer's pages until its
/// `OVERLAPPED` says it finished, or is used for another read (which it can only be once this
/// one finished).
extern "system" fn read_file(file: isize, buffer: *mut c_void, len: u32, read: *mut u32, overlapped: *mut c_void) -> i32 {
    let held = xsemu_memory::watch::writing(buffer as u64, u64::from(len));
    // SAFETY: the host's ReadFile with the title's own arguments.
    let ok = unsafe { ReadFile(file, buffer, len, read, overlapped) };
    // SAFETY: this thread's last error, from the call just made.
    if ok == 0 && !overlapped.is_null() && unsafe { GetLastError() } == ERROR_IO_PENDING {
        held.until(overlapped as u64, finished(overlapped));
    }
    ok
}

/// `WriteFile`, the host's, with the buffer's pages committed first where they are committed on use
/// (`xsemu_memory::commit`): the OS reads it from the kernel, which can't commit a page by touching it.
extern "system" fn write_file(file: isize, buffer: *const c_void, len: u32, written: *mut u32, overlapped: *mut c_void) -> i32 {
    xsemu_memory::commit::range(buffer as u64, u64::from(len));
    // SAFETY: the host's WriteFile with the title's own arguments.
    unsafe { WriteFile(file, buffer, len, written, overlapped) }
}

/// `WriteFileEx`, as [`write_file`].
extern "system" fn write_file_ex(file: isize, buffer: *const c_void, len: u32, overlapped: *mut c_void, routine: *const c_void) -> i32 {
    xsemu_memory::commit::range(buffer as u64, u64::from(len));
    // SAFETY: the host's WriteFileEx with the title's own arguments.
    unsafe { WriteFileEx(file, buffer, len, overlapped, routine) }
}

/// `ReadFileEx`, as [`read_file`]: a read it starts always finishes later.
extern "system" fn read_file_ex(file: isize, buffer: *mut c_void, len: u32, overlapped: *mut c_void, routine: *const c_void) -> i32 {
    let held = xsemu_memory::watch::writing(buffer as u64, u64::from(len));
    // SAFETY: the host's ReadFileEx with the title's own arguments.
    let ok = unsafe { ReadFileEx(file, buffer, len, overlapped, routine) };
    if ok != 0 {
        held.until(overlapped as u64, finished(overlapped));
    }
    ok
}

/// Whether the read an `OVERLAPPED` belongs to has finished: its status is no longer pending, or
/// the title has given the structure's memory back. The status is copied by the OS, which fails
/// rather than faults where the memory is gone, even if it goes while this runs.
fn finished(overlapped: *mut c_void) -> impl FnMut() -> bool + Send + 'static {
    const STATUS_PENDING: usize = 0x103;
    let at = overlapped as usize;
    move || {
        let mut status = 0usize;
        // SAFETY: copies one word of this process's memory into `status`; the OS checks the source.
        let ok = unsafe {
            ReadProcessMemory(GetCurrentProcess(), at as *const c_void, (&raw mut status).cast(), size_of::<usize>(), std::ptr::null_mut())
        };
        ok == 0 || status != STATUS_PENDING
    }
}

extern "system" fn device_io_control(
    device: isize,
    code: u32,
    input: *const c_void,
    input_len: u32,
    output: *mut c_void,
    output_len: u32,
    returned: *mut u32,
    overlapped: *mut c_void,
) -> i32 {
    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00a4;
    const FSCTL_SET_REPARSE_POINT_EX: u32 = 0x0009_040c;
    if matches!(code, FSCTL_SET_REPARSE_POINT | FSCTL_SET_REPARSE_POINT_EX) {
        return fail_with(ERROR_ACCESS_DENIED, 0);
    }
    // SAFETY: the title's arguments, unchanged.
    unsafe { DeviceIoControl(device, code, input, input_len, output, output_len, returned, overlapped) }
}

/// Renames by handle take a path too: an absolute one is mapped, one relative to another handle
/// refused. Every other class is the host's.
extern "system" fn set_file_information_by_handle(file: isize, class: u32, info: *const c_void, size: u32) -> i32 {
    if !matches!(class, FILE_RENAME_INFO | FILE_RENAME_INFO_EX) {
        // SAFETY: the title's arguments, unchanged.
        return unsafe { SetFileInformationByHandle(file, class, info, size) };
    }
    const NAME: usize = 20;
    if info.is_null() || (size as usize) < NAME {
        return fail_with(ERROR_INVALID_PARAMETER, 0);
    }
    // SAFETY: FILE_RENAME_INFO on x64: flags at 0, the root directory handle at 8, the name's
    // length in bytes at 16, the name from 20; the title passed `size` bytes of it.
    let (root, name) = unsafe {
        let bytes = info.cast::<u8>();
        let root = bytes.add(8).cast::<isize>().read_unaligned();
        let len = (bytes.add(16).cast::<u32>().read_unaligned() as usize).min(size as usize - NAME) / 2;
        let name: Vec<u16> = (0..len).map(|i| bytes.add(NAME + 2 * i).cast::<u16>().read_unaligned()).collect();
        (root, String::from_utf16_lossy(&name))
    };
    if root != 0 {
        return fail_with(ERROR_ACCESS_DENIED, 0);
    }
    // A bare name renames in place, in the folder the handle's file is already in.
    let target = if name.contains(['\\', '/', ':']) {
        match host_path(Some(name), Use::Write) {
            Ok((p, _)) => p,
            Err(e) => return fail_with(e, 0),
        }
    } else {
        to_wide(&name)
    };
    let name_bytes = (target.len() - 1) * 2;
    let mut buf = vec![0u8; NAME + name_bytes + 2];
    // SAFETY: copies the flags from the title's record; the rest is ours.
    unsafe { std::ptr::copy_nonoverlapping(info.cast::<u8>(), buf.as_mut_ptr(), 4) };
    buf[16..20].copy_from_slice(&(name_bytes as u32).to_le_bytes());
    for (i, c) in target.iter().enumerate() {
        buf[NAME + 2 * i..NAME + 2 * i + 2].copy_from_slice(&c.to_le_bytes());
    }
    // SAFETY: a FILE_RENAME_INFO of `buf.len()` bytes laid out as above.
    unsafe { SetFileInformationByHandle(file, class, buf.as_ptr().cast(), buf.len() as u32) }
}

/// The host UCRT's `name`, looked up once.
fn ucrt(name: &'static str, cell: &OnceLock<usize>) -> usize {
    *cell
        .get_or_init(|| host::lookup("ucrtbase.dll", Name::Name(name)).unwrap_or_else(|| panic!("ucrtbase.dll!{name} is missing")) as usize)
}

fn ucrt_fail<T>(value: T) -> T {
    static ERRNO: OnceLock<usize> = OnceLock::new();
    // SAFETY: the UCRT's `_errno`, which returns this thread's errno.
    unsafe { *std::mem::transmute::<usize, unsafe extern "C" fn() -> *mut i32>(ucrt("_errno", &ERRNO))() = EACCES };
    value
}

fn stdio_open(path: Option<String>, mode: Vec<u16>) -> *mut c_void {
    static WFOPEN: OnceLock<usize> = OnceLock::new();
    let writes = mode.iter().any(|&c| [u16::from(b'w'), u16::from(b'a'), u16::from(b'+')].contains(&c));
    match host_path(path, if writes { Use::Write } else { Use::Read }) {
        // SAFETY: the UCRT's `_wfopen` with a mapped path and the title's mode, NUL-terminated.
        Ok((p, _)) => unsafe {
            std::mem::transmute::<usize, unsafe extern "C" fn(*const u16, *const u16) -> *mut c_void>(ucrt("_wfopen", &WFOPEN))(
                p.as_ptr(),
                mode.as_ptr(),
            )
        },
        Err(_) => ucrt_fail(std::ptr::null_mut()),
    }
}

extern "C" fn fopen(path: *const u8, mode: *const u8) -> *mut c_void {
    let Some(mode) = ansi(mode) else { return ucrt_fail(std::ptr::null_mut()) };
    stdio_open(ansi(path), to_wide(&mode))
}

extern "C" fn wfopen(path: *const u16, mode: *const u16) -> *mut c_void {
    let Some(mode) = wide(mode) else { return ucrt_fail(std::ptr::null_mut()) };
    stdio_open(wide(path), to_wide(&mode))
}

extern "C" fn remove(path: *const u8) -> i32 {
    static WREMOVE: OnceLock<usize> = OnceLock::new();
    match host_path(ansi(path), Use::Write) {
        // SAFETY: the UCRT's `_wremove` with a mapped, NUL-terminated path.
        Ok((p, _)) => unsafe {
            std::mem::transmute::<usize, unsafe extern "C" fn(*const u16) -> i32>(ucrt("_wremove", &WREMOVE))(p.as_ptr())
        },
        Err(_) => ucrt_fail(-1),
    }
}

extern "C" fn wstat64(path: *const u16, buffer: *mut c_void) -> i32 {
    static WSTAT64: OnceLock<usize> = OnceLock::new();
    match host_path(wide(path), Use::Read) {
        // SAFETY: the UCRT's `_wstat64` with a mapped path and the title's buffer.
        Ok((p, _)) => unsafe {
            std::mem::transmute::<usize, unsafe extern "C" fn(*const u16, *mut c_void) -> i32>(ucrt("_wstat64", &WSTAT64))(
                p.as_ptr(),
                buffer,
            )
        },
        Err(_) => ucrt_fail(-1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<u16> {
        to_wide(s)
    }

    fn last_error() -> u32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or_default() as u32
    }

    #[test]
    fn a_title_read_into_memory_watched_for_writes_goes_through_and_is_seen() {
        use std::os::windows::io::AsRawHandle;
        use xsemu_memory::watch;
        let path = std::env::temp_dir().join(format!("xsemu-read-{}", std::process::id()));
        std::fs::write(&path, [6u8; 32]).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let mut buffer = vec![0u8; 0x3000];
        let at = (buffer.as_mut_ptr() as u64).next_multiple_of(0x1000);
        watch::arm(at, 0x1000);
        let mut read = 0u32;
        let ok = read_file(file.as_raw_handle() as isize, at as *mut c_void, 32, &mut read, std::ptr::null_mut());
        assert_eq!((ok, read), (1, 32), "error {}", last_error());
        assert_eq!(watch::take_written(at, 0x1000), [at]);
        watch::disarm(at, 0x1000);
        assert_eq!(buffer[(at - buffer.as_ptr() as u64) as usize], 6);
        drop(file);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn the_package_reads_and_everything_else_lands_in_the_sandbox() {
        let dir = std::env::temp_dir().join(format!("xsemu-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (package, root) = (dir.join("Title"), dir.join("sandbox"));
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("data.txt"), b"package").unwrap();
        let sandbox = set_sandbox(&package, &root).unwrap();
        let in_package = package.join("data.txt").to_string_lossy().into_owned();

        let h = create_file_w(w(r"G:\data.txt").as_ptr(), 0x8000_0000, 1, std::ptr::null(), OPEN_EXISTING, 0, 0);
        assert_ne!(h, INVALID_HANDLE, "G: is the package, readable");
        // SAFETY: the handle we just opened.
        unsafe { CloseHandle(h) };
        for (access, disposition) in [(0x4000_0000, OPEN_EXISTING), (0x8000_0000, CREATE_ALWAYS), (0x0001_0000, OPEN_EXISTING)] {
            let h = create_file_w(w(&in_package).as_ptr(), access, 0, std::ptr::null(), disposition, 0, 0);
            assert_eq!((h, last_error()), (INVALID_HANDLE, ERROR_ACCESS_DENIED), "{access:x} {disposition}");
        }
        assert_eq!(delete_file_w(w(r"G:\data.txt").as_ptr()), 0);
        assert_eq!(std::fs::read(&in_package).unwrap(), b"package", "the package is untouched");

        assert_ne!(create_directory_w(w(r"Q:\xsemu-sandbox-test").as_ptr(), std::ptr::null()), 0);
        let h = create_file_w(w(r"Q:\xsemu-sandbox-test\1.dat").as_ptr(), 0x4000_0000, 0, std::ptr::null(), CREATE_ALWAYS, 0, 0);
        assert_ne!(h, INVALID_HANDLE);
        // SAFETY: the handle we just opened.
        unsafe { CloseHandle(h) };
        assert!(root.join(r"Q\xsemu-sandbox-test\1.dat").is_file(), "the write landed in the sandbox");
        assert!(!Path::new(r"Q:\xsemu-sandbox-test").exists(), "and nowhere else");
        assert_ne!(get_file_attributes_a(c"Q:\\xsemu-sandbox-test\\1.dat".as_ptr().cast()), INVALID_FILE_ATTRIBUTES);
        let to_package = w(r"G:\moved.dat");
        assert_eq!(move_file_ex_w(w(r"Q:\xsemu-sandbox-test\1.dat").as_ptr(), to_package.as_ptr(), 0), 0);
        assert!(!package.join("moved.dat").exists());

        let mut temp = vec![0u16; 260];
        let n = get_temp_path_w(temp.len() as u32, temp.as_mut_ptr()) as usize;
        assert_eq!(String::from_utf16_lossy(&temp[..n]), sandbox.temp());
        assert_eq!(get_temp_path_w(2, temp.as_mut_ptr()) as usize, n + 1, "a short buffer gets the size it needs");

        static FCLOSE: OnceLock<usize> = OnceLock::new();
        // SAFETY: the UCRT's `fclose`, for streams it opened.
        let fclose =
            |f: *mut c_void| unsafe { std::mem::transmute::<usize, unsafe extern "C" fn(*mut c_void) -> i32>(ucrt("fclose", &FCLOSE))(f) };
        let read = fopen(c"G:\\data.txt".as_ptr().cast(), c"rb".as_ptr().cast());
        assert!(!read.is_null());
        fclose(read);
        assert!(fopen(c"G:\\data.txt".as_ptr().cast(), c"r+b".as_ptr().cast()).is_null(), "no writing the package");
        let written = wfopen(w(r"Q:\xsemu-sandbox-test\2.dat").as_ptr(), w("wb").as_ptr());
        assert!(!written.is_null());
        fclose(written);
        assert!(root.join(r"Q\xsemu-sandbox-test\2.dat").is_file());
        let mut stat = [0u64; 8];
        assert_eq!(wstat64(w(r"G:\data.txt").as_ptr(), stat.as_mut_ptr().cast()), 0);
        assert_eq!(remove(c"G:\\data.txt".as_ptr().cast()), -1);
        assert!(package.join("data.txt").exists());

        let null = std::ptr::null_mut();
        let owned = |family: &str| exports().iter().any(|e| e.family == family && e.name == "DeviceIoControl");
        assert!(["api-ms-win-core-io", "kernel32", "kernelbase"].into_iter().all(owned), "every name it goes by");
        assert_eq!((device_io_control(0, 0x0009_00a4, null, 0, null, 0, null.cast(), null), last_error()), (0, ERROR_ACCESS_DENIED));
        // A junction the PC put in the package leads nowhere for the title.
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        std::fs::write(dir.join(r"outside\secret.txt"), b"x").unwrap();
        let junction = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(package.join("linked"))
            .arg(dir.join("outside"))
            .output()
            .is_ok_and(|o| o.status.success());
        if junction && package.join(r"linked\secret.txt").exists() {
            let h = create_file_w(w(r"G:\linked\secret.txt").as_ptr(), 0x8000_0000, 1, std::ptr::null(), OPEN_EXISTING, 0, 0);
            assert_eq!((h, last_error()), (INVALID_HANDLE, ERROR_ACCESS_DENIED), "no reading through a junction");
            assert_eq!(get_file_attributes_w(w(r"G:\linked").as_ptr()), INVALID_FILE_ATTRIBUTES);
        } else {
            println!("SKIPPED: no junction could be made here");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    const CHILD: &str = "XSEMU_CONFINE_CHILD";

    #[test]
    fn a_confined_process_writes_only_in_its_sandbox() {
        if let Some(dir) = std::env::var_os(CHILD) {
            let dir = std::path::PathBuf::from(dir);
            let root = dir.join("sandbox");
            std::fs::create_dir_all(&root).unwrap();
            confine(&root).unwrap();
            std::fs::write(root.join("inside.txt"), b"x").expect("the sandbox stays writable");
            let outside = std::fs::write(dir.join("outside.txt"), b"x");
            assert_eq!(outside.map_err(|e| e.kind()), Err(std::io::ErrorKind::PermissionDenied), "low integrity can't write elsewhere");
            return;
        }
        if host::lookup("ntdll.dll", Name::Name("wine_get_version")).is_some() {
            println!("SKIPPED: Wine doesn't enforce integrity levels");
            return;
        }
        let dir = std::env::temp_dir().join(format!("xsemu-confine-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["files::tests::a_confined_process_writes_only_in_its_sandbox", "--exact", "--test-threads=1"])
            .env(CHILD, &dir)
            .status()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(status.success(), "the confined child: {status}");
    }
}
