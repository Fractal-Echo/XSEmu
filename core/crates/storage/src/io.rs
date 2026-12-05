//! The Core's own reads: a few issuing threads and a pool of completion threads around one I/O
//! completion port. The issuing threads take requests by queue priority (realtime first) and
//! start each file read as an overlapped `ReadFile`, up to `MAX_IN_FLIGHT` at once; a plain read
//! goes straight into the destination, a zlib one into a staging buffer charged to storage (and,
//! for a file read past the file cache, a plain read that doesn't sit on whole sectors). A read
//! leaves the flight once a completion thread takes it, so the next reads start while it is
//! inflated, unpacked or copied, and report it to its queue. Memory sources skip the read and go to the completion threads as posted packets. A
//! destination the CPU can't write (not committed, read-only, a GPU-only resource's range) fails
//! the request with `E_DSTORAGE_ACCESS_VIOLATION` and is counted, never touched.

use std::alloc::Layout;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

use windows::Win32::Foundation::{ERROR_HANDLE_EOF, ERROR_IO_PENDING, GetLastError, HANDLE};
use windows::Win32::Storage::FileSystem::ReadFile;
use windows::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED, PostQueuedCompletionStatus};
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOACCESS,
    PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
};
use windows::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
use windows::Win32::System::Threading::{GetCurrentProcess, INFINITE};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::thread::{Role, spawn};

use crate::abi::{E_OUTOFMEMORY, PRIORITY_COUNT, Request, S_OK, error};
use crate::com::from_win32;
use crate::factory::FileState;
use crate::queue::QueueState;
use crate::request::{Plan, Source, Transform};
use crate::stats;
use crate::{bcpack, inflate};

/// Reads started and not yet finished, at most.
const MAX_IN_FLIGHT: usize = 64;
/// Issuing threads. Starting a read costs some microseconds of their time, which one thread spends
/// one request after another, so a burst of thousands waits for it.
const ISSUERS: usize = 4;
/// Completion threads, which also inflate and unpack: every logical processor but two, at least two.
/// A burst of small zlib requests is bound by their inflating, and they wait when there is none.
fn workers() -> usize {
    workers_for(std::thread::available_parallelism().map_or(2, |n| n.get()))
}

fn workers_for(logical: usize) -> usize {
    logical.saturating_sub(2).max(2)
}
/// The completion key of a file read; a memory source's packet carries `MEMORY`.
const FILE: usize = 1;
const MEMORY: usize = 2;

/// One request on its way: what it reads, where it goes, and who to tell.
pub struct Job {
    pub queue: Arc<QueueState>,
    pub seq: u64,
    pub plan: Plan,
    pub file: Option<Arc<FileState>>,
    pub request: Request,
    pub enqueued: Instant,
    /// When it reached each stage of its latency.
    pub times: stats::Times,
    /// Its destination held writable for write tracking from its start until it is finished
    /// (`xsemu_memory::watch`): the OS's kernel writes a file read there.
    pub writing: Option<xsemu_memory::watch::Writing>,
    /// A destination in physical pages: where `plan.destination` points once the job starts.
    pub view: Option<PageDestination>,
}

/// A destination in physical pages, at the Core's addresses of them. When those aren't one run,
/// the bytes land in a buffer of the Core's first and are copied to them once all are there.
pub struct PageDestination {
    view: xsemu_memory::core_view::CoreView,
    landing: Vec<u8>,
}

impl PageDestination {
    /// Copies the first `written` landed bytes to the pages, each run held writable for write tracking while it
    /// is; the rest of the destination keeps what it had.
    fn scatter(&self, written: usize) {
        let mut from = 0;
        for &(at, len) in self.view.pieces() {
            let len = (len as usize).min(written - from) as u64;
            if len == 0 {
                break;
            }
            let _writing = xsemu_memory::watch::writing(at, len);
            // SAFETY: `at` is `len` bytes of the title's pages at the Core's view of them, committed read-write, and
            // the landing buffer holds every byte of the destination.
            unsafe { std::ptr::copy_nonoverlapping(self.landing.as_ptr().add(from), at as *mut u8, len as usize) };
            from += len as usize;
        }
    }
}

// SAFETY: the request's name pointer is only read on failure, while the title keeps it alive.
unsafe impl Send for Job {}

