//! The Core's DirectStorage driven through its tables as a title drives it: a file queue reading
//! plain and zlib data from a package file, a memory queue, statuses, events, refusals and the
//! error record.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::OnceLock;

use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::PCWSTR;

use crate::abi::{
    E_NOTIMPL, ErrorRecord, FACTORY, FACTORY2, FILE, Guid, QUEUE, QUEUE2, QueueDesc, QueueInfo, Request, S_OK, SOURCE_FILE, SOURCE_MEMORY,
    STATUS_ARRAY, error,
};

type Obj = *mut c_void;

/// Slot `i` of `obj`'s table, typed as `F`.
fn slot<F: Copy>(obj: Obj, i: usize) -> F {
    // SAFETY: `obj` is one of our objects, whose table has the slot.
    unsafe { std::mem::transmute_copy::<*const (), F>(&*(*(obj as *const *const *const ())).add(i)) }
}

/// The package folder, with `plain.bin` (0..4096 as bytes) and `packed.bin` (zlib of 64 KiB).
fn package() -> &'static PathBuf {
    static P: OnceLock<PathBuf> = OnceLock::new();
    P.get_or_init(|| {
        let base = std::env::temp_dir().join(format!("xsemu-storage-{}", std::process::id()));
        let package = base.join("package");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("plain.bin"), plain()).unwrap();
        std::fs::write(package.join("packed.bin"), miniz_oxide::deflate::compress_to_vec_zlib(&big(), 6)).unwrap();
        xsemu_kernel::files::set_sandbox(&package, &base.join("sandbox")).unwrap();
        package
    })
}

fn plain() -> Vec<u8> {
    (0..4096u32).map(|i| i as u8).collect()
}

fn big() -> Vec<u8> {
    (0..65536u32).map(|i| (i * 13 % 241) as u8).collect()
}

fn factory() -> Obj {
    let mut f: Obj = std::ptr::null_mut();
    // SAFETY: our entry point with valid arguments.
    assert_eq!(unsafe { crate::factory::get_factory(&FACTORY2.iid, &mut f) }, S_OK);
    f
}

fn queue(source: u64) -> Obj {
    let desc = QueueDesc { source_type: source, capacity: 128, priority: 0, name: std::ptr::null() };
    let mut q: Obj = std::ptr::null_mut();
    let create: unsafe extern "system" fn(Obj, *const QueueDesc, *const Guid, *mut Obj) -> i32 =
        slot(factory(), FACTORY.slot("CreateQueue"));
    // SAFETY: the factory's method with valid arguments.
    assert_eq!(unsafe { create(factory(), &desc, &QUEUE2.iid, &mut q) }, S_OK);
    q
}

fn open(name: &str) -> Obj {
    let path: Vec<u16> = package().join(name).to_string_lossy().encode_utf16().chain([0]).collect();
    let mut f: Obj = std::ptr::null_mut();
    let open: unsafe extern "system" fn(Obj, *const u16, *const Guid, *mut Obj) -> i32 = slot(factory(), FACTORY.slot("OpenFile"));
    // SAFETY: as above.
    assert_eq!(unsafe { open(factory(), path.as_ptr(), &FILE.iid, &mut f) }, S_OK);
    f
}

fn status_array(n: u32) -> Obj {
    let mut s: Obj = std::ptr::null_mut();
    let make: unsafe extern "system" fn(Obj, u32, *const u8, *const Guid, *mut Obj) -> i32 =
        slot(factory(), FACTORY.slot("CreateStatusArray"));
    // SAFETY: as above.
    assert_eq!(unsafe { make(factory(), n, std::ptr::null(), &STATUS_ARRAY.iid, &mut s) }, S_OK);
    s
}

fn request(options: u64, destination: &mut [u8], source: u64, offset: u64, size: u32) -> Request {
    Request {
        options,
        destination: destination.as_mut_ptr() as u64,
        destination_page_offset: 0,
        destination_size: destination.len() as u32,
        source,
        file_offset: offset,
        source_size: size,
        intermediate_size: 0,
        cancellation_tag: 0,
        name: c"req".as_ptr().cast(),
    }
}

fn enqueue(q: Obj, r: &Request) {
    let f: unsafe extern "system" fn(Obj, *const Request) = slot(q, QUEUE.slot("EnqueueRequest"));
    // SAFETY: as above.
    unsafe { f(q, r) }
}

