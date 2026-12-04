//! The script's devices (`script.rs` plays the script): a keyboard and a gamepad of the Core's own,
//! made for the controls a script uses, that the Core's `IGameInput` (`hub.rs`) hands a title beside
//! the PC's devices or alone. Each change the script makes is a new reading of its device, as a real
//! device's readings come: a sequence number and a timestamp on GameInput's clock, found by
//! `GetCurrentReading` (the newest of every device when the title names none), `GetNextReading` and
//! `GetPreviousReading`, and given to the title's reading callbacks; the devices are found by device
//! callbacks and `FindDevice*`. Nothing goes through the OS's input.
//!
//! Readings and devices live as long as the process, as the hub does: a script makes a few hundred.

use std::cell::Cell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, TryLockError};
use std::time::{Duration, Instant};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::thread::{Role, spawn};

use crate::abi::{
    DEVICE, DeviceInfo, E_NOINTERFACE, E_NOTIMPL, E_POINTER, ENUMERATION_BLOCKING, ENUMERATION_NONE, FAMILY_HID, FAMILY_XBOX_ONE,
    GameInputString, GamepadInfo, GamepadState, Guid, IUNKNOWN, KIND_GAMEPAD, KIND_KEYBOARD, KIND_UI_NAVIGATION, KeyState, KeyboardInfo,
    LABEL_UNKNOWN, READING, READING_NOT_FOUND, S_OK, STATUS_CONNECTED, STATUS_INPUT_ENABLED,
};
use crate::hub::{Out, Table, timestamp};
use windows::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
use windows::Win32::System::Threading::{CreateEventW, GetCurrentProcess, ResetEvent, SetEvent};

use crate::script::{Held, Now, Player, Script, Status, set_status, ui_navigation, update_status};
use crate::title_thread;

/// What the script's devices report as their status.
const STATUS: u32 = STATUS_CONNECTED | STATUS_INPUT_ENABLED;

/// One of the script's devices, as `IGameInputDevice`.
#[repr(C)]
pub struct Device {
    table: &'static Table<{ DEVICE.slots() }>,
    kind: u32,
    info: DeviceInfo,
    /// Its readings so far: each reading's sequence number counts the device's own.
    sequence: AtomicU64,
}

/// One reading of a script device, as `IGameInputReading`.
#[repr(C)]
pub struct Reading {
    table: &'static Table<{ READING.slots() }>,
    device: &'static Device,
    sequence: u64,
    timestamp: u64,
    keys: Vec<KeyState>,
    pad: GamepadState,
}

/// A title callback on the script's devices.
#[derive(Clone, Copy)]
struct Registration {
    token: u64,
    devices: bool,
    device: usize,
    kind: u32,
    status: u32,
    context: usize,
    callback: usize,
}

static DEVICES: OnceLock<Vec<&'static Device>> = OnceLock::new();
/// Every reading, oldest first.
static READINGS: Mutex<Vec<&'static Reading>> = Mutex::new(Vec::new());
static REGISTRATIONS: Mutex<Vec<Registration>> = Mutex::new(Vec::new());
/// Held while a title callback runs, the PC's included, so callbacks run one at a time and
/// unregistering can wait for a call under way.
static CALLING: Mutex<()> = Mutex::new(());
static REFS: AtomicU32 = AtomicU32::new(1);
/// Whether the title made a dispatcher: callbacks for the script's devices then wait in [`QUEUE`]
/// for its `Dispatch`, as GameInput's do while a dispatcher is held.
static DISPATCHED: AtomicBool = AtomicBool::new(false);
static QUEUE: Mutex<VecDeque<Work>> = Mutex::new(VecDeque::new());
/// A manual-reset event set while [`QUEUE`] has work: what the Core's dispatcher's wait handles
/// duplicate.
static WORK_EVENT: OnceLock<usize> = OnceLock::new();

thread_local! {
    /// Whether this thread is inside a title callback (unregistering there doesn't wait).
    static IN_CALLBACK: Cell<bool> = const { Cell::new(false) };
}

