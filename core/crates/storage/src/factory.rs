//! The console's `IDStorageFactoryX` (X1, X2), one per process, and what it makes besides queues:
//! files (`IDStorageFileX`) and status arrays (`IDStorageStatusArrayX`). A file opens through the
//! sandbox's path mapping (`xsemu_kernel::files::read_path`): the package read-only, everything
//! else under the sandbox folder.

use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_STORAGE_INFO,
    FileStorageInfo, GetFileInformationByHandleEx, GetFileSizeEx, OPEN_EXISTING, ReOpenFile,
};
use windows::core::PCWSTR;
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::abi::{
    E_INVALIDARG, E_PENDING, E_POINTER, FACTORY2, FILE, Guid, MAX_QUEUE_CAPACITY, MIN_QUEUE_CAPACITY, PRIORITY_LOW, PRIORITY_REALTIME,
    QUEUE2, QueueDesc, QueueDesc1, S_OK, SOURCE_MEMORY, STATUS_ARRAY, Stats, error, staging_size_valid,
};
use crate::com::{Object, Out, Table, from_win32};
use crate::queue::{QUEUE_TABLE, QueueObject, QueueState};
use crate::{io, stats, unknown_slots};

pub struct FactoryState {
    affinity: AtomicU64,
    debug: AtomicU32,
    staging: AtomicU32,
}

pub type FactoryObject = Object<FactoryState, { FACTORY2.slots() }>;

static FACTORY_TABLE: Table<{ FACTORY2.slots() }> = Table([
    unknown_slots!(FactoryState, FACTORY2.slots())[0],
    unknown_slots!(FactoryState, FACTORY2.slots())[1],
    factory_release as *const (),
    create_queue as *const (),
    open_file as *const (),
    create_status_array as *const (),
    set_cpu_affinity as *const (),
    set_debug_flags as *const (),
    set_staging_buffer_size as *const (),
    get_stats as *const (),
    create_queue1 as *const (),
]);

/// The process's factory, which lives as long as the process, as the console's does.
pub fn the_factory() -> *mut FactoryObject {
    static F: OnceLock<usize> = OnceLock::new();
    *F.get_or_init(|| {
        let _scope = owner_scope(Owner::Storage);
        let state = FactoryState { affinity: AtomicU64::new(0), debug: AtomicU32::new(0), staging: AtomicU32::new(0) };
        Object::make(&FACTORY_TABLE, &FACTORY2, Arc::new(state)) as usize
    }) as *mut FactoryObject
}

/// The factory's count never frees it.
unsafe extern "system" fn factory_release(_this: *mut FactoryObject) -> u32 {
    1
}

fn factory<'a>(this: *const FactoryObject) -> &'a FactoryState {
    // SAFETY: the table only reaches these functions through the factory.
    unsafe { Object::this(this) }.state.as_ref()
}

/// `DStorageGetFactory(riid, ppv)`.
///
/// # Safety
/// `iid` and `out` are the title's.
pub unsafe extern "system" fn get_factory(iid: *const Guid, out: Out) -> i32 {
    crate::announce();
    let f = the_factory();
    // SAFETY: the factory and the caller's arguments.
    unsafe { crate::com::query_interface(f, iid, out) }
}

unsafe fn make_queue(desc: QueueDesc1, iid: *const Guid, out: Out) -> i32 {
    let _scope = owner_scope(Owner::Storage);
    if out.is_null() {
        return E_POINTER;
    }
    let d = desc.desc;
    if !(MIN_QUEUE_CAPACITY..=MAX_QUEUE_CAPACITY).contains(&d.capacity) {
        return error::INVALID_QUEUE_CAPACITY;
    }
    if !(PRIORITY_LOW..=PRIORITY_REALTIME).contains(&d.priority) {
        return error::INVALID_QUEUE_PRIORITY;
    }
    if d.source_type > SOURCE_MEMORY {
        return error::INVALID_SOURCE_TYPE;
    }
    if desc.options & !crate::abi::AUTO_SUBMIT_DISABLED != 0 {
        return error::RESERVED_FIELDS;
    }
    match QueueState::new(desc) {
        // SAFETY: a new queue and the caller's arguments.
        Ok(q) => unsafe { QueueObject::hand_out(Object::make(&QUEUE_TABLE, &QUEUE2, q), iid, out) },
        Err(hr) => hr,
    }
}

unsafe extern "system" fn create_queue(_this: *const FactoryObject, desc: *const QueueDesc, iid: *const Guid, out: Out) -> i32 {
    if desc.is_null() {
        return E_POINTER;
    }
    // SAFETY: the title's description and arguments.
    unsafe { make_queue(QueueDesc1 { desc: *desc, options: 0 }, iid, out) }
}

unsafe extern "system" fn create_queue1(_this: *const FactoryObject, desc: *const QueueDesc1, iid: *const Guid, out: Out) -> i32 {
    if desc.is_null() {
        return E_POINTER;
    }
    // SAFETY: the title's description and arguments.
    unsafe { make_queue(*desc, iid, out) }
}