/// A started job: the `OVERLAPPED` first, so the completion's pointer is the whole of it.
#[repr(C)]
struct Started {
    ov: OVERLAPPED,
    job: Job,
    staging: Staging,
    /// Where the request's bytes start in `staging`.
    head: usize,
}

/// Where a read lands before it is inflated, unpacked or copied: aligned for a read past the file
/// cache, and unwritten until the read writes it.
struct Staging {
    ptr: NonNull<u8>,
    layout: Layout,
}

// SAFETY: the buffer is owned by one job at a time.
unsafe impl Send for Staging {}

impl Staging {
    fn none() -> Staging {
        Staging { ptr: NonNull::dangling(), layout: Layout::new::<()>() }
    }

    fn new(len: usize, align: usize) -> Option<Staging> {
        if len == 0 {
            return Some(Staging::none());
        }
        let layout = Layout::from_size_align(len, align).ok()?;
        let _scope = owner_scope(Owner::Storage);
        // SAFETY: a layout of non-zero size.
        let ptr = NonNull::new(unsafe { std::alloc::alloc(layout) })?;
        Some(Staging { ptr, layout })
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    /// `len` bytes from `from`.
    ///
    /// # Safety
    /// A read wrote them.
    unsafe fn bytes(&self, from: usize, len: usize) -> &[u8] {
        assert!(from + len <= self.layout.size());
        // SAFETY: inside the buffer (checked) and written, as the caller says.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr().add(from), len) }
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if self.layout.size() > 0 {
            // SAFETY: allocated by `new` with this layout.
            unsafe { std::alloc::dealloc(self.ptr.as_ptr(), self.layout) };
        }
    }
}

struct Engine {
    port: usize,
    waiting: Mutex<Waiting>,
    wake: Condvar,
}

struct Waiting {
    by_priority: [VecDeque<Job>; PRIORITY_COUNT],
    in_flight: usize,
    /// BCPack jobs started and not finished, at most `MAX_IN_FLIGHT`: their reads may wait for
    /// the tables after they leave the flight.
    unpacking: usize,
}

static ENGINE: OnceLock<Option<&'static Engine>> = OnceLock::new();

/// The engine, started the first time it is needed with its port and all its threads; `None` for
/// the process when Windows refused any of them, so no request waits for a thread that isn't there.
fn engine() -> Option<&'static Engine> {
    *ENGINE.get_or_init(|| {
        let _scope = owner_scope(Owner::Storage);
        // SAFETY: a new port with no file.
        let port = unsafe { CreateIoCompletionPort(HANDLE(-1isize as *mut c_void), None, 0, workers() as u32) }.ok()?;
        let engine: &'static Engine = Box::leak(Box::new(Engine {
            port: port.0 as usize,
            waiting: Mutex::new(Waiting { by_priority: Default::default(), in_flight: 0, unpacking: 0 }),
            wake: Condvar::new(),
        }));
        for i in 0..ISSUERS {
            spawn(&format!("storage.io.issue.{i}"), Role::Io, move || issue(engine)).ok()?;
        }
        for i in 0..workers() {
            spawn(&format!("storage.io.{i}"), Role::Io, move || complete(engine)).ok()?;
        }
        Some(engine)
    })
}

/// Lets `file` report its reads to the engine's port.
pub fn associate(file: HANDLE) -> Result<(), i32> {
    let engine = engine().ok_or(error::UNSUPPORTED_FILE)?;
    // SAFETY: an open overlapped file and the engine's port.
    unsafe { CreateIoCompletionPort(file, Some(HANDLE(engine.port as *mut c_void)), FILE, 0) }.map(|_| ()).map_err(|e| e.code().0)
}

/// Starts `jobs`, in order within each priority; hands them back when the engine couldn't start.
pub fn start(jobs: Vec<Job>) -> Result<(), Vec<Job>> {
    let Some(engine) = engine() else { return Err(jobs) };
    let _scope = owner_scope(Owner::Storage);
    let mut w = engine.waiting.lock().unwrap_or_else(|e| e.into_inner());
    for job in jobs {
        w.by_priority[job.queue.priority_index()].push_back(job);
    }
    drop(w);
    engine.wake.notify_all();
    Ok(())
}