/// A callback owed to the title.
#[derive(Clone, Copy)]
enum Work {
    Reading(Registration, &'static Reading),
    Device(Registration, &'static Device),
}

impl Work {
    fn token(&self) -> u64 {
        match self {
            Work::Reading(r, _) | Work::Device(r, _) => r.token,
        }
    }

    /// Calls the title's callback, if it is still registered.
    fn deliver(self) {
        if !registered(self.token()) {
            return;
        }
        crate::trace::call(|| match self {
            Work::Reading(r, _) => format!("the Core calls a reading callback (kind {:#x}) with a script reading", r.kind),
            Work::Device(r, _) => format!("the Core calls a device callback (kind {:#x}) with a script device", r.kind),
        });
        match self {
            Work::Reading(r, reading) => {
                // SAFETY: the title's GameInputReadingCallback.
                let f: unsafe extern "system" fn(u64, usize, *const Reading, bool) = unsafe { std::mem::transmute(r.callback) };
                // SAFETY: as above, with a reading that lives as long as the process.
                unsafe { f(r.token, r.context, reading, false) }
            }
            Work::Device(r, device) => {
                // SAFETY: the title's GameInputDeviceCallback.
                let f: unsafe extern "system" fn(u64, usize, *const Device, u64, u32, u32) = unsafe { std::mem::transmute(r.callback) };
                // SAFETY: as above, with a device that lives as long as the process.
                unsafe { f(r.token, r.context, device, timestamp(), STATUS, 0) }
            }
        }
    }
}

/// Runs `f`, a title callback, on this thread readied for title code, one callback at a time.
pub(crate) fn in_callback<R>(f: impl FnOnce() -> R) -> R {
    title_thread();
    if IN_CALLBACK.with(Cell::get) {
        return f();
    }
    let _calling = CALLING.lock().unwrap_or_else(|e| e.into_inner());
    IN_CALLBACK.with(|c| c.set(true));
    let r = f();
    IN_CALLBACK.with(|c| c.set(false));
    r
}

/// Delivers `work` now, or queues it for the title's `Dispatch` when it holds a dispatcher.
fn send(work: Work) {
    if DISPATCHED.load(Ordering::Acquire) {
        QUEUE.lock().unwrap_or_else(|e| e.into_inner()).push_back(work);
        signal(true);
    } else {
        in_callback(|| work.deliver());
    }
}

fn work_event() -> Option<HANDLE> {
    let made = *WORK_EVENT.get_or_init(|| {
        // SAFETY: an unnamed manual-reset event, never closed.
        unsafe { CreateEventW(None, true, false, None) }.map_or(0, |h| h.0 as usize)
    });
    (made != 0).then_some(HANDLE(made as *mut c_void))
}

fn signal(work: bool) {
    if let Some(event) = work_event() {
        // SAFETY: the Core's own event.
        let _ = unsafe { if work { SetEvent(event) } else { ResetEvent(event) } };
    }
}

/// The title made a dispatcher: from now on the script's callbacks run in its `Dispatch`.
pub(crate) fn dispatcher_made() {
    DISPATCHED.store(true, Ordering::Release);
}

/// A handle that is set while the script's callbacks wait for `Dispatch`, for the caller to close.
pub(crate) fn wait_handle() -> windows::core::Result<HANDLE> {
    let event = work_event().ok_or_else(windows::core::Error::from_thread)?;
    let mut dup = HANDLE::default();
    // SAFETY: the Core's own event, duplicated into this process for the caller.
    unsafe { DuplicateHandle(GetCurrentProcess(), event, GetCurrentProcess(), &mut dup, 0, false, DUPLICATE_SAME_ACCESS) }?;
    Ok(dup)
}

/// Runs the script's queued callbacks for up to `quota_us` (0: all of them) on the calling thread;
/// true when some are left.
pub(crate) fn dispatch(quota_us: u64) -> bool {
    let until = Instant::now() + Duration::from_micros(quota_us);
    loop {
        let next = QUEUE.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        let Some(work) = next else {
            signal(false);
            return false;
        };
        in_callback(|| work.deliver());
        if quota_us != 0 && Instant::now() >= until {
            return !QUEUE.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
        }
    }
}

/// What the Core counts and is told while the script plays.
#[derive(Clone, Copy)]
pub struct Hooks {
    /// The title's frames shown so far, and its presents.
    pub counts: fn() -> (u64, u64),
    /// Called once per input given.
    pub on_input: fn(),
}

/// Makes the devices `script` uses, each with its first reading at rest, so a title that looks for
/// devices from its first instruction finds them. Before the title starts; once per process.
pub fn install(script: &Script) {
    let (keys, pad) = script.uses();
    DEVICES.get_or_init(|| {
        let _scope = owner_scope(Owner::CoreHeap);
        let mut made = Vec::new();
        if keys {
            made.push(&*Box::leak(Box::new(keyboard())));
        }
        if pad {
            made.push(&*Box::leak(Box::new(gamepad())));
        }
        for &device in &made {
            push(device, &Held::default(), false);
        }
        eprintln!("xsemu-core: input script devices: {}", describe(keys, pad));
        made
    });
}

/// Plays `script` on its own thread, on the clock that started at `started` (the clock `--grab-at`
/// counts); `source` names it for the log and the overlay. Installs its devices if
/// [`install`] hasn't.
pub fn play(script: Script, source: String, started: Instant, hooks: Hooks) -> std::io::Result<()> {
    install(&script);
    let steps = script.steps.len();
    set_status(Status { source: source.clone(), steps, next: script.steps.first().map(|s| s.source.clone()), ..Status::default() });
    eprintln!("xsemu-core: input script {source}: {steps} steps");
    spawn("input.script", Role::Other, move || run(Player::new(script), started, hooks)).map(|_| ())
}

fn describe(keys: bool, pad: bool) -> &'static str {
    match (keys, pad) {
        (true, true) => "a keyboard and a gamepad",
        (true, false) => "a keyboard",
        (false, true) => "a gamepad",
        (false, false) => "none",
    }
}

fn run(mut player: Player, started: Instant, hooks: Hooks) {
    let mut held = Held::default();
    loop {
        let (frames, presents) = (hooks.counts)();
        let elapsed = started.elapsed();
        let fired = player.poll(Now { elapsed, frames, presents });
        let mut changed = (false, false);
        for f in &fired {
            held.apply(f.input);
            if f.input.is_key() {
                changed.0 = true;
            } else {
                changed.1 = true;
            }
            eprintln!("xsemu-core: input script {:.3} s (line {}): {}", elapsed.as_secs_f64(), f.line, f.input);
            (hooks.on_input)();
        }
        for &device in DEVICES.get().into_iter().flatten() {
            if (device.kind & KIND_KEYBOARD != 0 && changed.0) || (device.kind & KIND_GAMEPAD != 0 && changed.1) {
                push(device, &held, true);
            }
        }
        update_status(|s| {
            (s.fired, s.steps) = player.progress();
            s.inputs += fired.len() as u64;
            s.next = player.next_step().map(str::to_owned);
            if let Some(f) = fired.last() {
                s.last = Some(format!("{:.1} s: {}", elapsed.as_secs_f64(), f.input));
            }
            s.done = player.done();
        });
        if player.done() {
            eprintln!("xsemu-core: input script finished at {:.3} s", started.elapsed().as_secs_f64());
            return;
        }
        let wait = player.wake().map_or(Duration::from_millis(5), |at| at.saturating_sub(started.elapsed()));
        std::thread::sleep(wait.min(Duration::from_millis(5)));
    }
}

/// A new reading of `device` holding `held`; with `call`, owed to the reading callbacks that want it.
fn push(device: &'static Device, held: &Held, call: bool) {
    let reading: &'static Reading = {
        let _scope = owner_scope(Owner::CoreHeap);
        Box::leak(Box::new(Reading {
            table: &READING_TABLE,
            device,
            sequence: device.sequence.fetch_add(1, Ordering::Relaxed) + 1,
            timestamp: timestamp(),
            keys: if device.kind & KIND_KEYBOARD != 0 { held.key_states() } else { Vec::new() },
            pad: if device.kind & KIND_GAMEPAD != 0 { held.gamepad() } else { GamepadState::default() },
        }))
    };
    READINGS.lock().unwrap_or_else(|e| e.into_inner()).push(reading);
    if !call {
        return;
    }
    let wanted: Vec<Registration> = REGISTRATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|r| {
            !r.devices && r.callback != 0 && (r.device == 0 || r.device == device as *const Device as usize) && r.kind & device.kind != 0
        })
        .copied()
        .collect();
    for r in wanted {
        send(Work::Reading(r, reading));
    }
}

