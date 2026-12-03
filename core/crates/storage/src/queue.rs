//! The console's `IDStorageQueueX` (and X1, X2, whose tables continue it): requests enqueued from
//! the title's threads, statuses, fence signals and events, submitted together, read by the I/O
//! threads (`io.rs`) and completed in the order `ledger.rs` keeps. A full queue submits and waits
//! for room; half full, it submits on its own unless the title turned that off. Failures go to the
//! queue's error record and signal its error event.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Instant;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent};
use windows::core::PCWSTR;
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::abi::{
    AUTO_SUBMIT_DISABLED, COMMAND_EVENT, COMMAND_REQUEST, COMMAND_SIGNAL, COMMAND_STATUS, ErrorRecord, FailedCommand, FailedRequest,
    FirstFailure, MAX_PATH, MAX_REQUEST_NAME, PRIORITY_LOW, QUEUE2, QueueDesc1, QueueInfo, QueueInfo1, Request, SOURCE_FILE, error,
};
use crate::com::{Object, Table};
use crate::factory::{FILE_TABLE, FileObject, FileState, STATUS_TABLE, StatusObject, StatusState};
use crate::io::{self, Job};
use crate::ledger::{Fired, Ledger};
use crate::request::{Fails, plan};
use crate::{signal_fence, stats, unknown_slots};

pub const SLOTS: usize = QUEUE2.slots();
pub type QueueObject = Object<QueueState, SLOTS>;

/// One request in the ledger: planned, or failed already with its error.
pub struct Entry {
    work: Result<crate::request::Plan, i32>,
    file: Option<Arc<crate::factory::FileState>>,
    request: Request,
    enqueued: Instant,
}

// SAFETY: the request's name pointer is only read on failure, while the title keeps it alive.
unsafe impl Send for Entry {}

pub enum Wait {
    Status(Arc<StatusState>, u32),
    /// A title fence and the value to signal.
    Signal(TitleRef, u64),
    Event(usize),
}

/// A reference held on a title's COM object (a fence), released when dropped: whether the wait
/// fires, the queue closes or it is dropped unsubmitted.
pub struct TitleRef(usize);

impl TitleRef {
    fn hold(object: usize) -> TitleRef {
        title_unknown(object, 1);
        TitleRef(object)
    }
}

impl Drop for TitleRef {
    fn drop(&mut self) {
        title_unknown(self.0, 2);
    }
}

struct Inner {
    ledger: Ledger<Entry, Wait>,
    /// Failed requests by number, kept until they complete, for the error record.
    record: Option<ErrorRecord>,
    failures: u32,
    /// Requests handed to the I/O threads and not yet completed.
    running: usize,
}

pub struct QueueState {
    desc: QueueDesc1,
    state: Mutex<Inner>,
    room: Condvar,
    error_event: usize,
    closed: AtomicBool,
}

// SAFETY: the description's name pointer is the title's, handed back as given; the rest is
// mutex-guarded or atomic.
unsafe impl Send for QueueState {}
// SAFETY: as above.
unsafe impl Sync for QueueState {}