/// Takes the jobs of `queue` that `cancel` picks and haven't started.
pub fn cancel(queue: &Arc<QueueState>, cancel: impl Fn(u64) -> bool) -> Vec<Job> {
    let Some(engine) = ENGINE.get().copied().flatten() else { return Vec::new() };
    let _scope = owner_scope(Owner::Storage);
    let mut w = engine.waiting.lock().unwrap_or_else(|e| e.into_inner());
    let mut taken = Vec::new();
    for q in &mut w.by_priority {
        let (out, keep): (VecDeque<Job>, VecDeque<Job>) =
            q.drain(..).partition(|j| Arc::ptr_eq(&j.queue, queue) && cancel(j.request.cancellation_tag));
        *q = keep;
        taken.extend(out);
    }
    taken
}

/// Reports `job` to its queue and the counters.
fn finish(mut job: Job, hresult: i32, started: bool, read: u64, written: u64) {
    drop(job.writing.take());
    let p = job.queue.priority_index();
    let latency = job.enqueued.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
    if stats::stage_times() {
        stats::COUNTERS.staged(&job.times, Instant::now());
    }
    stats::COUNTERS.moved(p, read, written);
    stats::COUNTERS.finished(p, started, hresult < 0, latency);
    job.queue.complete(job.seq, hresult, Some(&job));
}

fn issue(engine: &'static Engine) {
    let _scope = owner_scope(Owner::Storage);
    loop {
        let job = {
            let mut w = engine.waiting.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if w.in_flight < MAX_IN_FLIGHT
                    && let Some(job) = next(&mut w)
                {
                    w.in_flight += 1;
                    break job;
                }
                w = engine.wake.wait(w).unwrap_or_else(|e| e.into_inner());
            }
        };
        stats::COUNTERS.started();
        let unpacks = unpacks(&job.plan);
        if begin(engine, job).is_err() {
            settle(engine);
            if unpacks {
                unpacked(engine);
            }
        }
    }
}

/// The next job by priority; a BCPack one only while fewer than `MAX_IN_FLIGHT` are unpacking.
fn next(w: &mut Waiting) -> Option<Job> {
    let room = w.unpacking < MAX_IN_FLIGHT;
    let job = w.by_priority.iter_mut().rev().find_map(|q| {
        let at = q.iter().position(|j| room || !unpacks(&j.plan))?;
        q.remove(at)
    })?;
    if unpacks(&job.plan) {
        w.unpacking += 1;
    }
    Some(job)
}

fn unpacks(plan: &Plan) -> bool {
    matches!(plan.transform, Transform::Bcpack { .. } | Transform::ZlibBcpack { .. })
}

/// One fewer BCPack job unpacking.
fn unpacked(engine: &Engine) {
    engine.waiting.lock().unwrap_or_else(|e| e.into_inner()).unpacking -= 1;
    engine.wake.notify_one();
}

/// One fewer read in flight.
fn settle(engine: &Engine) {
    engine.waiting.lock().unwrap_or_else(|e| e.into_inner()).in_flight -= 1;
    engine.wake.notify_one();
}

