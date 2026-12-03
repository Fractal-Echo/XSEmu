//! The Core's `IGameInput`, the object `GameInputCreate` hands a title: one per process, in the
//! console's slot order (`abi::GAME_INPUT`). With the PC's GameInput behind it, each method goes to
//! the PC's object, and what the PC's methods return (devices, readings, dispatchers) is the PC's
//! own, whose tables are the console's. The Core stands in front only where the console and the PC
//! differ:
//!
//! - A callback runs title code on one of GameInput's threads, so the Core's trampoline readies the
//!   thread for title code (its title TLS) before calling the title's function.
//! - The guide-button and keyboard-layout callbacks: where the PC's GameInput doesn't have them
//!   (`E_NOTIMPL`), the registration is the Core's, and it is never called.
//!
//! Without the PC's GameInput, every method answers as GameInput does with no device connected.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::CreateEventW;
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::abi::{
    CORE_TOKEN, DEVICE_NOT_FOUND, DISPATCHER, E_NOINTERFACE, E_NOTIMPL, E_POINTER, GAME_INPUT, Guid, IUNKNOWN, READING, READING_NOT_FOUND,
    S_OK,
};
use crate::{Mode, STATUS, describe, mode, scripted, title_thread};

pub(crate) type Out = *mut *mut c_void;

/// A table of slots, each an `extern "system"` function.
#[repr(transparent)]
pub struct Table<const N: usize>(pub(crate) [*const (); N]);

// SAFETY: the table only holds function addresses, never written after it is built.
unsafe impl<const N: usize> Sync for Table<N> {}

/// The Core's `IGameInput`.
#[repr(C)]
pub struct Hub {
    table: &'static Table<{ GAME_INPUT.slots() }>,
    /// The PC's `IGameInput`; 0 when the Core answers alone.
    host: usize,
    refs: AtomicU32,
}

impl Hub {
    /// A hub over the PC's `IGameInput` at `host` (0 for none). It lives as long as the process.
    pub fn new(host: usize) -> *const Hub {
        let _scope = owner_scope(Owner::CoreHeap);
        Box::into_raw(Box::new(Hub { table: &HUB_TABLE, host, refs: AtomicU32::new(1) }))
    }
}

static HUB: OnceLock<usize> = OnceLock::new();

/// The process's hub, made the first time a title asks for GameInput: over the PC's when the setting
/// asks for it and it can be created, else the Core's alone.
fn the_hub() -> *const Hub {
    *HUB.get_or_init(|| {
        let made = match mode() {
            Mode::Host => Some(crate::host::create()),
            Mode::Core => None,
        };
        let status = describe(mode(), made.as_ref().map(|r| r.as_ref().map(|_| ()).map_err(Clone::clone)).as_ref());
        eprintln!("xsemu-core: {status}");
        let _ = STATUS.set(status);
        Hub::new(made.and_then(Result::ok).unwrap_or(0)) as usize
    }) as *const Hub
}

/// Makes the process's hub now, before the process is confined: the PC's GameInput can't be made at
/// low integrity (`app.rs`), and a title's first `GameInputCreate` then loads nothing.
pub fn prepare() {
    the_hub();
}

/// `gameinput.dll!GameInputCreate` (ordinal 1): the process's `IGameInput`, with a reference for
/// the caller.
///
/// # Safety
/// `out` is null or points to where the interface pointer goes.
pub unsafe extern "system" fn game_input_create(out: *mut *const Hub) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    let hub = the_hub();
    // SAFETY: the hub lives as long as the process; `out` is the caller's.
    unsafe {
        (*hub).refs.fetch_add(1, Ordering::Relaxed);
        *out = hub;
    }
    S_OK
}

/// The hub `this` points at.
///
/// # Safety
/// `this` is a hub from [`Hub::new`].
unsafe fn hub<'a>(this: *const Hub) -> &'a Hub {
    // SAFETY: as the caller promises; hubs are never freed.
    unsafe { &*this }
}

/// The PC's object and its method `$method`, typed as `$f` (the object comes first).
macro_rules! host {
    ($hub:expr, $method:literal, $f:ty) => {{
        let h = $hub.host;
        // SAFETY: `h` is the PC's IGameInput, whose table has the console's slots (abi.rs).
        let f: $f = unsafe { std::mem::transmute::<usize, $f>(*(*(h as *const *const usize)).add(GAME_INPUT.slot($method))) };
        (h, f)
    }};
}