fn registered(token: u64) -> bool {
    REGISTRATIONS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|r| r.token == token)
}

/// Whether the script's devices exist.
pub fn active() -> bool {
    DEVICES.get().is_some_and(|d| !d.is_empty())
}

fn kinds() -> u32 {
    DEVICES.get().into_iter().flatten().fold(0, |k, d| k | d.kind)
}

/// Whether `p` is one of the script's readings.
pub fn is_reading(p: usize) -> bool {
    // SAFETY: a non-null interface pointer starts with its table.
    p != 0 && active() && unsafe { *(p as *const usize) } == &READING_TABLE as *const _ as usize
}

/// Whether `p` is one of the script's devices.
pub fn is_device(p: usize) -> bool {
    p != 0 && DEVICES.get().into_iter().flatten().any(|&d| d as *const Device as usize == p)
}

/// Whether the script's devices answer a call for `kind` on `device`: one of theirs, or any device
/// of a kind they have.
pub(crate) fn answers(kind: u32, device: usize) -> bool {
    is_device(device) || (device == 0 && kind & kinds() != 0)
}

fn matching(r: &Reading, kind: u32, device: usize) -> bool {
    r.device.kind & kind != 0 && (device == 0 || r.device as *const Device as usize == device)
}

/// The newest reading of `kind` on `device` (any of the script's when 0).
pub(crate) fn current(kind: u32, device: usize) -> Option<&'static Reading> {
    READINGS.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().find(|r| matching(r, kind, device)).copied()
}