unsafe extern "system" fn set_cpu_affinity(this: *const FactoryObject, affinity: u64) -> i32 {
    factory(this).affinity.store(affinity, Ordering::Relaxed);
    S_OK
}

unsafe extern "system" fn set_debug_flags(this: *const FactoryObject, flags: u32) {
    factory(this).debug.store(flags, Ordering::Relaxed);
}

/// The Core has no staging buffer; a valid size is kept and answered, as the console would.
unsafe extern "system" fn set_staging_buffer_size(this: *const FactoryObject, size: u32) -> i32 {
    if !staging_size_valid(size) {
        return error::INVALID_STAGING_BUFFER_SIZE;
    }
    factory(this).staging.store(size, Ordering::Relaxed);
    S_OK
}

unsafe extern "system" fn get_stats(_this: *const FactoryObject, out: *mut Stats) {
    if !out.is_null() {
        // SAFETY: the title's stats.
        unsafe { *out = stats::COUNTERS.stats() };
    }
}

/// An open file: an overlapped handle the I/O threads read through, its size, and the title's
/// path for error records.
pub struct FileState {
    io: Mutex<FileIo>,
    idle: Condvar,
    pub size: u64,
    pub path: Vec<u16>,
    /// What its reads start and end on: 1 through the file cache, the drive's sector size (at
    /// least 4 KiB) for a file read past it.
    pub unit: u64,
}

struct FileIo {
    /// The overlapped handle; 0 once closed.
    handle: usize,
    /// A synchronous handle on the same file, made when the title asks for one; 0 until then.
    title_handle: usize,
    /// Reads started through `handle` and not yet finished.
    reading: usize,
    /// Set by `Close`: no read starts from then on.
    closing: bool,
}

impl FileState {
    fn lock(&self) -> MutexGuard<'_, FileIo> {
        self.io.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_closed(&self) -> bool {
        let io = self.lock();
        io.closing || io.handle == 0
    }

    /// The handle to start a read through, counted until [`FileState::read_done`]; `None` once
    /// the file is closed.
    pub fn start_read(&self) -> Option<HANDLE> {
        let mut io = self.lock();
        (io.handle != 0 && !io.closing).then(|| {
            io.reading += 1;
            HANDLE(io.handle as *mut c_void)
        })
    }

    pub fn read_done(&self) {
        self.lock().reading -= 1;
        self.idle.notify_all();
    }

    /// Closes the file whatever its count: no read starts from then on (queued ones fail with
    /// `E_DSTORAGE_FILE_NOT_OPEN`), it waits for the reads already started, then closes both
    /// handles. Once only.
    fn close(&self) {
        let mut io = self.lock();
        if io.handle == 0 || io.closing {
            return;
        }
        io.closing = true;
        while io.reading > 0 {
            io = self.idle.wait(io).unwrap_or_else(|e| e.into_inner());
        }
        // SAFETY: the file's own handles, closed once.
        unsafe {
            let _ = CloseHandle(HANDLE(io.handle as *mut c_void));
            if io.title_handle != 0 {
                let _ = CloseHandle(HANDLE(io.title_handle as *mut c_void));
            }
        }
        io.handle = 0;
        io.title_handle = 0;
        stats::COUNTERS.file_closed();
    }
}

impl Drop for FileState {
    fn drop(&mut self) {
        self.close();
    }
}

pub type FileObject = Object<FileState, { FILE.slots() }>;

pub static FILE_TABLE: Table<{ FILE.slots() }> = Table([
    unknown_slots!(FileState, FILE.slots())[0],
    unknown_slots!(FileState, FILE.slots())[1],
    unknown_slots!(FileState, FILE.slots())[2],
    file_close as *const (),
    file_get_handle as *const (),
]);

fn wide_str(p: *const u16) -> Vec<u16> {
    let mut n = 0;
    // SAFETY: the title's NUL-terminated path.
    unsafe {
        while *p.add(n) != 0 {
            n += 1;
        }
        std::slice::from_raw_parts(p, n).to_vec()
    }
}

unsafe extern "system" fn open_file(_this: *const FactoryObject, path: *const u16, iid: *const Guid, out: Out) -> i32 {
    if path.is_null() || out.is_null() {
        return E_POINTER;
    }
    let _scope = owner_scope(Owner::Storage);
    let title_path = wide_str(path);
    let host = match xsemu_kernel::files::read_path(&String::from_utf16_lossy(&title_path)) {
        Ok(h) => h,
        Err(code) => return from_win32(code),
    };
    let open = |flags| {
        // SAFETY: a NUL-terminated path the sandbox mapped for reading.
        unsafe { CreateFileW(PCWSTR(host.as_ptr()), GENERIC_READ.0, FILE_SHARE_READ, None, OPEN_EXISTING, flags, None) }
    };
    let unbuffered = crate::unbuffered().then(|| open(FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING).ok()).flatten();
    let (handle, unit) = match unbuffered {
        Some(h) => (h, sector_unit(h)),
        None => match open(FILE_FLAG_OVERLAPPED) {
            Ok(h) => (h, 1),
            Err(e) => return e.code().0,
        },
    };
    let mut size = 0i64;
    // SAFETY: an open file.
    if let Err(e) = unsafe { GetFileSizeEx(handle, &mut size) }
        .and_then(|()| io::associate(handle).map_err(|hr| windows::core::Error::from_hresult(windows::core::HRESULT(hr))))
    {
        // SAFETY: the handle just opened.
        let _ = unsafe { CloseHandle(handle) };
        return e.code().0;
    }
    stats::COUNTERS.file_opened();
    let state = FileState {
        io: Mutex::new(FileIo { handle: handle.0 as usize, title_handle: 0, reading: 0, closing: false }),
        idle: Condvar::new(),
        size: size as u64,
        path: title_path,
        unit,
    };
    // SAFETY: a new file object and the caller's arguments.
    unsafe { FileObject::hand_out(Object::make(&FILE_TABLE, &FILE, Arc::new(state)), iid, out) }
}

