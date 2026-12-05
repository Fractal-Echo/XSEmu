//! Frame events, `PresentX` and the frames that reach the screen (facts note, section 4). The
//! console has no swap chain: a title paces itself on the device's frame events and presents its
//! own resources on a queue. Here a pacing thread runs the [`Pacer`]'s clock, `PresentX` hands the
//! title's planes to the Core's presenter in queue order behind a host fence, and the presenter
//! reports each flip back so the pacing sees the screen the way the console's does.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HANDLE, RECT, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, INFINITE, SetEvent, SetWaitableTimer, TIMER_ALL_ACCESS,
    WaitForMultipleObjects,
};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::thread::{Role, spawn};

use super::com::{ComPtr, E_INVALIDARG, Hresult, S_FALSE, S_OK};
use super::pacing::{EVENTS, FLIP, ORIGIN, Pacer};
use super::planes::Shown;
use super::resource::Resource;

pub fn now() -> u64 {
    let mut t = 0i64;
    // SAFETY: an out pointer of ours.
    let _ = unsafe { QueryPerformanceCounter(&mut t) };
    t as u64
}

fn frequency() -> u64 {
    let mut f = 0i64;
    // SAFETY: as above.
    let _ = unsafe { QueryPerformanceFrequency(&mut f) };
    f.max(1) as u64
}

/// One plane of a presented frame: the title's resource for its first view, the part of it to
/// show and where on the screen (normalized).
pub struct Plane {
    pub resource: ID3D12Resource,
    pub source: Option<RECT>,
    pub dest: [f32; 4],
    pub color_space: u32,
    _keep: ComPtr<Resource>,
}

/// A frame the title presented, ready once the host's `fence` reaches `value`: everything its
/// queue ran before `PresentX` has finished by then. No planes is a black screen.
pub struct ScreenFrame {
    pub token: u64,
    pub planes: Vec<Plane>,
    pub fence: ID3D12Fence,
    pub value: u64,
}

// SAFETY: host resources and fences are free-threaded.
unsafe impl Send for ScreenFrame {}

impl ScreenFrame {
    /// Makes the presenting queue wait for the title's work on this frame.
    pub fn wait_on(&self, queue: &ID3D12CommandQueue) -> windows::core::Result<()> {
        // SAFETY: a valid queue and fence.
        unsafe { queue.Wait(&self.fence, self.value) }
    }
}

struct State {
    pacer: Pacer,
    /// Handles the title asked to have set with each event.
    handles: [Vec<usize>; EVENTS],
    screen: VecDeque<ScreenFrame>,
    stop: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    /// Wakes the pacing thread when the schedule changes.
    wake: HANDLE,
    freq: u64,
}

// SAFETY: the handles are kernel objects; state is mutex-guarded.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn poke(&self) {
        // SAFETY: our own event.
        let _ = unsafe { SetEvent(self.wake) };
    }
}

/// The device's frame events and its screen.
pub struct Frames {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

// SAFETY: a free-threaded host fence; the rest is shared state.
unsafe impl Send for Frames {}
// SAFETY: as above.
unsafe impl Sync for Frames {}

impl Frames {
    pub fn new() -> windows::core::Result<Frames> {
        // SAFETY: an unnamed auto-reset event.
        let wake = unsafe { CreateEventW(None, false, false, None)? };
        let freq = frequency();
        let state = State { pacer: Pacer::new(freq, now()), handles: Default::default(), screen: VecDeque::new(), stop: false };
        let shared = Arc::new(Shared { state: Mutex::new(state), changed: Condvar::new(), wake, freq });
        let clock = shared.clone();
        let thread = spawn("gpu.pacing", Role::Present, move || {
            let _scope = owner_scope(Owner::GpuObjects);
            pace(&clock)
        })
        .map_err(|e| windows::core::Error::new(windows::core::HRESULT(super::com::E_FAIL), e.to_string()))?;
        Ok(Frames { shared, thread: Some(thread) })
    }

    pub fn set_interval(&self, length_us: u32, period: u32, flags: u32) -> bool {
        let ok = self.shared.lock().pacer.set_interval(now(), length_us, period, flags);
        self.shared.poke();
        ok
    }