impl Reading {
    pub(crate) fn timestamp(&self) -> u64 {
        self.timestamp
    }
}

/// Hands `object` (one of the Core's, which live as long as the process) to the caller.
pub(crate) fn hand_out<T>(object: &'static T, out: Out) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    REFS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: the caller's out pointer.
    unsafe { *out = object as *const T as *mut c_void };
    S_OK
}

/// The reading after (`later`) or before `reference` of `kind` on `device`, in the order they were
/// taken; from the oldest or the newest when `reference` isn't one of the script's.
pub(crate) fn step(reference: usize, kind: u32, device: usize, later: bool, out: Out) -> i32 {
    let readings = READINGS.lock().unwrap_or_else(|e| e.into_inner());
    let at = readings.iter().position(|&r| r as *const Reading as usize == reference);
    let found = match (later, at) {
        (true, Some(n)) => readings[n + 1..].iter().find(|r| matching(r, kind, device)),
        (true, None) => readings.iter().find(|r| matching(r, kind, device)),
        (false, Some(n)) => readings[..n].iter().rev().find(|r| matching(r, kind, device)),
        (false, None) => readings.iter().rev().find(|r| matching(r, kind, device)),
    };
    match found.copied() {
        Some(r) => hand_out(r, out),
        None => crate::hub::none(out, READING_NOT_FOUND),
    }
}