/// Enqueues a status at `index` and an event, submits, and waits for the event.
fn finish(q: Obj, status: Obj, index: u32) -> i32 {
    // SAFETY: a new event, closed below.
    let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.unwrap();
    let st: unsafe extern "system" fn(Obj, Obj, u32) = slot(q, QUEUE.slot("EnqueueStatus"));
    let ev: unsafe extern "system" fn(Obj, *mut c_void) = slot(q, QUEUE2.slot("EnqueueSetEvent"));
    let submit: unsafe extern "system" fn(Obj) = slot(q, QUEUE.slot("Submit"));
    let get: unsafe extern "system" fn(Obj, u32) -> i32 = slot(status, STATUS_ARRAY.slot("GetHResult"));
    // SAFETY: our queue's methods with valid arguments.
    unsafe {
        st(q, status, index);
        ev(q, event.0);
        submit(q);
        assert_eq!(WaitForSingleObject(event, 10_000), WAIT_OBJECT_0);
        let _ = CloseHandle(event);
        get(status, index)
    }
}

#[test]
fn a_file_queue_reads_plain_and_zlib_data() {
    let q = queue(SOURCE_FILE);
    let (plain_file, packed_file) = (open("plain.bin"), open("packed.bin"));
    let packed_len = std::fs::metadata(package().join("packed.bin")).unwrap().len() as u32;
    let mut a = vec![0u8; 1024];
    let mut b = vec![0u8; 65536];
    enqueue(q, &request(0, &mut a, plain_file as u64, 1024, 1024));
    enqueue(q, &request(1, &mut b, packed_file as u64, 0, packed_len));
    let status = status_array(4);
    assert_eq!(finish(q, status, 2), S_OK);
    assert_eq!(a, plain()[1024..2048]);
    assert_eq!(b, big());
    let lines = crate::stats::COUNTERS.summary();
    assert!(lines[1].starts_with("read "), "{lines:?}");
}

#[test]
fn a_burst_past_the_reads_in_flight_completes_every_request_of_every_queue() {
    let (plain_file, packed_file) = (open("plain.bin"), open("packed.bin"));
    let packed_len = std::fs::metadata(package().join("packed.bin")).unwrap().len() as u32;
    let queues = [queue(SOURCE_FILE), queue(SOURCE_FILE)];
    const EACH: usize = 100;
    let mut plain_out: Vec<Vec<u8>> = (0..2 * EACH).map(|_| vec![0u8; 32]).collect();
    let mut packed_out: Vec<Vec<u8>> = (0..2 * EACH / 10).map(|_| vec![0u8; 65536]).collect();
    let mut packed = packed_out.iter_mut();
    for (i, d) in plain_out.iter_mut().enumerate() {
        let q = queues[i % 2];
        enqueue(q, &request(0, d, plain_file as u64, (i * 16 % 4064) as u64, 32));
        if i % 10 == 0 {
            enqueue(q, &request(1, packed.next().unwrap(), packed_file as u64, 0, packed_len));
        }
    }
    let status = status_array(2);
    assert_eq!(finish(queues[0], status, 0), S_OK);
    assert_eq!(finish(queues[1], status, 1), S_OK);
    for (i, d) in plain_out.iter().enumerate() {
        let at = i * 16 % 4064;
        assert_eq!(d[..], plain()[at..at + 32], "request {i}");
    }
    assert!(packed_out.iter().all(|d| *d == big()));
}

#[test]
fn a_memory_queue_copies() {
    let q = queue(SOURCE_MEMORY);
    let src = plain();
    let mut dst = vec![0u8; 4096];
    enqueue(q, &request(1 << 22, &mut dst, src.as_ptr() as u64, 0, 4096));
    assert_eq!(finish(q, status_array(1), 0), S_OK);
    assert_eq!(dst, src);
}

#[test]
fn failures_reach_the_status_and_the_error_record() {
    let q = queue(SOURCE_FILE);
    let f = open("plain.bin");
    let mut d = vec![0u8; 64];
    let mut bc = request(1 | 7 << 1, &mut d, f as u64, 0, 16);
    bc.intermediate_size = 32;
    enqueue(q, &request(0, &mut d.clone(), f as u64, 4090, 64));
    enqueue(q, &bc);
    assert_eq!(finish(q, status_array(1), 0), error::END_OF_FILE, "the first failure in enqueue order");
    let event: unsafe extern "system" fn(Obj) -> *mut c_void = slot(q, QUEUE.slot("GetErrorEvent"));
    let retrieve: unsafe extern "system" fn(Obj, *mut ErrorRecord) = slot(q, QUEUE.slot("RetrieveErrorRecord"));
    // SAFETY: our queue's methods; the record is plain data.
    let record = unsafe {
        assert_eq!(WaitForSingleObject(windows::Win32::Foundation::HANDLE(event(q)), 0), WAIT_OBJECT_0);
        let mut r: ErrorRecord = std::mem::zeroed();
        retrieve(q, &mut r);
        r
    };
    assert_eq!(record.failure_count, 2);
    assert!(record.first.hresult == error::END_OF_FILE || record.first.hresult == E_NOTIMPL);
    assert!(crate::stats::COUNTERS.refused.counts().iter().any(|(n, _)| n == "BCPack BC7"));
}