    pub fn schedule(&self, event: usize, offset_us: u32, enabled: bool, handles: Vec<usize>) {
        let _scope = owner_scope(Owner::GpuObjects);
        let mut s = self.shared.lock();
        s.pacer.schedule(event, offset_us, enabled);
        s.handles[event] = handles;
        drop(s);
        self.shared.poke();
    }

    /// `WaitFrameEventX`: S_OK with what the wait took, or S_FALSE on a timeout. `objects` are
    /// handles that may end the wait too; the index of the one that did, or `None` for the event.
    pub fn wait(&self, event: usize, timeout_ms: u32, objects: &[usize], token_on_timeout: bool) -> (Hresult, u64, Option<u32>) {
        let _scope = owner_scope(Owner::GpuObjects);
        let called = now();
        let deadline = (timeout_ms != INFINITE).then(|| called + u64::from(timeout_ms) * self.shared.freq / 1000);
        let mut s = self.shared.lock();
        loop {
            if let Some(v) = s.pacer.take(event, called, now()) {
                return (S_OK, v, None);
            }
            if !objects.is_empty() {
                let handles: Vec<HANDLE> = objects.iter().map(|h| HANDLE(*h as *mut c_void)).collect();
                // SAFETY: the title's handles; a zero-time poll.
                let r = unsafe { WaitForMultipleObjects(&handles, false, 0) };
                if r.0 < WAIT_OBJECT_0.0 + handles.len() as u32 {
                    return (S_OK, 0, Some(r.0 - WAIT_OBJECT_0.0));
                }
            }
            let t = now();
            if deadline.is_some_and(|d| t >= d) {
                let token = if token_on_timeout && event == ORIGIN { s.pacer.early_token(called, t) } else { 0 };
                return (S_FALSE, token, None);
            }
            let left = deadline.map_or(Duration::from_secs(1), |d| Duration::from_secs_f64((d - t) as f64 / self.shared.freq as f64));
            let step = if objects.is_empty() { left } else { left.min(Duration::from_millis(1)) };
            s = self.shared.changed.wait_timeout(s, step).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// `PresentX`'s call on the title's thread: the pacing learns the frame is on its way.
    pub fn presented(&self, token: u64, called: u64) {
        let _scope = owner_scope(Owner::GpuObjects);
        self.shared.lock().pacer.presented(token, called, now());
        self.shared.poke();
    }

    /// The presenting side of the submit thread, once the host queue has the fence signal.
    pub fn deliver(&self, frame: ScreenFrame) {
        let _scope = owner_scope(Owner::GpuObjects);
        self.shared.lock().screen.push_back(frame);
        self.shared.changed.notify_all();
    }

    /// The newest presented frame, waiting up to `timeout` for one; older ones are dropped (the
    /// pacing marks them so when the newest flips).
    pub fn next(&self, timeout: Duration) -> Option<ScreenFrame> {
        let s = self.shared.lock();
        let (mut s, _) = self.shared.changed.wait_timeout_while(s, timeout, |s| s.screen.is_empty()).unwrap_or_else(|e| e.into_inner());
        let newest = s.screen.pop_back();
        s.screen.clear();
        newest
    }

    /// The presenter showed `token`'s frame.
    pub fn flipped(&self, token: u64) {
        let _scope = owner_scope(Owner::GpuObjects);
        let mut s = self.shared.lock();
        if s.pacer.flipped(token, now()) {
            set_all(&s.handles[FLIP]);
        }
        drop(s);
        self.shared.changed.notify_all();
        self.shared.poke();
    }

    pub fn set_refresh(&self, hz: f32) {
        self.shared.lock().pacer.set_refresh(now(), hz);
        self.shared.poke();
    }

    pub fn pacer<R>(&self, f: impl FnOnce(&Pacer) -> R) -> R {
        f(&self.shared.lock().pacer)
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        self.shared.lock().stop = true;
        self.shared.poke();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // SAFETY: our own event, no longer waited on.
        let _ = unsafe { CloseHandle(self.shared.wake) };
    }
}

fn set_all(handles: &[usize]) {
    for h in handles {
        // SAFETY: a handle the title scheduled; a stale one fails harmlessly.
        let _ = unsafe { SetEvent(HANDLE(*h as *mut c_void)) };
    }
}

/// The pacing thread: sleeps on a high-resolution timer until the pacer's next deadline (or a
/// change), fires what is due, and wakes the waits.
fn pace(shared: &Shared) {
    // SAFETY: an unnamed timer; high resolution where the host has it.
    let timer = unsafe { CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0) }
        .or_else(|_| unsafe { CreateWaitableTimerExW(None, None, 0, TIMER_ALL_ACCESS.0) });
    let Ok(timer) = timer else {
        eprintln!("xsemu-core: d3d12_xs: no waitable timer; frame events won't fire");
        return;
    };
    loop {
        let deadline = {
            let mut s = shared.lock();
            if s.stop {
                break;
            }
            let fired = s.pacer.tick(now());
            for (e, f) in fired.iter().enumerate() {
                if *f {
                    set_all(&s.handles[e]);
                }
            }
            if fired.iter().any(|f| *f) {
                shared.changed.notify_all();
            }
            s.pacer.next_deadline()
        };
        let left = deadline.saturating_sub(now());
        if left == 0 {
            continue;
        }
        let due = -((left as u128 * 10_000_000 / u128::from(shared.freq)).max(1) as i64);
        // SAFETY: our own timer; a relative due time in 100 ns units.
        let _ = unsafe { SetWaitableTimer(timer, &due, 0, None, None, false) };
        // SAFETY: our timer and wake event.
        unsafe { WaitForMultipleObjects(&[timer, shared.wake], false, INFINITE) };
    }
    // SAFETY: our own timer.
    let _ = unsafe { CloseHandle(timer) };
}

/// `D3D12XBOX_PRESENT_PLANE_PARAMETERS` (72 bytes).
#[repr(C)]
pub struct PlaneParams {
    token: u64,
    resource_count: u32,
    resources: *const *mut c_void,
    source_rects: *const RECT,
    dest: *const [f32; 4],
    color_space: u32,
    scale_filter: u32,
    _extended_count: u32,
    _extended: *const c_void,
    flags: u32,
}

const _: () = assert!(size_of::<PlaneParams>() == 72);

/// The title's planes as the screen takes them, back to front, and the frame's token (the
/// planes' newest). Each is also noted for the overlay once it asks ([`super::planes::presented`]).
///
/// # Safety
/// `planes` is null or holds `count` plane parameter blocks.
pub unsafe fn planes(count: u32, planes: *const PlaneParams) -> Result<(u64, Vec<Plane>), Hresult> {
    if count > 2 || (count > 0 && planes.is_null()) {
        return Err(E_INVALIDARG);
    }
    let mut out = Vec::new();
    let mut shown = Vec::new();
    let noted = super::planes::watched();
    let mut token = 0;
    // SAFETY: the caller's contract.
    let list = if count == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(planes, count as usize) } };
    for p in list {
        if p.resource_count == 0 || p.resources.is_null() {
            return Err(E_INVALIDARG);
        }
        // SAFETY: the plane's resource array has at least one entry; the first view is shown.
        let raw = unsafe { *p.resources };
        // SAFETY: the title's resource pointer.
        let Some(r) = (unsafe { super::com::downcast::<Resource>(raw) }) else { return Err(E_INVALIDARG) };
        // SAFETY: a live object the title holds a reference to.
        let Some(keep) = (unsafe { ComPtr::upgrade(r as *const _ as *mut super::com::Com<Resource>) }) else { return Err(E_INVALIDARG) };
        token = token.max(p.token);
        // SAFETY: the title's optional rectangle and placement.
        let (source, dest) = unsafe { (p.source_rects.as_ref().copied(), p.dest.as_ref().copied().unwrap_or([0.0, 0.0, 1.0, 1.0])) };
        let desc = &keep.inner.desc;
        if noted {
            shown.push(Shown {
                width: desc.Width,
                height: desc.Height,
                format: desc.Format.0 as u32,
                color_space: p.color_space,
                flags: p.flags,
                scale_filter: p.scale_filter,
                source: source.map(|r| [r.left, r.top, r.right, r.bottom]),
                dest,
            });
        }
        out.push(Plane { resource: keep.inner.host().clone(), source, dest, color_space: p.color_space, _keep: keep });
    }
    if noted {
        super::planes::presented(shown);
    }
    Ok((token, out))
}