/// The timestamp of `reading`, one of the script's.
pub(crate) fn reading_timestamp(reading: usize) -> u64 {
    // SAFETY: as the caller promises (`is_reading`); readings are never freed.
    unsafe { &*(reading as *const Reading) }.timestamp
}

/// The script's first reading of `kind` after `at` (`later`), or its last before, on any of its
/// devices.
pub(crate) fn around(at: u64, kind: u32, later: bool) -> Option<&'static Reading> {
    let readings = READINGS.lock().unwrap_or_else(|e| e.into_inner());
    let mut wanted = readings.iter().filter(|r| matching(r, kind, 0));
    if later { wanted.find(|r| r.timestamp > at) } else { wanted.rev().find(|r| r.timestamp < at) }.copied()
}

/// The newest reading of `device` taken at or before `at`.
pub(crate) fn temporal(at: u64, device: usize, out: Out) -> i32 {
    let found = READINGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .find(|r| r.device as *const Device as usize == device && r.timestamp <= at)
        .copied();
    match found {
        Some(r) => hand_out(r, out),
        None => crate::hub::none(out, READING_NOT_FOUND),
    }
}

/// Records a reading callback on the script's devices under `token`.
pub(crate) fn register_reading(token: u64, device: usize, kind: u32, context: usize, callback: usize) {
    REGISTRATIONS.lock().unwrap_or_else(|e| e.into_inner()).push(Registration {
        token,
        devices: false,
        device,
        kind,
        status: 0,
        context,
        callback,
    });
}

/// Records a device callback on the script's devices under `token` and enumerates them to it as
/// `enumeration` asks: before returning, through the Core's queue (on a thread of its own, or the
/// title's `Dispatch`), or not at all.
#[allow(clippy::too_many_arguments)]
pub(crate) fn register_device(token: u64, device: usize, kind: u32, status: u32, enumeration: u32, context: usize, callback: usize) {
    let r = Registration { token, devices: true, device, kind, status, context, callback };
    REGISTRATIONS.lock().unwrap_or_else(|e| e.into_inner()).push(r);
    if callback == 0 || enumeration == ENUMERATION_NONE {
        return;
    }
    let devices: Vec<&'static Device> = DEVICES
        .get()
        .into_iter()
        .flatten()
        .copied()
        .filter(|d| d.kind & r.kind != 0 && (r.device == 0 || r.device == *d as *const Device as usize) && STATUS & r.status != 0)
        .collect();
    if enumeration == ENUMERATION_BLOCKING {
        for d in devices {
            in_callback(|| Work::Device(r, d).deliver());
        }
    } else if DISPATCHED.load(Ordering::Acquire) {
        devices.into_iter().for_each(|d| send(Work::Device(r, d)));
    } else if let Err(e) = spawn("input.enumerate", Role::Other, move || devices.into_iter().for_each(|d| send(Work::Device(r, d)))) {
        eprintln!("xsemu-core: input script: no thread to enumerate its devices ({e})");
    }
}

/// Forgets the callbacks under `token` and the calls still owed to them. With `wait`, and unless
/// called from inside a callback, waits up to that long for a callback under way; false when one
/// still is. Without, returns at once (`StopCallback`).
pub(crate) fn unregister(token: u64, wait: Option<Duration>) -> bool {
    let had = {
        let mut regs = REGISTRATIONS.lock().unwrap_or_else(|e| e.into_inner());
        let before = regs.len();
        regs.retain(|r| r.token != token);
        regs.len() != before
    };
    if !had {
        return true;
    }
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).retain(|w| w.token() != token);
    let Some(wait) = wait else { return true };
    if IN_CALLBACK.with(Cell::get) {
        return true;
    }
    let until = Instant::now() + wait;
    loop {
        match CALLING.try_lock() {
            Ok(_) | Err(TryLockError::Poisoned(_)) => return true,
            Err(TryLockError::WouldBlock) if Instant::now() >= until => return false,
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_micros(100)),
        }
    }
}