/// What an unbuffered read of `file` starts and ends on: its drive's sector size, at least 4 KiB.
fn sector_unit(file: HANDLE) -> u64 {
    let mut info = FILE_STORAGE_INFO::default();
    // SAFETY: an open file and a buffer of the class's size.
    let asked =
        unsafe { GetFileInformationByHandleEx(file, FileStorageInfo, (&raw mut info).cast(), size_of::<FILE_STORAGE_INFO>() as u32) };
    let sector = if asked.is_ok() { u64::from(info.LogicalBytesPerSector.max(info.PhysicalBytesPerSectorForPerformance)) } else { 0 };
    sector.max(4096).next_power_of_two()
}

unsafe extern "system" fn file_close(this: *const FileObject) {
    // SAFETY: one of our files.
    unsafe { Object::this(this) }.state.close();
}

/// A handle the title may read the file's size and attributes through: a synchronous one of its
/// own, so nothing it does with it reaches the I/O threads' port.
unsafe extern "system" fn file_get_handle(this: *const FileObject) -> *mut c_void {
    // SAFETY: one of our files.
    let mut io = unsafe { Object::this(this) }.state.lock();
    if io.handle == 0 || io.closing {
        return INVALID_HANDLE_VALUE.0;
    }
    if io.title_handle == 0 {
        // SAFETY: the file's open handle.
        let reopened =
            unsafe { ReOpenFile(HANDLE(io.handle as *mut c_void), GENERIC_READ.0, FILE_SHARE_READ, FILE_FLAGS_AND_ATTRIBUTES(0)) };
        match reopened {
            Ok(h) => io.title_handle = h.0 as usize,
            Err(_) => return INVALID_HANDLE_VALUE.0,
        }
    }
    io.title_handle as *mut c_void
}

/// A status array: each entry an `HRESULT`, `E_PENDING` while its requests run.
pub struct StatusState {
    entries: Box<[AtomicI32]>,
}

impl StatusState {
    /// Marks entry `index` pending, for a status just enqueued; false when it is out of range.
    pub fn pend(&self, index: u32) -> bool {
        self.entries.get(index as usize).map(|e| e.store(E_PENDING, Ordering::Release)).is_some()
    }

    pub fn set(&self, index: u32, hresult: i32) {
        if let Some(e) = self.entries.get(index as usize) {
            e.store(hresult, Ordering::Release);
        }
    }

    fn get(&self, index: u32) -> i32 {
        self.entries.get(index as usize).map_or(error::INDEX_BOUND, |e| e.load(Ordering::Acquire))
    }
}

pub type StatusObject = Object<StatusState, { STATUS_ARRAY.slots() }>;

pub static STATUS_TABLE: Table<{ STATUS_ARRAY.slots() }> = Table([
    unknown_slots!(StatusState, STATUS_ARRAY.slots())[0],
    unknown_slots!(StatusState, STATUS_ARRAY.slots())[1],
    unknown_slots!(StatusState, STATUS_ARRAY.slots())[2],
    status_is_complete as *const (),
    status_get_hresult as *const (),
]);

unsafe extern "system" fn create_status_array(
    _this: *const FactoryObject,
    capacity: u32,
    _name: *const u8,
    iid: *const Guid,
    out: Out,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    if capacity == 0 {
        return E_INVALIDARG;
    }
    let _scope = owner_scope(Owner::Storage);
    let entries = (0..capacity).map(|_| AtomicI32::new(S_OK)).collect();
    // SAFETY: a new status array and the caller's arguments.
    unsafe { StatusObject::hand_out(Object::make(&STATUS_TABLE, &STATUS_ARRAY, Arc::new(StatusState { entries })), iid, out) }
}

unsafe extern "system" fn status_is_complete(this: *const StatusObject, index: u32) -> bool {
    // SAFETY: one of our status arrays.
    unsafe { Object::this(this) }.state.get(index) != E_PENDING
}

unsafe extern "system" fn status_get_hresult(this: *const StatusObject, index: u32) -> i32 {
    // SAFETY: one of our status arrays.
    unsafe { Object::this(this) }.state.get(index)
}