/// Starts `job`'s read, or finishes it at once when it can't run; `Err` when it is finished.
fn begin(engine: &Engine, mut job: Job) -> Result<(), i32> {
    let fail = |job: Job, hr: i32| {
        finish(job, hr, true, 0, 0);
        Err(hr)
    };
    job.times.issued = stats::stamp();
    if job.queue.is_closed() {
        return fail(job, S_OK);
    }
    if let Some(offset) = job.plan.destination_page_offset {
        let Some(view) = destination_view(job.plan.destination, offset, job.plan.destination_size) else {
            stats::COUNTERS.unwritable.fetch_add(1, Ordering::Relaxed);
            return fail(job, error::ACCESS_VIOLATION);
        };
        let mut landing = Vec::new();
        job.plan.destination = match *view.pieces() {
            [(at, _)] => at,
            _ => {
                if landing.try_reserve_exact(job.plan.destination_size as usize).is_err() {
                    return fail(job, E_OUTOFMEMORY);
                }
                landing.resize(job.plan.destination_size as usize, 0);
                landing.as_ptr() as u64
            }
        };
        job.view = Some(PageDestination { view, landing });
    }
    job.times.mapped = stats::stamp();
    let plan = job.plan;
    job.writing = Some(xsemu_memory::watch::writing(plan.destination, u64::from(plan.destination_size)));
    job.times.tracked = stats::stamp();
    if !writable(plan.destination, plan.destination_size as usize) {
        stats::COUNTERS.unwritable.fetch_add(1, Ordering::Relaxed);
        return fail(job, error::ACCESS_VIOLATION);
    }
    let port = HANDLE(engine.port as *mut c_void);
    let Source::File { offset } = plan.source else {
        job.times.started = stats::stamp();
        let started = Box::new(Started { ov: OVERLAPPED::default(), job, staging: Staging::none(), head: 0 });
        let ov = Box::into_raw(started) as *const OVERLAPPED;
        // SAFETY: the engine's port; the packet carries the job back to a completion thread.
        return match unsafe { PostQueuedCompletionStatus(port, 0, MEMORY, Some(ov)) } {
            Ok(()) => Ok(()),
            // SAFETY: not posted, so still ours.
            Err(e) => fail(unsafe { Box::from_raw(ov as *mut Started) }.job, e.code().0),
        };
    };
    let Some(file) = job.file.clone() else { return fail(job, error::FILE_NOT_OPEN) };
    if offset.checked_add(u64::from(plan.source_size)).is_none_or(|end| end > file.size) {
        return fail(job, error::END_OF_FILE);
    }
    let Some(read) = plan.file_read(offset, file.unit) else { return fail(job, E_OUTOFMEMORY) };
    let staging = if read.direct { Some(Staging::none()) } else { Staging::new(read.len as usize, file.unit.max(16) as usize) };
    let Some(staging) = staging else { return fail(job, E_OUTOFMEMORY) };
    let Some(handle) = file.start_read() else { return fail(job, error::FILE_NOT_OPEN) };
    let mut started = Box::new(Started { ov: OVERLAPPED::default(), job, staging, head: read.head as usize });
    started.ov.Anonymous.Anonymous.Offset = read.start as u32;
    started.ov.Anonymous.Anonymous.OffsetHigh = (read.start >> 32) as u32;
    let into = if read.direct { plan.destination as *mut u8 } else { started.staging.as_mut_ptr() };
    let raw = Box::into_raw(started);
    // SAFETY: `into` holds `read.len` writable bytes (the destination, checked above, when the read
    // is its own bytes, or the staging buffer), kept alive by the job until the completion arrives;
    // `raw`'s OVERLAPPED stays put until then.
    let buffer = unsafe { std::slice::from_raw_parts_mut(into, read.len as usize) };
    // SAFETY: the job is ours until the read starts.
    unsafe { (*raw).job.times.started = stats::stamp() };
    let call = stats::stamp();
    // SAFETY: an open overlapped file associated with the port.
    let result = unsafe { ReadFile(handle, Some(buffer), None, Some(&raw mut (*raw).ov)) };
    if let Some(call) = call {
        stats::COUNTERS.read_call(call.elapsed().as_nanos() as u64, result.is_ok());
    }
    match result {
        Ok(()) => Ok(()),
        Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => Ok(()),
        Err(e) => {
            file.read_done();
            // SAFETY: the read never started, so no completion comes for it.
            fail(unsafe { Box::from_raw(raw) }.job, e.code().0)
        }
    }
}

fn complete(engine: &'static Engine) {
    let _scope = owner_scope(Owner::Storage);
    let port = HANDLE(engine.port as *mut c_void);
    loop {
        let (mut bytes, mut key, mut ov) = (0u32, 0usize, std::ptr::null_mut::<OVERLAPPED>());
        // SAFETY: the engine's port and our out values.
        let ok = unsafe { GetQueuedCompletionStatus(port, &mut bytes, &mut key, &mut ov, INFINITE) };
        if ov.is_null() {
            continue;
        }
        // SAFETY: every OVERLAPPED on this port is a `Started` the issuing thread leaked to it.
        let started = unsafe { Box::from_raw(ov as *mut Started) };
        let failed = match ok {
            Ok(()) => None,
            // SAFETY: this thread's last error, for the failed read.
            Err(_) => Some(unsafe { GetLastError() }),
        };
        let file = if key == FILE { started.job.file.clone() } else { None };
        let Started { mut job, staging, head, .. } = *started;
        job.times.arrived = stats::stamp();
        if let Some(f) = file {
            f.read_done();
        }
        settle(engine);
        let landed = Landed { staging, head, key, bytes, failed };
        if unpacks(&job.plan) {
            bcpack::when_ready(Box::new(move || {
                done(job, landed);
                unpacked(engine);
            }));
            continue;
        }
        done(job, landed);
    }
}