/// The script's device with the ID at `id`.
pub(crate) fn by_id(id: usize) -> Option<&'static Device> {
    if id == 0 {
        return None;
    }
    // SAFETY: the caller's APP_LOCAL_DEVICE_ID.
    let id = unsafe { *(id as *const [u8; 32]) };
    DEVICES.get().into_iter().flatten().copied().find(|d| d.info.device_id == id)
}

/// A string as GameInput hands one out, made once.
fn string(s: &str) -> usize {
    let mut data = s.as_bytes().to_vec();
    data.push(0);
    let mut points: Vec<u32> = s.chars().map(u32::from).collect();
    let count = points.len() as u32;
    points.push(0);
    let data = Box::leak(data.into_boxed_slice());
    let points = Box::leak(points.into_boxed_slice());
    Box::leak(Box::new(GameInputString {
        size_in_bytes: s.len() as u32,
        code_point_count: count,
        data: data.as_ptr() as usize,
        code_points: points.as_ptr() as usize,
    })) as *const GameInputString as usize
}

fn id(name: &str) -> [u8; 32] {
    let mut id = [0u8; 32];
    id[..name.len()].copy_from_slice(name.as_bytes());
    id
}

fn info(kind: u32, family: i32, usage: [u16; 2], vendor: u16, product: u16, name: &str) -> DeviceInfo {
    DeviceInfo {
        info_size: size_of::<DeviceInfo>() as u32,
        vendor_id: vendor,
        product_id: product,
        revision_number: 0,
        interface_number: 0,
        collection_number: 0,
        usage,
        hardware_version: [1, 0, 0, 0],
        firmware_version: [1, 0, 0, 0],
        device_id: id(name),
        device_root_id: id(name),
        device_family: family,
        capabilities: 0,
        supported_input: kind,
        supported_rumble_motors: 0,
        input_report_count: 0,
        output_report_count: 0,
        feature_report_count: 0,
        controller_axis_count: 0,
        controller_button_count: 0,
        controller_switch_count: 0,
        touch_point_count: 0,
        touch_sensor_count: 0,
        force_feedback_motor_count: 0,
        haptic_feedback_motor_count: 0,
        device_string_count: 0,
        device_descriptor_size: 0,
        input_report_info: 0,
        output_report_info: 0,
        feature_report_info: 0,
        controller_axis_info: 0,
        controller_button_info: 0,
        controller_switch_info: 0,
        keyboard_info: 0,
        mouse_info: 0,
        touch_sensor_info: 0,
        motion_info: 0,
        arcade_stick_info: 0,
        flight_stick_info: 0,
        gamepad_info: 0,
        racing_wheel_info: 0,
        ui_navigation_info: 0,
        force_feedback_motor_info: 0,
        haptic_feedback_motor_info: 0,
        display_name: string(name),
        device_strings: 0,
        device_descriptor_data: 0,
    }
}

/// A US keyboard (HID usage page 1, usage 6).
fn keyboard() -> Device {
    let mut info = info(KIND_KEYBOARD, FAMILY_HID, [1, 6], 0, 0, "XSEmu scripted keyboard");
    info.keyboard_info = Box::leak(Box::new(KeyboardInfo {
        kind: 0,
        layout: 0x0409,
        key_count: 104,
        function_key_count: 12,
        max_simultaneous_keys: 16,
        platform_type: 0,
        platform_subtype: 0,
        native_language: string("en-US"),
    })) as *const KeyboardInfo as usize;
    Device { table: &DEVICE_TABLE, kind: KIND_KEYBOARD, info, sequence: AtomicU64::new(0) }
}

/// An Xbox controller (HID usage page 1, usage 5): a gamepad, and the UI navigation its buttons give.
fn gamepad() -> Device {
    let kind = KIND_GAMEPAD | KIND_UI_NAVIGATION;
    let mut info = info(kind, FAMILY_XBOX_ONE, [1, 5], 0x045E, 0x0B12, "XSEmu scripted gamepad");
    info.gamepad_info = Box::leak(Box::new(GamepadInfo { labels: [LABEL_UNKNOWN; 14] })) as *const GamepadInfo as usize;
    Device { table: &DEVICE_TABLE, kind, info, sequence: AtomicU64::new(0) }
}

