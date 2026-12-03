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
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::thread::{Role, spawn};

use crate::abi::{
    DEVICE, DeviceInfo, E_NOINTERFACE, E_NOTIMPL, E_POINTER, ENUMERATION_ASYNC, ENUMERATION_BLOCKING, FAMILY_HID, FAMILY_XBOX_ONE,
    GameInputString, GamepadInfo, GamepadState, Guid, IUNKNOWN, KIND_GAMEPAD, KIND_KEYBOARD, KeyState, KeyboardInfo, LABEL_UNKNOWN,
    READING, READING_NOT_FOUND, S_OK, STATUS_CONNECTED, STATUS_INPUT_ENABLED,
};
use crate::hub::{Out, Table, timestamp};
use crate::script::{Held, Now, Player, Script, Status, set_status, update_status};
use crate::title_thread;

/// What the script's devices report as their status.
const STATUS: u32 = STATUS_CONNECTED | STATUS_INPUT_ENABLED;

/// One of the script's devices, as `IGameInputDevice`.
#[repr(C)]
pub struct Device {
    table: &'static Table<{ DEVICE.slots() }>,
    kind: u32,
    info: DeviceInfo,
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
/// Held while the Core calls title callbacks, so unregistering waits for a call under way.
static CALLING: Mutex<()> = Mutex::new(());
static SEQUENCE: AtomicU64 = AtomicU64::new(0);
static REFS: AtomicU32 = AtomicU32::new(1);

thread_local! {
    /// Whether this thread is inside a title callback the Core called (unregistering there doesn't wait).
    static IN_CALLBACK: Cell<bool> = const { Cell::new(false) };
}

/// What the Core counts and is told while the script plays.
#[derive(Clone, Copy)]
pub struct Hooks {
    /// The title's frames shown so far, and its presents.
    pub counts: fn() -> (u64, u64),
    /// Called once per input given.
    pub on_input: fn(),
}

/// Makes the devices `script` uses and plays it on its own thread, on the clock that started at
/// `started`. `source` names the script for the log and the overlay. Once per process.
pub fn play(script: Script, source: String, started: Instant, hooks: Hooks) -> std::io::Result<()> {
    let (keys, pad) = script.uses();
    let made = DEVICES.get_or_init(|| {
        let _scope = owner_scope(Owner::CoreHeap);
        let mut d = Vec::new();
        if keys {
            d.push(&*Box::leak(Box::new(keyboard())));
        }
        if pad {
            d.push(&*Box::leak(Box::new(gamepad())));
        }
        d
    });
    for &device in made {
        push(device, &Held::default(), false);
    }
    let steps = script.steps.len();
    set_status(Status { source: source.clone(), steps, next: script.steps.first().map(|s| s.source.clone()), ..Status::default() });
    eprintln!("xsemu-core: input script {source}: {steps} steps, devices: {}", describe(keys, pad));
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
            if (device.kind == KIND_KEYBOARD && changed.0) || (device.kind == KIND_GAMEPAD && changed.1) {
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

/// A new reading of `device` holding `held`; with `call`, given to the reading callbacks that want it.
fn push(device: &'static Device, held: &Held, call: bool) {
    let reading: &'static Reading = {
        let _scope = owner_scope(Owner::CoreHeap);
        Box::leak(Box::new(Reading {
            table: &READING_TABLE,
            device,
            sequence: SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1,
            timestamp: timestamp(),
            keys: if device.kind == KIND_KEYBOARD { held.key_states() } else { Vec::new() },
            pad: if device.kind == KIND_GAMEPAD { held.gamepad() } else { GamepadState::default() },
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
    let _calling = CALLING.lock().unwrap_or_else(|e| e.into_inner());
    for r in wanted {
        if !registered(r.token) {
            continue;
        }
        callback(|| {
            // SAFETY: the title's GameInputReadingCallback.
            let f: unsafe extern "system" fn(u64, usize, *const Reading, bool) = unsafe { std::mem::transmute(r.callback) };
            // SAFETY: as above, with a reading that lives as long as the process.
            unsafe { f(r.token, r.context, reading, false) }
        });
    }
}

fn registered(token: u64) -> bool {
    REGISTRATIONS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|r| r.token == token)
}

/// Runs a title callback on this thread, readied for title code.
fn callback(f: impl FnOnce()) {
    title_thread();
    IN_CALLBACK.with(|c| c.set(true));
    f();
    IN_CALLBACK.with(|c| c.set(false));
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

/// The reading after (`later`) or before `reference` of `kind` on `device`.
pub(crate) fn step(reference: usize, kind: u32, device: usize, later: bool, out: Out) -> i32 {
    let readings = READINGS.lock().unwrap_or_else(|e| e.into_inner());
    let from = if is_reading(reference) {
        // SAFETY: one of the script's readings.
        unsafe { &*(reference as *const Reading) }.sequence
    } else if later {
        0
    } else {
        u64::MAX
    };
    let found = if later {
        readings.iter().find(|r| r.sequence > from && matching(r, kind, device))
    } else {
        readings.iter().rev().find(|r| r.sequence < from && matching(r, kind, device))
    };
    match found.copied() {
        Some(r) => hand_out(r, out),
        None => crate::hub::none(out, READING_NOT_FOUND),
    }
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
/// `enumeration` asks: now, on a thread of the Core's, or not at all.
#[allow(clippy::too_many_arguments)]
pub(crate) fn register_device(token: u64, device: usize, kind: u32, status: u32, enumeration: u32, context: usize, callback: usize) {
    let r = Registration { token, devices: true, device, kind, status, context, callback };
    REGISTRATIONS.lock().unwrap_or_else(|e| e.into_inner()).push(r);
    if callback == 0 {
        return;
    }
    match enumeration {
        ENUMERATION_BLOCKING => enumerate(r, false),
        ENUMERATION_ASYNC => {
            if let Err(e) = spawn("input.enumerate", Role::Other, move || enumerate(r, true)) {
                eprintln!("xsemu-core: input script: no thread to enumerate its devices ({e})");
            }
        }
        _ => {}
    }
}

/// Tells `r`'s callback about each of the script's devices it asks for, as connected.
fn enumerate(r: Registration, on_core_thread: bool) {
    let devices: Vec<&'static Device> = DEVICES
        .get()
        .into_iter()
        .flatten()
        .copied()
        .filter(|d| d.kind & r.kind != 0 && (r.device == 0 || r.device == *d as *const Device as usize) && STATUS & r.status != 0)
        .collect();
    let _calling = on_core_thread.then(|| CALLING.lock().unwrap_or_else(|e| e.into_inner()));
    for d in devices {
        if !registered(r.token) {
            return;
        }
        let call = || {
            // SAFETY: the title's GameInputDeviceCallback.
            let f: unsafe extern "system" fn(u64, usize, *const Device, u64, u32, u32) = unsafe { std::mem::transmute(r.callback) };
            // SAFETY: as above, with a device that lives as long as the process.
            unsafe { f(r.token, r.context, d, timestamp(), STATUS, 0) }
        };
        if on_core_thread { callback(call) } else { call() }
    }
}

/// Forgets the callbacks under `token`; unless called from inside one, waits for a call under way.
pub(crate) fn unregister(token: u64) {
    let had = {
        let mut regs = REGISTRATIONS.lock().unwrap_or_else(|e| e.into_inner());
        let before = regs.len();
        regs.retain(|r| r.token != token);
        regs.len() != before
    };
    if had && !IN_CALLBACK.with(Cell::get) {
        drop(CALLING.lock().unwrap_or_else(|e| e.into_inner()));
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
    Device { table: &DEVICE_TABLE, kind: KIND_KEYBOARD, info }
}

/// An Xbox controller (HID usage page 1, usage 5).
fn gamepad() -> Device {
    let mut info = info(KIND_GAMEPAD, FAMILY_XBOX_ONE, [1, 5], 0x045E, 0x0B12, "XSEmu scripted gamepad");
    info.gamepad_info = Box::leak(Box::new(GamepadInfo { labels: [LABEL_UNKNOWN; 14] })) as *const GamepadInfo as usize;
    Device { table: &DEVICE_TABLE, kind: KIND_GAMEPAD, info }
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
    if r.device.kind != KIND_GAMEPAD || out.is_null() {
        return false;
    }
    // SAFETY: the caller's gamepad state.
    unsafe { *out = r.pad };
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
    no_state as *const (), // GetUiNavigationState
]);