impl QueueState {
    pub fn new(desc: QueueDesc1) -> Result<Arc<QueueState>, i32> {
        // SAFETY: a new manual-reset event, unsignalled.
        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|e| e.code().0)?;
        let q = Arc::new(QueueState {
            desc,
            state: Mutex::new(Inner { ledger: Ledger::new(), record: None, failures: 0, running: 0 }),
            room: Condvar::new(),
            error_event: event.0 as usize,
            closed: AtomicBool::new(false),
        });
        stats::COUNTERS.queue_made(q.priority_index());
        Ok(q)
    }

    /// The queue's priority as an index, low first.
    pub fn priority_index(&self) -> usize {
        (self.desc.desc.priority - PRIORITY_LOW) as usize
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn capacity(&self) -> usize {
        usize::from(self.desc.desc.capacity)
    }

    fn auto_submit(&self) -> bool {
        self.desc.options & AUTO_SUBMIT_DISABLED == 0
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records that request `n`, handed to the I/O threads, completed; fires what that lets fire.
    /// `job` (when it ran) names it in an error record.
    pub fn complete(&self, n: u64, hresult: i32, job: Option<&Job>) {
        let _scope = owner_scope(Owner::Storage);
        let mut g = self.lock();
        g.running -= 1;
        let fired = g.ledger.complete(n, hresult);
        if hresult < 0 {
            let failed = job.map(|j| (j.request, j.file.as_ref().map(|f| f.path.clone())));
            self.fail(&mut g, hresult, COMMAND_REQUEST, failed);
        }
        self.fire(&mut g, fired);
        drop(g);
        self.room.notify_all();
    }

    fn fail(&self, g: &mut Inner, hresult: i32, command_type: i32, request: Option<(Request, Option<Vec<u16>>)>) {
        g.failures += 1;
        if g.record.is_none() {
            let command = match request {
                Some((r, path)) => FailedCommand { request: failed_request(&r, path.as_deref()) },
                None => FailedCommand { other: [0; 2] },
            };
            g.record = Some(ErrorRecord { failure_count: 0, first: FirstFailure { hresult, command_type, command } });
        }
        // SAFETY: the queue's own event.
        let _ = unsafe { SetEvent(HANDLE(self.error_event as *mut c_void)) };
    }

    /// Fires waits in order, under the queue's lock so they land in enqueue order.
    fn fire(&self, g: &mut Inner, fired: Vec<Fired<Wait>>) {
        if self.is_closed() {
            return;
        }
        let p = self.priority_index();
        for Fired { wait, hresult } in fired {
            match wait {
                Wait::Status(array, index) => {
                    stats::COUNTERS.statuses[p].fetch_add(1, Ordering::Relaxed);
                    array.set(index, hresult);
                }
                Wait::Signal(fence, value) => {
                    stats::COUNTERS.fences[p].fetch_add(1, Ordering::Relaxed);
                    if !signal_fence(fence.0 as *mut c_void, value) {
                        self.fail(g, error::INVALID_FENCE, COMMAND_SIGNAL, None);
                    }
                }
                Wait::Event(event) => {
                    // SAFETY: the title's event handle.
                    if unsafe { SetEvent(HANDLE(event as *mut c_void)) }.is_err() {
                        self.fail(g, crate::abi::E_INVALIDARG, COMMAND_EVENT, None);
                    }
                }
            }
        }
    }

    /// Submits what is enqueued: starts its requests and fires what can fire already.
    fn submit(self: &Arc<Self>, g: &mut Inner) {
        let s = g.ledger.submit();
        self.fire(g, s.fired);
        let mut jobs = Vec::new();
        let mut failed = Vec::new();
        let submitted = Instant::now();
        for (n, e) in s.requests {
            match e.work {
                Ok(plan) => jobs.push(Job {
                    queue: self.clone(),
                    seq: n,
                    plan,
                    file: e.file,
                    request: e.request,
                    enqueued: e.enqueued,
                    submitted,
                    issued: None,
                    arrived: None,
                    decoding: None,
                    writing: None,
                }),
                Err(hr) => failed.push((n, hr, e)),
            }
        }
        for (n, hr, e) in failed {
            self.fail_now(g, n, hr, e.enqueued, e.request, e.file.as_ref());
        }
        if jobs.is_empty() {
            return;
        }
        g.running += jobs.len();
        if let Err(jobs) = io::start(jobs) {
            g.running -= jobs.len();
            for j in jobs {
                self.fail_now(g, j.seq, error::UNSUPPORTED_FILE, j.enqueued, j.request, j.file.as_ref());
            }
        }
    }

    /// Completes request `n`, which never reached the I/O threads, as failed with `hresult`.
    fn fail_now(&self, g: &mut Inner, n: u64, hresult: i32, enqueued: Instant, request: Request, file: Option<&Arc<FileState>>) {
        stats::COUNTERS.finished(self.priority_index(), false, true, enqueued.elapsed().as_nanos() as u64);
        let fired = g.ledger.complete(n, hresult);
        self.fail(g, hresult, COMMAND_REQUEST, Some((request, file.map(|f| f.path.clone()))));
        self.fire(g, fired);
    }

    /// Adds one command, making room first: a full queue submits and waits.
    fn enqueue(self: &Arc<Self>, add: impl FnOnce(&mut Inner)) {
        let _scope = owner_scope(Owner::Storage);
        let mut g = self.lock();
        while g.ledger.outstanding() + 1 >= self.capacity() && !self.is_closed() {
            if g.ledger.unsubmitted() > 0 {
                self.submit(&mut g);
                continue;
            }
            g = self.room.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        if self.is_closed() {
            return;
        }
        add(&mut g);
        if self.auto_submit() && g.ledger.unsubmitted() >= self.capacity() / 2 {
            self.submit(&mut g);
        }
    }
}

impl Drop for QueueState {
    fn drop(&mut self) {
        stats::COUNTERS.queue_gone(self.priority_index());
        // SAFETY: the queue's own event, closed once.
        let _ = unsafe { CloseHandle(HANDLE(self.error_event as *mut c_void)) };
    }
}

fn failed_request(r: &Request, path: Option<&[u16]>) -> FailedRequest {
    let mut filename = [0u16; MAX_PATH];
    if let Some(p) = path {
        let n = p.len().min(MAX_PATH - 1);
        filename[..n].copy_from_slice(&p[..n]);
    }
    let mut name = [0u8; MAX_REQUEST_NAME];
    if !r.name.is_null() {
        // SAFETY: the title's NUL-terminated name, alive until the request completes.
        let s = unsafe { std::ffi::CStr::from_ptr(r.name.cast()) }.to_bytes();
        let n = s.len().min(MAX_REQUEST_NAME - 1);
        name[..n].copy_from_slice(&s[..n]);
    }
    let memory = r.options >> 22 & 1 != 0;
    FailedRequest {
        options: r.options,
        destination: r.destination,
        destination_size: r.destination_size,
        filename,
        file_offset: if memory { 0 } else { r.file_offset },
        source: if memory { r.source } else { 0 },
        source_size: r.source_size,
        cancellation_tag: r.cancellation_tag,
        name,
    }
}

/// A title object's `AddRef` (slot 1) and `Release` (slot 2).
fn title_unknown(object: usize, slot: usize) {
    // SAFETY: a COM object the title passed, with its table first.
    unsafe {
        let f: unsafe extern "system" fn(usize) -> u32 = std::mem::transmute(*(*(object as *const *const usize)).add(slot));
        f(object);
    }
}

pub static QUEUE_TABLE: Table<SLOTS> = Table([
    unknown_slots!(QueueState, SLOTS)[0],
    unknown_slots!(QueueState, SLOTS)[1],
    unknown_slots!(QueueState, SLOTS)[2],
    enqueue_request as *const (),
    enqueue_status as *const (),
    enqueue_signal as *const (),
    submit as *const (),
    cancel_requests_with_tag as *const (),
    close as *const (),
    get_error_event as *const (),
    retrieve_error_record as *const (),
    query as *const (),
    enqueue_set_event as *const (),
    query1 as *const (),
]);

fn queue<'a>(this: *const QueueObject) -> &'a Arc<QueueState> {
    // SAFETY: the table only reaches these functions through our queues.
    &unsafe { Object::this(this) }.state
}

unsafe extern "system" fn enqueue_request(this: *const QueueObject, request: *const Request) {
    let q = queue(this);
    if request.is_null() || q.is_closed() {
        return;
    }
    // SAFETY: the title's request.
    let r = unsafe { *request };
    let mut work = plan(&r, q.desc.desc.source_type, crate::bcpack::modes()).map_err(|f| {
        if let Fails::Refused(k) = f {
            stats::COUNTERS.refuse(k);
        }
        f.hresult()
    });
    let mut file = None;
    if work.is_ok() && q.desc.desc.source_type == SOURCE_FILE {
        // SAFETY: the title's file pointer, checked against our table.
        match unsafe { FileObject::from_title(r.source as *const c_void, &FILE_TABLE) } {
            Some(f) if !f.state.is_closed() => file = Some(f.state.clone()),
            _ => work = Err(error::FILE_NOT_OPEN),
        }
    }
    stats::COUNTERS.enqueued(q.priority_index());
    q.enqueue(|g| {
        g.ledger.request(Entry { work, file, request: r, enqueued: Instant::now() });
    });
}

unsafe extern "system" fn enqueue_status(this: *const QueueObject, array: *const c_void, index: u32) {
    let q = queue(this);
    // SAFETY: the title's status array pointer, checked against our table.
    let Some(a) = (unsafe { StatusObject::from_title(array, &STATUS_TABLE) }) else {
        let mut g = q.lock();
        q.fail(&mut g, error::INVALID_STATUS_ARRAY, COMMAND_STATUS, None);
        return;
    };
    let a = a.state.clone();
    if !a.pend(index) {
        let mut g = q.lock();
        q.fail(&mut g, error::INDEX_BOUND, COMMAND_STATUS, None);
        return;
    }
    q.enqueue(|g| g.ledger.wait(Wait::Status(a, index), true));
}

unsafe extern "system" fn enqueue_signal(this: *const QueueObject, fence: *mut c_void, value: u64) {
    let q = queue(this);
    if fence.is_null() {
        let mut g = q.lock();
        q.fail(&mut g, error::INVALID_FENCE, COMMAND_SIGNAL, None);
        return;
    }
    let held = TitleRef::hold(fence as usize);
    q.enqueue(|g| g.ledger.wait(Wait::Signal(held, value), false));
}

unsafe extern "system" fn enqueue_set_event(this: *const QueueObject, event: *mut c_void) {
    queue(this).enqueue(|g| g.ledger.wait(Wait::Event(event as usize), false));
}

unsafe extern "system" fn submit(this: *const QueueObject) {
    let q = queue(this);
    let _scope = owner_scope(Owner::Storage);
    let mut g = q.lock();
    q.submit(&mut g);
}

unsafe extern "system" fn cancel_requests_with_tag(this: *const QueueObject, mask: u64, value: u64) {
    let q = queue(this);
    let p = q.priority_index();
    for e in q.lock().ledger.cancel_unsubmitted(|e| e.request.cancellation_tag & mask == value) {
        stats::COUNTERS.finished(p, false, false, e.enqueued.elapsed().as_nanos() as u64);
    }
    for job in io::cancel(q, |tag| tag & mask == value) {
        stats::COUNTERS.finished(p, false, false, job.enqueued.elapsed().as_nanos() as u64);
        q.complete(job.seq, crate::abi::S_OK, None);
    }
}

/// Closes the queue whatever its count: nothing enqueued from here on runs, nothing fires, and
/// requests not started are dropped; returns once the reads already started have finished, so the
/// title may reuse their destinations.
unsafe extern "system" fn close(this: *const QueueObject) {
    let q = queue(this);
    q.closed.store(true, Ordering::Release);
    q.room.notify_all();
    for job in io::cancel(q, |_| true) {
        stats::COUNTERS.finished(q.priority_index(), false, false, job.enqueued.elapsed().as_nanos() as u64);
        q.complete(job.seq, crate::abi::S_OK, None);
    }
    let mut g = q.lock();
    while g.running > 0 {
        g = q.room.wait(g).unwrap_or_else(|e| e.into_inner());
    }
}

unsafe extern "system" fn get_error_event(this: *const QueueObject) -> *mut c_void {
    queue(this).error_event as *mut c_void
}

unsafe extern "system" fn retrieve_error_record(this: *const QueueObject, out: *mut ErrorRecord) {
    let q = queue(this);
    let mut g = q.lock();
    let record = g.record.take().map(|mut r| {
        r.failure_count = g.failures;
        r
    });
    g.failures = 0;
    // SAFETY: the queue's own event.
    let _ = unsafe { ResetEvent(HANDLE(q.error_event as *mut c_void)) };
    if !out.is_null() {
        let empty = ErrorRecord {
            failure_count: 0,
            first: FirstFailure { hresult: 0, command_type: -1, command: FailedCommand { other: [0; 2] } },
        };
        // SAFETY: the title's record.
        unsafe { *out = record.unwrap_or(empty) };
    }
}

fn info(q: &QueueState) -> (u16, u16) {
    let g = q.lock();
    let cap = q.capacity();
    let empty = cap.saturating_sub(1 + g.ledger.outstanding()) as u16;
    let until = if q.auto_submit() { (cap / 2).saturating_sub(g.ledger.unsubmitted()) as u16 } else { 0 };
    (empty, until)
}

unsafe extern "system" fn query(this: *const QueueObject, out: *mut QueueInfo) {
    let q = queue(this);
    if out.is_null() {
        return;
    }
    let (empty_slots, until_auto_submit) = info(q);
    // SAFETY: the title's info.
    unsafe { *out = QueueInfo { desc: q.desc.desc, empty_slots, until_auto_submit } };
}

unsafe extern "system" fn query1(this: *const QueueObject, out: *mut QueueInfo1) {
    let q = queue(this);
    if out.is_null() {
        return;
    }
    let (empty_slots, until_auto_submit) = info(q);
    // SAFETY: the title's info.
    unsafe { *out = QueueInfo1 { desc: q.desc, empty_slots, until_auto_submit } };
}