/// `QueryInterface` for an object whose own interface is `own`.
///
/// # Safety
/// `iid` and `out` are null or the caller's.
unsafe fn query(this: *const c_void, iid: *const Guid, out: Out, own: Guid) -> i32 {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's interface ID and out pointer.
    unsafe {
        if *iid == IUNKNOWN || *iid == own {
            REFS.fetch_add(1, Ordering::Relaxed);
            *out = this as *mut c_void;
            return S_OK;
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn device_query(this: *const c_void, iid: *const Guid, out: Out) -> i32 {
    // SAFETY: the caller's arguments.
    unsafe { query(this, iid, out, DEVICE.iid) }
}

unsafe extern "system" fn reading_query(this: *const c_void, iid: *const Guid, out: Out) -> i32 {
    // SAFETY: the caller's arguments.
    unsafe { query(this, iid, out, READING.iid) }
}

/// The Core's devices and readings live as long as the process: counts never free them.
unsafe extern "system" fn add_ref(_: *const c_void) -> u32 {
    REFS.fetch_add(1, Ordering::Relaxed).saturating_add(1)
}

unsafe extern "system" fn release(_: *const c_void) -> u32 {
    1
}

unsafe extern "system" fn not_implemented(_: *const c_void) -> i32 {
    E_NOTIMPL
}

unsafe extern "system" fn nothing(_: *const c_void) {}

unsafe extern "system" fn no(_: *const c_void) -> bool {
    false
}

unsafe extern "system" fn zero(_: *const c_void) -> u32 {
    0
}

unsafe extern "system" fn get_device_info(this: *const Device) -> *const DeviceInfo {
    // SAFETY: one of the script's devices.
    unsafe { &(*this).info }
}

unsafe extern "system" fn get_device_status(_: *const Device) -> u32 {
    STATUS
}

/// `GameInputBatteryState`: wired, so no battery (all zero: rates and capacities 0, status not present).
unsafe extern "system" fn get_battery_state(_: *const Device, state: *mut [u32; 5]) {
    if !state.is_null() {
        // SAFETY: the caller's battery state.
        unsafe { *state = [0; 5] };
    }
}

static DEVICE_TABLE: Table<{ DEVICE.slots() }> = Table([
    device_query as *const (),
    add_ref as *const (),
    release as *const (),
    get_device_info as *const (),
    get_device_status as *const (),
    get_battery_state as *const (),
    not_implemented as *const (), // CreateForceFeedbackEffect
    no as *const (),              // IsForceFeedbackMotorPoweredOn
    nothing as *const (),         // SetForceFeedbackMotorGain
    not_implemented as *const (), // SetHapticMotorState
    nothing as *const (),         // SetRumbleState
    nothing as *const (),         // SetInputSynchronizationState
    nothing as *const (),         // SendInputSynchronizationHint
    nothing as *const (),         // PowerOff
    not_implemented as *const (), // CreateRawDeviceReport
    not_implemented as *const (), // GetRawDeviceFeature
    not_implemented as *const (), // SetRawDeviceFeature
    not_implemented as *const (), // SendRawDeviceOutput
    not_implemented as *const (), // SendRawDeviceOutputWithResponse
    not_implemented as *const (), // ExecuteRawDeviceIoControl
    not_implemented as *const (), // AcquireExclusiveRawDeviceAccess
    nothing as *const (),         // ReleaseExclusiveRawDeviceAccess
]);

/// The reading `this` points at.
///
/// # Safety
/// `this` is one of the script's readings.
unsafe fn reading<'a>(this: *const Reading) -> &'a Reading {
    // SAFETY: as the caller promises; readings are never freed.
    unsafe { &*this }
}

unsafe extern "system" fn get_input_kind(this: *const Reading) -> u32 {
    // SAFETY: a reading.
    unsafe { reading(this) }.device.kind
}

unsafe extern "system" fn get_sequence_number(this: *const Reading, kind: u32) -> u64 {
    // SAFETY: a reading.
    let r = unsafe { reading(this) };
    if r.device.kind & kind != 0 { r.sequence } else { 0 }
}

unsafe extern "system" fn get_timestamp(this: *const Reading) -> u64 {
    // SAFETY: a reading.
    unsafe { reading(this) }.timestamp
}

unsafe extern "system" fn get_device(this: *const Reading, out: Out) {
    // SAFETY: a reading.
    let device = unsafe { reading(this) }.device;
    hand_out(device, out);
}

/// `GetRawReport`: the script's devices have no raw reports.
unsafe extern "system" fn get_raw_report(_: *const Reading, out: Out) -> bool {
    crate::hub::none(out, 0);
    false
}

unsafe extern "system" fn get_key_count(this: *const Reading) -> u32 {
    // SAFETY: a reading.
    unsafe { reading(this) }.keys.len() as u32
}

unsafe extern "system" fn get_key_state(this: *const Reading, count: u32, out: *mut KeyState) -> u32 {
    // SAFETY: a reading.
    let keys = &unsafe { reading(this) }.keys;
    if out.is_null() {
        return 0;
    }
    let n = keys.len().min(count as usize);
    // SAFETY: the caller's array of `count` key states.
    unsafe { std::ptr::copy_nonoverlapping(keys.as_ptr(), out, n) };
    n as u32
}

/// The four state counts the script's devices don't have: none written.
unsafe extern "system" fn none_written(_: *const Reading, _count: u32, _out: *mut c_void) -> u32 {
    0
}

unsafe extern "system" fn no_state(_: *const Reading, _out: *mut c_void) -> bool {
    false
}

unsafe extern "system" fn get_gamepad_state(this: *const Reading, out: *mut GamepadState) -> bool {
    // SAFETY: a reading.
    let r = unsafe { reading(this) };
    if r.device.kind & KIND_GAMEPAD == 0 || out.is_null() {
        return false;
    }
    // SAFETY: the caller's gamepad state.
    unsafe { *out = r.pad };
    true
}

/// `GetUiNavigationState`: the gamepad's buttons as UI navigation, as a controller gives it.
unsafe extern "system" fn get_ui_navigation_state(this: *const Reading, out: *mut u32) -> bool {
    // SAFETY: a reading.
    let r = unsafe { reading(this) };
    if r.device.kind & KIND_UI_NAVIGATION == 0 || out.is_null() {
        return false;
    }
    // SAFETY: the caller's `GameInputUiNavigationState`, one set of buttons.
    unsafe { *out = ui_navigation(&r.pad) };
    true
}

static READING_TABLE: Table<{ READING.slots() }> = Table([
    reading_query as *const (),
    add_ref as *const (),
    release as *const (),
    get_input_kind as *const (),
    get_sequence_number as *const (),
    get_timestamp as *const (),
    get_device as *const (),
    get_raw_report as *const (),
    zero as *const (),         // GetControllerAxisCount
    none_written as *const (), // GetControllerAxisState
    zero as *const (),         // GetControllerButtonCount
    none_written as *const (), // GetControllerButtonState
    zero as *const (),         // GetControllerSwitchCount
    none_written as *const (), // GetControllerSwitchState
    get_key_count as *const (),
    get_key_state as *const (),
    no_state as *const (),     // GetMouseState
    zero as *const (),         // GetTouchCount
    none_written as *const (), // GetTouchState
    no_state as *const (),     // GetMotionState
    no_state as *const (),     // GetArcadeStickState
    no_state as *const (),     // GetFlightStickState
    get_gamepad_state as *const (),
    no_state as *const (), // GetRacingWheelState
    get_ui_navigation_state as *const (),
]);