/// What came back for a job: its staging buffer and where its bytes start there, its completion
/// key, the bytes read and the read's error.
struct Landed {
    staging: Staging,
    head: usize,
    key: usize,
    bytes: u32,
    failed: Option<windows::Win32::Foundation::WIN32_ERROR>,
}

/// Finishes a read that came back (or a memory source's packet). BCPack's run once the Core has
/// the tables or won't ([`bcpack::when_ready`]), counted as unpacking until then.
fn done(mut job: Job, landed: Landed) {
    let Landed { staging, head, key, bytes, failed } = landed;
    let plan = job.plan;
    if job.queue.is_closed() {
        return finish(job, S_OK, true, 0, 0);
    }
    if let Some(e) = failed {
        let hr = if e == ERROR_HANDLE_EOF { error::END_OF_FILE } else { from_win32(e.0) };
        return finish(job, hr, true, u64::from(bytes), 0);
    }
    let read = u64::from(plan.source_size);
    let staged = key == FILE && staging.layout.size() > 0;
    let needed = if staged { head as u64 + read } else { read };
    if key == FILE && u64::from(bytes) < needed {
        return finish(job, error::END_OF_FILE, true, u64::from(bytes), 0);
    }
    let source: &[u8] = match (key, plan.source) {
        (MEMORY, Source::Memory { address }) => {
            if !readable(address, plan.source_size as usize) {
                stats::COUNTERS.unwritable.fetch_add(1, Ordering::Relaxed);
                return finish(job, error::ACCESS_VIOLATION, true, 0, 0);
            }
            // SAFETY: committed, readable title memory (checked just now) the request names.
            unsafe { std::slice::from_raw_parts(address as *const u8, plan.source_size as usize) }
        }
        // SAFETY: the read wrote at least `head + source_size` bytes (checked above).
        _ if staged => unsafe { staging.bytes(head, plan.source_size as usize) },
        _ => &[],
    };
    job.times.decoding = stats::stamp();
    // SAFETY: the destination's pages are committed and writable (checked before the read).
    let dst = unsafe { std::slice::from_raw_parts_mut(plan.destination as *mut u8, plan.destination_size as usize) };
    let result = match plan.transform {
        Transform::Zlib => {
            stats::COUNTERS.inflated.fetch_add(1, Ordering::Relaxed);
            timed_inflate(source, dst).inspect_err(|_| {
                stats::COUNTERS.inflate_failures.fetch_add(1, Ordering::Relaxed);
            })
        }
        Transform::Bcpack { mode } => unpack(mode, source, dst),
        Transform::ZlibBcpack { mode, intermediate } => {
            let _scope = owner_scope(Owner::Storage);
            let mut packed = Vec::new();
            if packed.try_reserve_exact(intermediate as usize).is_err() {
                return finish(job, E_OUTOFMEMORY, true, read, 0);
            }
            packed.resize(intermediate as usize, 0);
            stats::COUNTERS.inflated.fetch_add(1, Ordering::Relaxed);
            match timed_inflate(source, &mut packed) {
                Ok(n) if n == packed.len() => unpack(mode, &packed, dst),
                Ok(_) => Err(error::INVALID_INTERMEDIATE_SIZE),
                Err(hr) => {
                    stats::COUNTERS.inflate_failures.fetch_add(1, Ordering::Relaxed);
                    Err(hr)
                }
            }
        }
        Transform::Copy if key == MEMORY || staged => {
            dst.copy_from_slice(source);
            Ok(dst.len())
        }
        Transform::Copy => Ok(bytes as usize),
    };
    match result {
        Ok(n) => {
            if let Some(pages) = job.view.as_ref().filter(|p| !p.landing.is_empty()) {
                pages.scatter(n.min(pages.landing.len()));
            }
            finish(job, S_OK, true, read, n as u64)
        }
        Err(hr) => finish(job, hr, true, read, 0),
    }
}