#[test]
fn query_reports_room_and_a_bad_capacity_is_refused() {
    let q = queue(SOURCE_FILE);
    let query: unsafe extern "system" fn(Obj, *mut QueueInfo) = slot(q, QUEUE.slot("Query"));
    // SAFETY: as above.
    let info = unsafe {
        let mut i: QueueInfo = std::mem::zeroed();
        query(q, &mut i);
        i
    };
    assert_eq!((info.desc.capacity, info.empty_slots, info.until_auto_submit), (128, 127, 64));
    let desc = QueueDesc { source_type: SOURCE_FILE, capacity: 16, priority: 0, name: std::ptr::null() };
    let create: unsafe extern "system" fn(Obj, *const QueueDesc, *const Guid, *mut Obj) -> i32 =
        slot(factory(), FACTORY.slot("CreateQueue"));
    let mut out: Obj = std::ptr::null_mut();
    // SAFETY: as above.
    assert_eq!(unsafe { create(factory(), &desc, &QUEUE.iid, &mut out) }, error::INVALID_QUEUE_CAPACITY);
}

#[test]
fn a_path_outside_the_package_and_sandbox_is_refused() {
    let _ = package();
    let path: Vec<u16> = "C:\\Windows\\win.ini".encode_utf16().chain([0]).collect();
    let mut f: Obj = std::ptr::null_mut();
    let open: unsafe extern "system" fn(Obj, *const u16, *const Guid, *mut Obj) -> i32 = slot(factory(), FACTORY.slot("OpenFile"));
    // SAFETY: as above.
    let hr = unsafe { open(factory(), path.as_ptr(), &FILE.iid, &mut f) };
    assert!(hr < 0, "{hr:#x}");
}

#[test]
fn close_returns_once_started_reads_have_finished() {
    let q = queue(SOURCE_FILE);
    let f = open("plain.bin");
    let mut bufs: Vec<Vec<u8>> = (0..16).map(|_| vec![0u8; 4096]).collect();
    for b in &mut bufs {
        enqueue(q, &request(0, b, f as u64, 0, 4096));
    }
    let submit: unsafe extern "system" fn(Obj) = slot(q, QUEUE.slot("Submit"));
    let close: unsafe extern "system" fn(Obj) = slot(q, QUEUE.slot("Close"));
    // SAFETY: our queue's methods.
    unsafe {
        submit(q);
        close(q);
    }
    let snapshot: Vec<Vec<u8>> = bufs.clone();
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(bufs, snapshot, "nothing writes a destination after Close returns");
    assert!(bufs.iter().all(|b| b.iter().all(|&x| x == 0) || *b == plain()));
}

#[test]
fn a_closed_file_fails_its_requests() {
    let q = queue(SOURCE_FILE);
    let f = open("plain.bin");
    let close: unsafe extern "system" fn(Obj) = slot(f, FILE.slot("Close"));
    // SAFETY: our file's method.
    unsafe { close(f) };
    let mut d = vec![0u8; 16];
    enqueue(q, &request(0, &mut d, f as u64, 0, 16));
    assert_eq!(finish(q, status_array(1), 0), error::FILE_NOT_OPEN);
}

#[test]
fn requests_cancelled_before_submit_never_run() {
    let q = queue(SOURCE_FILE);
    let f = open("plain.bin");
    let mut d = vec![0u8; 16];
    let mut r = request(0, &mut d, f as u64, 0, 16);
    r.cancellation_tag = 0x55;
    enqueue(q, &r);
    let cancel: unsafe extern "system" fn(Obj, u64, u64) = slot(q, QUEUE.slot("CancelRequestsWithTag"));
    // SAFETY: our queue's method.
    unsafe { cancel(q, 0xFF, 0x55) };
    assert_eq!(finish(q, status_array(1), 0), S_OK);
    assert_eq!(d, [0u8; 16]);
}