static HUB_TABLE: Table<{ GAME_INPUT.slots() }> = Table([
    query_interface as *const (),
    add_ref as *const (),
    release as *const (),
    get_current_timestamp as *const (),
    get_current_reading as *const (),
    get_next_reading as *const (),
    get_previous_reading as *const (),
    get_temporal_reading as *const (),
    register_reading_callback as *const (),
    register_device_callback as *const (),
    register_guide_button_callback as *const (),
    register_keyboard_layout_callback as *const (),
    stop_callback as *const (),
    unregister_callback as *const (),
    create_dispatcher as *const (),
    create_aggregate_device as *const (),
    find_device_from_id as *const (),
    find_device_from_object as *const (),
    find_device_from_platform_handle as *const (),
    find_device_from_platform_string as *const (),
    enable_oem_device_support as *const (),
    set_focus_policy as *const (),
]);

unsafe extern "system" fn query_interface(this: *const Hub, iid: *const Guid, out: Out) -> i32 {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's interface ID and out pointer.
    unsafe {
        if *iid == IUNKNOWN || *iid == GAME_INPUT.iid {
            hub(this).refs.fetch_add(1, Ordering::Relaxed);
            *out = this as *mut c_void;
            return S_OK;
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *const Hub) -> u32 {
    // SAFETY: a hub.
    unsafe { hub(this) }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

/// The hub lives as long as the process, as the console's does: its count never frees it.
unsafe extern "system" fn release(this: *const Hub) -> u32 {
    // SAFETY: a hub.
    let refs = &unsafe { hub(this) }.refs;
    let mut n = refs.load(Ordering::Relaxed);
    loop {
        let next = n.saturating_sub(1).max(1);
        match refs.compare_exchange_weak(n, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(now) => n = now,
        }
    }
}

/// Microseconds on the performance counter, the clock GameInput's timestamps count.
fn micros() -> u64 {
    let (mut now, mut freq) = (0i64, 0i64);
    // SAFETY: each writes one i64.
    unsafe {
        let _ = QueryPerformanceCounter(&mut now);
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    (now as u128 * 1_000_000 / freq.max(1) as u128) as u64
}

/// Now on GameInput's clock: the hub's, once there is one.
pub(crate) fn timestamp() -> u64 {
    match HUB.get() {
        // SAFETY: the process's hub.
        Some(&h) => unsafe { get_current_timestamp(h as *const Hub) },
        None => micros(),
    }
}

unsafe extern "system" fn get_current_timestamp(this: *const Hub) -> u64 {
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    if hub.host == 0 {
        return micros();
    }
    let (h, f) = host!(hub, "GetCurrentTimestamp", unsafe extern "system" fn(usize) -> u64);
    // SAFETY: the PC's method, with the caller's arguments.
    unsafe { f(h) }
}

/// No object: `out` (when given) is cleared and `error` returned.
pub(crate) fn none(out: Out, error: i32) -> i32 {
    if !out.is_null() {
        // SAFETY: the caller's out pointer.
        unsafe { *out = std::ptr::null_mut() };
    }
    error
}

unsafe extern "system" fn get_current_reading(this: *const Hub, kind: u32, device: usize, out: Out) -> i32 {
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    if scripted::answers(kind, device) {
        let Some(ours) = scripted::current(kind, device) else { return none(out, READING_NOT_FOUND) };
        if device == 0 && hub.host != 0 && !out.is_null() {
            let (h, f) = host!(hub, "GetCurrentReading", unsafe extern "system" fn(usize, u32, usize, Out) -> i32);
            let mut theirs = std::ptr::null_mut();
            // SAFETY: the PC's method; a reading it hands out is the PC's object, with the console's table.
            unsafe {
                if f(h, kind, 0, &mut theirs) >= 0 && !theirs.is_null() {
                    let table = *(theirs as *const *const usize);
                    let at: unsafe extern "system" fn(*mut c_void) -> u64 = std::mem::transmute(*table.add(READING.slot("GetTimestamp")));
                    if at(theirs) > ours.timestamp() {
                        *out = theirs;
                        return S_OK;
                    }
                    let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*table.add(2));
                    release(theirs);
                }
            }
        }
        return scripted::hand_out(ours, out);
    }
    if hub.host == 0 {
        return none(out, READING_NOT_FOUND);
    }
    let (h, f) = host!(hub, "GetCurrentReading", unsafe extern "system" fn(usize, u32, usize, Out) -> i32);
    // SAFETY: the PC's method, with the caller's arguments.
    unsafe { f(h, kind, device, out) }
}

unsafe extern "system" fn get_next_reading(this: *const Hub, reference: usize, kind: u32, device: usize, out: Out) -> i32 {
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    if scripted::is_reading(reference) || scripted::is_device(device) {
        return scripted::step(reference, kind, device, true, out);
    }
    if hub.host == 0 {
        return none(out, READING_NOT_FOUND);
    }
    let (h, f) = host!(hub, "GetNextReading", unsafe extern "system" fn(usize, usize, u32, usize, Out) -> i32);
    // SAFETY: the PC's method, with the caller's arguments.
    unsafe { f(h, reference, kind, device, out) }
}

unsafe extern "system" fn get_previous_reading(this: *const Hub, reference: usize, kind: u32, device: usize, out: Out) -> i32 {
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    if scripted::is_reading(reference) || scripted::is_device(device) {
        return scripted::step(reference, kind, device, false, out);
    }
    if hub.host == 0 {
        return none(out, READING_NOT_FOUND);
    }
    let (h, f) = host!(hub, "GetPreviousReading", unsafe extern "system" fn(usize, usize, u32, usize, Out) -> i32);
    // SAFETY: the PC's method, with the caller's arguments.
    unsafe { f(h, reference, kind, device, out) }
}

unsafe extern "system" fn get_temporal_reading(this: *const Hub, timestamp: u64, device: usize, out: Out) -> i32 {
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    if scripted::is_device(device) {
        return scripted::temporal(timestamp, device, out);
    }
    if hub.host == 0 {
        return none(out, READING_NOT_FOUND);
    }
    let (h, f) = host!(hub, "GetTemporalReading", unsafe extern "system" fn(usize, u64, usize, Out) -> i32);
    // SAFETY: the PC's method, with the caller's arguments.
    unsafe { f(h, timestamp, device, out) }
}

/// A title callback the PC's GameInput calls through a trampoline: the title's function and context.
#[repr(C)]
struct Registration {
    callback: usize,
    context: usize,
}

/// The registrations the PC's GameInput holds, by token, freed once unregistered, and the tokens
/// unregistered before their registration was recorded (a callback can run, and the title
/// unregister it, before \`RegisterReadingCallback\` returns).
static REGISTRATIONS: Mutex<Registrations> = Mutex::new(Registrations { held: Vec::new(), gone: Vec::new() });

struct Registrations {
    held: Vec<(u64, usize)>,
    gone: Vec<u64>,
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

/// A registration the Core answers itself: it is never called.
fn core_registration(token: *mut u64) -> i32 {
    if !token.is_null() {
        // SAFETY: the caller's token pointer.
        unsafe { *token = CORE_TOKEN | NEXT_TOKEN.fetch_add(1, Ordering::Relaxed) };
    }
    S_OK
}

/// Registers the title's `callback` with the PC's GameInput behind `trampoline`: `register` gets the
/// context and the function the PC's GameInput is to call. `E_NOTIMPL` from the PC (a callback the
/// console has and the PC doesn't) becomes the Core's registration when `core_if_missing`.
fn register_through(
    token: *mut u64,
    callback: usize,
    context: usize,
    trampoline: usize,
    core_if_missing: bool,
    register: impl FnOnce(usize, usize) -> i32,
) -> i32 {
    if callback == 0 {
        return register(context, 0);
    }
    let r = {
        let _scope = owner_scope(Owner::CoreHeap);
        Box::into_raw(Box::new(Registration { callback, context }))
    };
    let hr = register(r as usize, trampoline);
    if hr < 0 {
        // SAFETY: the PC's GameInput refused it, so nothing holds the registration.
        drop(unsafe { Box::from_raw(r) });
        return if hr == E_NOTIMPL && core_if_missing { core_registration(token) } else { hr };
    }
    // SAFETY: the caller's token pointer, which the PC's GameInput just wrote.
    let t = if token.is_null() { 0 } else { unsafe { *token } };
    let mut regs = REGISTRATIONS.lock().unwrap_or_else(|e| e.into_inner());
    match regs.gone.iter().position(|&g| g == t) {
        Some(n) => {
            regs.gone.swap_remove(n);
            // SAFETY: already unregistered, so nothing holds it any more.
            drop(unsafe { Box::from_raw(r) });
        }
        None => regs.held.push((t, r as usize)),
    }
    hr
}

/// Each trampoline readies the thread for title code, then calls the title's function with its
/// own context and the PC's arguments.
unsafe extern "system" fn on_reading(token: u64, r: *const Registration, reading: usize, overrun: bool) {
    title_thread();
    // SAFETY: a registration stays until it is unregistered, after which GameInput calls no more.
    let r = unsafe { &*r };
    // SAFETY: the title's GameInputReadingCallback.
    let f: unsafe extern "system" fn(u64, usize, usize, bool) = unsafe { std::mem::transmute(r.callback) };
    // SAFETY: as above.
    unsafe { f(token, r.context, reading, overrun) }
}

unsafe extern "system" fn on_device(token: u64, r: *const Registration, device: usize, timestamp: u64, current: u32, previous: u32) {
    title_thread();
    // SAFETY: a registration stays until it is unregistered.
    let r = unsafe { &*r };
    // SAFETY: the title's GameInputDeviceCallback.
    let f: unsafe extern "system" fn(u64, usize, usize, u64, u32, u32) = unsafe { std::mem::transmute(r.callback) };
    // SAFETY: as above.
    unsafe { f(token, r.context, device, timestamp, current, previous) }
}

unsafe extern "system" fn on_guide_button(token: u64, r: *const Registration, device: usize, timestamp: u64, pressed: bool) {
    title_thread();
    // SAFETY: a registration stays until it is unregistered.
    let r = unsafe { &*r };
    // SAFETY: the title's GameInputGuideButtonCallback.
    let f: unsafe extern "system" fn(u64, usize, usize, u64, bool) = unsafe { std::mem::transmute(r.callback) };
    // SAFETY: as above.
    unsafe { f(token, r.context, device, timestamp, pressed) }
}

unsafe extern "system" fn on_keyboard_layout(
    token: u64,
    r: *const Registration,
    device: usize,
    timestamp: u64,
    current: u32,
    previous: u32,
) {
    title_thread();
    // SAFETY: a registration stays until it is unregistered.
    let r = unsafe { &*r };
    // SAFETY: the title's GameInputKeyboardLayoutCallback.
    let f: unsafe extern "system" fn(u64, usize, usize, u64, u32, u32) = unsafe { std::mem::transmute(r.callback) };
    // SAFETY: as above.
    unsafe { f(token, r.context, device, timestamp, current, previous) }
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn register_reading_callback(
    this: *const Hub,
    device: usize,
    kind: u32,
    threshold: f32,
    context: usize,
    callback: usize,
    token: *mut u64,
) -> i32 {
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    let scripted = scripted::answers(kind, device);
    let hr = if hub.host == 0 || scripted::is_device(device) {
        core_registration(token)
    } else {
        let (h, f) =
            host!(hub, "RegisterReadingCallback", unsafe extern "system" fn(usize, usize, u32, f32, usize, usize, *mut u64) -> i32);
        // SAFETY: the PC's method, with the caller's arguments and the trampoline in front.
        let hr = register_through(token, callback, context, on_reading as *const () as usize, false, |c, t| unsafe {
            f(h, device, kind, threshold, c, t, token)
        });
        if hr < 0 && scripted { core_registration(token) } else { hr }
    };
    if scripted && hr >= 0 {
        scripted::register_reading(written(token), device, kind, context, callback);
    }
    hr
}

/// The token a registration wrote, 0 when the caller gave nowhere to write it.
fn written(token: *mut u64) -> u64 {
    // SAFETY: the caller's token pointer, just written.
    if token.is_null() { 0 } else { unsafe { *token } }
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn register_device_callback(
    this: *const Hub,
    device: usize,
    kind: u32,
    status_filter: u32,
    enumeration: u32,
    context: usize,
    callback: usize,
    token: *mut u64,
) -> i32 {
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    let scripted = scripted::answers(kind, device);
    let hr = if hub.host == 0 || scripted::is_device(device) {
        core_registration(token)
    } else {
        let (h, f) =
            host!(hub, "RegisterDeviceCallback", unsafe extern "system" fn(usize, usize, u32, u32, u32, usize, usize, *mut u64) -> i32);
        // SAFETY: the PC's method, with the caller's arguments and the trampoline in front.
        let hr = register_through(token, callback, context, on_device as *const () as usize, false, |c, t| unsafe {
            f(h, device, kind, status_filter, enumeration, c, t, token)
        });
        if hr < 0 && scripted { core_registration(token) } else { hr }
    };
    if scripted && hr >= 0 {
        scripted::register_device(written(token), device, kind, status_filter, enumeration, context, callback);
    }
    hr
}

unsafe extern "system" fn register_guide_button_callback(
    this: *const Hub,
    device: usize,
    context: usize,
    callback: usize,
    token: *mut u64,
) -> i32 {
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    if hub.host == 0 || scripted::is_device(device) {
        return core_registration(token);
    }
    let (h, f) = host!(hub, "RegisterGuideButtonCallback", unsafe extern "system" fn(usize, usize, usize, usize, *mut u64) -> i32);
    // SAFETY: the PC's method, with the caller's arguments and the trampoline in front.
    register_through(token, callback, context, on_guide_button as *const () as usize, true, |c, t| unsafe { f(h, device, c, t, token) })
}

unsafe extern "system" fn register_keyboard_layout_callback(
    this: *const Hub,
    device: usize,
    context: usize,
    callback: usize,
    token: *mut u64,
) -> i32 {
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    if hub.host == 0 || scripted::is_device(device) {
        return core_registration(token);
    }
    let (h, f) = host!(hub, "RegisterKeyboardLayoutCallback", unsafe extern "system" fn(usize, usize, usize, usize, *mut u64) -> i32);
    // SAFETY: the PC's method, with the caller's arguments and the trampoline in front.
    register_through(token, callback, context, on_keyboard_layout as *const () as usize, true, |c, t| unsafe { f(h, device, c, t, token) })
}

unsafe extern "system" fn stop_callback(this: *const Hub, token: u64) {
    scripted::unregister(token);
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    if hub.host == 0 || token & CORE_TOKEN != 0 {
        return;
    }
    let (h, f) = host!(hub, "StopCallback", unsafe extern "system" fn(usize, u64));
    // SAFETY: the PC's method, with the caller's arguments.
    unsafe { f(h, token) }
}

unsafe extern "system" fn unregister_callback(this: *const Hub, token: u64, timeout_us: u64) -> bool {
    scripted::unregister(token);
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    if hub.host == 0 || token & CORE_TOKEN != 0 {
        return true;
    }
    let (h, f) = host!(hub, "UnregisterCallback", unsafe extern "system" fn(usize, u64, u64) -> bool);
    // SAFETY: the PC's method, with the caller's arguments.
    let done = unsafe { f(h, token, timeout_us) };
    if done {
        let mut regs = REGISTRATIONS.lock().unwrap_or_else(|e| e.into_inner());
        match regs.held.iter().position(|&(t, _)| t == token) {
            Some(n) => {
                let (_, r) = regs.held.swap_remove(n);
                // SAFETY: unregistered and no call running, so nothing holds it any more.
                drop(unsafe { Box::from_raw(r as *mut Registration) });
            }
            None => regs.gone.push(token),
        }
    }
    done
}

unsafe extern "system" fn create_dispatcher(this: *const Hub, out: Out) -> i32 {
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    if out.is_null() {
        return E_POINTER;
    }
    if hub.host == 0 {
        // SAFETY: the caller's out pointer.
        unsafe { *out = &CORE_DISPATCHER as *const CoreDispatcher as *mut c_void };
        return S_OK;
    }
    let (h, f) = host!(hub, "CreateDispatcher", unsafe extern "system" fn(usize, Out) -> i32);
    // SAFETY: the PC's method, with the caller's arguments.
    unsafe { f(h, out) }
}

unsafe extern "system" fn create_aggregate_device(this: *const Hub, kind: u32, out: Out) -> i32 {
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    if hub.host == 0 {
        return none(out, E_NOTIMPL);
    }
    let (h, f) = host!(hub, "CreateAggregateDevice", unsafe extern "system" fn(usize, u32, Out) -> i32);
    // SAFETY: the PC's method, with the caller's arguments.
    unsafe { f(h, kind, out) }
}

/// The four `FindDevice*` methods: one argument, then the device.
fn find_device(this: *const Hub, method: usize, value: usize, out: Out) -> i32 {
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    if hub.host == 0 {
        return none(out, DEVICE_NOT_FOUND);
    }
    let h = hub.host;
    // SAFETY: the PC's IGameInput, whose table has the console's slots (abi.rs).
    let f: unsafe extern "system" fn(usize, usize, Out) -> i32 = unsafe { std::mem::transmute(*(*(h as *const *const usize)).add(method)) };
    // SAFETY: the PC's method, with the caller's arguments.
    unsafe { f(h, value, out) }
}

unsafe extern "system" fn find_device_from_id(this: *const Hub, id: usize, out: Out) -> i32 {
    if let Some(d) = scripted::by_id(id) {
        return scripted::hand_out(d, out);
    }
    find_device(this, GAME_INPUT.slot("FindDeviceFromId"), id, out)
}

unsafe extern "system" fn find_device_from_object(this: *const Hub, object: usize, out: Out) -> i32 {
    if scripted::is_device(object) {
        if out.is_null() {
            return E_POINTER;
        }
        // SAFETY: the caller's out pointer; the script's devices live as long as the process.
        unsafe { *out = object as *mut c_void };
        return S_OK;
    }
    find_device(this, GAME_INPUT.slot("FindDeviceFromObject"), object, out)
}

unsafe extern "system" fn find_device_from_platform_handle(this: *const Hub, handle: usize, out: Out) -> i32 {
    find_device(this, GAME_INPUT.slot("FindDeviceFromPlatformHandle"), handle, out)
}

unsafe extern "system" fn find_device_from_platform_string(this: *const Hub, name: usize, out: Out) -> i32 {
    find_device(this, GAME_INPUT.slot("FindDeviceFromPlatformString"), name, out)
}

unsafe extern "system" fn enable_oem_device_support(this: *const Hub, vendor: u16, product: u16, interface: u8, collection: u8) -> i32 {
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    if hub.host == 0 {
        return S_OK;
    }
    let (h, f) = host!(hub, "EnableOemDeviceSupport", unsafe extern "system" fn(usize, u16, u16, u8, u8) -> i32);
    // SAFETY: the PC's method, with the caller's arguments.
    unsafe { f(h, vendor, product, interface, collection) }
}

unsafe extern "system" fn set_focus_policy(this: *const Hub, policy: u32) {
    // SAFETY: a hub.
    let hub = unsafe { hub(this) };
    if hub.host == 0 {
        return;
    }
    let (h, f) = host!(hub, "SetFocusPolicy", unsafe extern "system" fn(usize, u32));
    // SAFETY: the PC's method, with the caller's arguments.
    unsafe { f(h, policy) }
}

/// The Core's `IGameInputDispatcher`, for the Core's GameInput: nothing to dispatch, ever.
#[repr(C)]
pub struct CoreDispatcher {
    table: &'static Table<{ DISPATCHER.slots() }>,
}

static CORE_DISPATCHER: CoreDispatcher = CoreDispatcher { table: &DISPATCHER_TABLE };

static DISPATCHER_TABLE: Table<{ DISPATCHER.slots() }> = Table([
    dispatcher_query as *const (),
    static_ref as *const (),
    static_ref as *const (),
    dispatch as *const (),
    open_wait_handle as *const (),
]);

unsafe extern "system" fn dispatcher_query(this: *const CoreDispatcher, iid: *const Guid, out: Out) -> i32 {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's interface ID and out pointer.
    unsafe {
        if *iid == IUNKNOWN || *iid == DISPATCHER.iid {
            *out = this as *mut c_void;
            return S_OK;
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

/// The Core's dispatcher is one static object: its count stays at 1.
unsafe extern "system" fn static_ref(_: *const c_void) -> u32 {
    1
}

unsafe extern "system" fn dispatch(_: *const CoreDispatcher, _quota_us: u64) -> bool {
    false
}

/// A handle that is never signalled: there is never work to dispatch.
unsafe extern "system" fn open_wait_handle(_: *const CoreDispatcher, out: *mut HANDLE) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a fresh unnamed manual-reset event, handed to the caller, who closes it.
    match unsafe { CreateEventW(None, true, false, None) } {
        Ok(event) => {
            // SAFETY: the caller's out pointer.
            unsafe { *out = event };
            S_OK
        }
        Err(e) => e.code().0,
    }
}

#[cfg(test)]
mod tests;