/// Inflates zlib `src` into `dst`, timed under `storage.stage_times`.
fn timed_inflate(src: &[u8], dst: &mut [u8]) -> Result<usize, i32> {
    let start = stats::stamp();
    let result = inflate::zlib(src, dst);
    if let Some(start) = start {
        stats::COUNTERS.inflate_ns.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
    result
}

/// Unpacks BCPack `src` in `mode` into all of `dst`, with the tables the plan was made for.
fn unpack(mode: u8, src: &[u8], dst: &mut [u8]) -> Result<usize, i32> {
    let start = Instant::now();
    let _scope = owner_scope(Owner::Storage);
    let result = match bcpack::tables() {
        Some(tables) => bcpack::decode(mode, src, dst, tables).map(|()| dst.len()).map_err(|_| error::DECOMPRESSION_ERROR),
        None => Err(error::DECOMPRESSION_ERROR),
    };
    let c = &stats::COUNTERS;
    c.unpacked.fetch_add(1, Ordering::Relaxed);
    c.unpack_ns.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
    match result {
        Ok(n) => c.unpacked_bytes.fetch_add(n as u64, Ordering::Relaxed),
        Err(_) => c.unpack_failures.fetch_add(1, Ordering::Relaxed),
    };
    result
}

/// Whether every page of `[address, address + len)` is committed and has these protections. The
/// working set answers for resident pages one entry per page; `VirtualQuery` answers the rest, but
/// it measures the whole run of like pages from the address on, which in a title's large mappings
/// is hundreds of megabytes and milliseconds per call.
fn pages(address: u64, len: usize, ok: impl Fn(u32) -> bool) -> bool {
    if resident(address, len, &ok) {
        return true;
    }
    let end = address.saturating_add(len as u64);
    let mut at = address;
    while at < end {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: a query of our own address space.
        let n = unsafe { VirtualQuery(Some(at as *const c_void), &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        if n == 0 || info.State != MEM_COMMIT || info.Protect.0 & PAGE_GUARD.0 != 0 || !ok(info.Protect.0 & 0xFF) {
            return false;
        }
        let next = info.BaseAddress as u64 + info.RegionSize as u64;
        if next <= at {
            return false;
        }
        at = next;
    }
    true
}

/// Whether every page of `[address, address + len)` is in the working set with these protections.
fn resident(address: u64, len: usize, ok: &impl Fn(u32) -> bool) -> bool {
    const PAGE: u64 = 0x1000;
    const VALID: usize = 1;
    let Some(end) = address.checked_add(len as u64) else { return false };
    let mut at = address & !(PAGE - 1);
    let mut batch = [PSAPI_WORKING_SET_EX_INFORMATION::default(); 64];
    while at < end {
        let n = (end.div_ceil(PAGE) - at / PAGE).min(batch.len() as u64) as usize;
        for (i, e) in batch[..n].iter_mut().enumerate() {
            e.VirtualAddress = (at + i as u64 * PAGE) as *mut c_void;
        }
        let size = (n * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32;
        // SAFETY: `batch` holds `n` entries; the query reads our own process's page tables.
        if !unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), batch.as_mut_ptr().cast(), size) }.as_bool() {
            return false;
        }
        for e in &batch[..n] {
            // SAFETY: every bit pattern is a valid `usize`.
            let flags = unsafe { e.VirtualAttributes.Flags };
            let protect = ((flags >> 4) & 0x7FF) as u32;
            if flags & VALID == 0 || protect & PAGE_GUARD.0 != 0 || !ok(protect & 0xFF) {
                return false;
            }
        }
        at += n as u64 * PAGE;
    }
    true
}

/// The Core's addresses of a destination in physical pages: the title's array of page numbers at
/// `pages`, as many as `offset` and `size` bytes reach; none where the array can't be read or a
/// number isn't one of the title's pages.
fn destination_view(pages: u64, offset: u32, size: u32) -> Option<xsemu_memory::core_view::CoreView> {
    const PAGE: u64 = 0x1_0000;
    let count = (u64::from(offset) + u64::from(size)).div_ceil(PAGE) as usize;
    if !readable(pages, count * 8) {
        return None;
    }
    // SAFETY: the title's array of `count` page numbers, readable (checked just now).
    let frames = unsafe { std::slice::from_raw_parts(pages as *const u64, count) };
    xsemu_memory::core_view::CoreView::map(frames, u64::from(offset), u64::from(size)).ok()
}

fn writable(address: u64, len: usize) -> bool {
    let w = [PAGE_READWRITE, PAGE_WRITECOPY, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY];
    pages(address, len, |p| w.iter().any(|x| x.0 == p))
}

fn readable(address: u64, len: usize) -> bool {
    let r = [PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY];
    pages(address, len, |p| p != PAGE_NOACCESS.0 && r.iter().any(|x| x.0 == p))
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_PROTECTION_FLAGS, VirtualAlloc, VirtualFree, VirtualProtect,
    };

    use super::*;

    const PAGE: usize = 0x1000;

    /// `pages` pages reserved, the first `committed` of them committed read-write and untouched.
    struct Pages(u64);

    impl Pages {
        fn new(pages: usize, committed: usize) -> Pages {
            // SAFETY: a fresh reservation of our own.
            let base = unsafe { VirtualAlloc(None, pages * PAGE, MEM_RESERVE, PAGE_NOACCESS) } as u64;
            assert_ne!(base, 0);
            // SAFETY: inside the reservation above.
            assert!(!unsafe { VirtualAlloc(Some(base as *const c_void), committed * PAGE, MEM_COMMIT, PAGE_READWRITE) }.is_null());
            Pages(base)
        }

        fn at(&self, page: usize) -> u64 {
            self.0 + (page * PAGE) as u64
        }

        fn touch(&self, pages: std::ops::Range<usize>) {
            for p in pages {
                // SAFETY: a committed read-write page of ours.
                unsafe { std::ptr::write_volatile(self.at(p) as *mut u8, 1) };
            }
        }

        fn protect(&self, page: usize, p: PAGE_PROTECTION_FLAGS) {
            let mut old = PAGE_PROTECTION_FLAGS::default();
            // SAFETY: a committed page of ours.
            unsafe { VirtualProtect(self.at(page) as *const c_void, PAGE, p, &mut old) }.unwrap();
        }
    }

    impl Drop for Pages {
        fn drop(&mut self) {
            // SAFETY: the reservation `new` made.
            unsafe { VirtualFree(self.0 as *mut c_void, 0, MEM_RELEASE) }.unwrap();
        }
    }

    #[test]
    fn every_logical_processor_but_two_completes_reads_and_never_fewer_than_two() {
        let counts: Vec<usize> = [0, 1, 2, 3, 4, 8, 24].into_iter().map(workers_for).collect();
        assert_eq!(counts, [2, 2, 2, 2, 2, 6, 22]);
    }

    fn rw(p: u32) -> bool {
        p == PAGE_READWRITE.0
    }

    #[test]
    fn resident_pages_are_answered_from_the_working_set_across_its_batches() {
        let m = Pages::new(140, 140);
        m.touch(0..140);
        let (start, len) = (m.at(0) + 0x123, 131 * PAGE);
        assert!(resident(start, len, &rw), "an unaligned range over three batches of 64 pages");
        assert!(writable(start, len));
        assert!(readable(start, len));
    }

    #[test]
    fn a_page_that_isnt_resident_falls_back_to_virtual_query() {
        let m = Pages::new(4, 4);
        m.touch(0..2);
        assert!(resident(m.at(0), 2 * PAGE, &rw));
        assert!(!resident(m.at(0), 4 * PAGE, &rw), "committed but never touched, so not in the working set");
        assert!(writable(m.at(0), 4 * PAGE));
    }

    #[test]
    fn read_only_guard_and_uncommitted_pages_fail_by_either_path() {
        let m = Pages::new(8, 6);
        m.touch(0..6);
        m.protect(2, PAGE_READONLY);
        assert!(!resident(m.at(0), 3 * PAGE, &rw));
        assert!(!writable(m.at(0), 3 * PAGE), "a read-only page");
        assert!(readable(m.at(0), 3 * PAGE));
        m.protect(4, PAGE_READWRITE | PAGE_GUARD);
        assert!(!writable(m.at(3), 2 * PAGE), "a guard page");
        assert!(!readable(m.at(3), 2 * PAGE));
        assert!(writable(m.at(5), PAGE));
        assert!(!writable(m.at(5), 2 * PAGE), "a page reserved, not committed");
        assert!(!readable(m.at(6), PAGE));
    }
}
