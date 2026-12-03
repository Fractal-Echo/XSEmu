//! A script's gamepad and keyboard driven through the hub's table, as a title drives GameInput: device
//! arrival, then readings with timestamps, polled and called back. A process of its own, since the
//! script's devices are the process's.
#![cfg(windows)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use xsemu_input::abi::{
    CORE_TOKEN, DEVICE, DeviceInfo, ENUMERATION_BLOCKING, FAMILY_XBOX_ONE, GAME_INPUT, GamepadState, KIND_GAMEPAD, KIND_KEYBOARD,
    KIND_UI_NAVIGATION, KeyState, READING, S_OK, STATUS_CONNECTED, STATUS_INPUT_ENABLED, buttons,
};
use xsemu_input::hub::Hub;
use xsemu_input::script::parse;
use xsemu_input::script::status;
use xsemu_input::scripted::{Hooks, is_device, is_reading, play};

type Out = *mut *mut c_void;

/// The function in slot `at` of the object at `object`.
fn slot<F: Copy>(object: *const c_void, at: usize) -> F {
    assert_eq!(size_of::<F>(), 8);
    // SAFETY: an object whose first field is its table, with the slot in it.
    unsafe { std::mem::transmute_copy(&*(*(object as *const *const usize)).add(at)) }
}

static PAD: AtomicUsize = AtomicUsize::new(0);
static KEYBOARD: AtomicUsize = AtomicUsize::new(0);
static PAD_READINGS: AtomicUsize = AtomicUsize::new(0);
static KEY_READINGS: AtomicUsize = AtomicUsize::new(0);
static INPUTS: AtomicU64 = AtomicU64::new(0);
/// What a callback found wrong: asserting there would abort the process instead of failing the test.
static WRONG: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn on_device(_: u64, context: usize, device: *const c_void, _: u64, current: u32, previous: u32) {
    if (current, previous) != (STATUS_CONNECTED | STATUS_INPUT_ENABLED, 0) {
        WRONG.fetch_add(1, Ordering::SeqCst);
    }
    let seen = if context == 1 { &PAD } else { &KEYBOARD };
    seen.store(device as usize, Ordering::SeqCst);
}

unsafe extern "system" fn on_reading(_: u64, context: usize, reading: *const c_void, overrun: bool) {
    if overrun || !is_reading(reading as usize) {
        WRONG.fetch_add(1, Ordering::SeqCst);
    }
    let count = if context == 1 { &PAD_READINGS } else { &KEY_READINGS };
    count.fetch_add(1, Ordering::SeqCst);
}

fn counts() -> (u64, u64) {
    (0, 0)
}

fn on_input() {
    INPUTS.fetch_add(1, Ordering::SeqCst);
}

fn pad(reading: *const c_void) -> GamepadState {
    let get: unsafe extern "system" fn(*const c_void, *mut GamepadState) -> bool = slot(reading, READING.slot("GetGamepadState"));
    let mut state = GamepadState::default();
    // SAFETY: a reading's own method.
    assert!(unsafe { get(reading, &mut state) }, "a gamepad reading has a gamepad state");
    state
}

fn keys(reading: *const c_void) -> Vec<KeyState> {
    let count: unsafe extern "system" fn(*const c_void) -> u32 = slot(reading, READING.slot("GetKeyCount"));
    let state: unsafe extern "system" fn(*const c_void, u32, *mut KeyState) -> u32 = slot(reading, READING.slot("GetKeyState"));
    // SAFETY: a reading's own methods.
    unsafe {
        let mut out = vec![KeyState::default(); count(reading) as usize + 1];
        let n = state(reading, out.len() as u32, out.as_mut_ptr());
        out.truncate(n as usize);
        out
    }
}

#[test]
fn a_script_presses_its_gamepad_and_keyboard_as_devices_deliver_readings() {
    let hub = Hub::new(0) as *const c_void;
    let script = parse("1s pad A hold 0.2\n+0.1s pad left_stick 0.5 -1 hold 0.2\n+0.1s key F hold 0.2\n").unwrap();
    xsemu_input::scripted::install(&script);

    let current: unsafe extern "system" fn(*const c_void, u32, usize, Out) -> i32 = slot(hub, GAME_INPUT.slot("GetCurrentReading"));
    let previous: unsafe extern "system" fn(*const c_void, usize, u32, usize, Out) -> i32 =
        slot(hub, GAME_INPUT.slot("GetPreviousReading"));
    let devices: unsafe extern "system" fn(*const c_void, usize, u32, u32, u32, usize, usize, *mut u64) -> i32 =
        slot(hub, GAME_INPUT.slot("RegisterDeviceCallback"));
    let readings: unsafe extern "system" fn(*const c_void, usize, u32, f32, usize, usize, *mut u64) -> i32 =
        slot(hub, GAME_INPUT.slot("RegisterReadingCallback"));
    let unregister: unsafe extern "system" fn(*const c_void, u64, u64) -> bool = slot(hub, GAME_INPUT.slot("UnregisterCallback"));
    let find: unsafe extern "system" fn(*const c_void, usize, Out) -> i32 = slot(hub, GAME_INPUT.slot("FindDeviceFromId"));
    // SAFETY: the hub's and the script's objects' own methods, called through their tables.
    unsafe {
        let mut tokens = [0u64; 4];
        let on_device = on_device as *const () as usize;
        assert_eq!(devices(hub, 0, KIND_GAMEPAD, STATUS_CONNECTED, ENUMERATION_BLOCKING, 1, on_device, &mut tokens[0]), S_OK);
        assert_eq!(devices(hub, 0, KIND_KEYBOARD, STATUS_CONNECTED, ENUMERATION_BLOCKING, 2, on_device, &mut tokens[1]), S_OK);
        let (gamepad, keyboard) = (PAD.load(Ordering::SeqCst) as *const c_void, KEYBOARD.load(Ordering::SeqCst) as *const c_void);
        assert!(is_device(gamepad as usize) && is_device(keyboard as usize) && gamepad != keyboard, "each found before the call returns");
        let on_reading = on_reading as *const () as usize;
        assert_eq!(readings(hub, 0, KIND_GAMEPAD, 0.0, 1, on_reading, &mut tokens[2]), S_OK);
        assert_eq!(readings(hub, keyboard as usize, KIND_KEYBOARD, 0.0, 2, on_reading, &mut tokens[3]), S_OK);

        let mut r = std::ptr::null_mut();
        assert_eq!(current(hub, KIND_GAMEPAD, 0, &mut r), S_OK);
        assert_eq!(pad(r), GamepadState::default(), "the pad's first reading is at rest");
        play(script, "test".into(), Instant::now(), Hooks { counts, on_input }).unwrap();
        assert!(status().is_some_and(|s| s.steps == 3 && s.source == "test"));

        let until = Instant::now() + Duration::from_secs(5);
        let (mut saw_a, mut saw_stick, mut saw_f) = (false, false, false);
        let mut last = 0;
        while !status().is_some_and(|s| s.done) {
            assert!(Instant::now() < until, "the script finishes");
            assert_eq!(current(hub, KIND_GAMEPAD, 0, &mut r), S_OK);
            let at: unsafe extern "system" fn(*const c_void) -> u64 = slot(r, READING.slot("GetTimestamp"));
            assert!(at(r) >= last, "timestamps never go back");
            last = at(r);
            let p = pad(r);
            saw_a |= p.buttons == buttons::A;
            saw_stick |= (p.left_thumbstick_x, p.left_thumbstick_y) == (0.5, -1.0);
            assert_eq!(current(hub, KIND_KEYBOARD, keyboard as usize, &mut r), S_OK);
            saw_f |= keys(r).iter().any(|k| (k.virtual_key, k.scan_code, k.code_point) == (b'F', 0x21, 'f' as u32));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_a && saw_stick && saw_f, "each press held long enough to be read: {saw_a} {saw_stick} {saw_f}");
        assert_eq!(current(hub, KIND_GAMEPAD, gamepad as usize, &mut r), S_OK);
        assert_eq!(pad(r), GamepadState::default(), "released at the end");
        let mut before = std::ptr::null_mut();
        assert_eq!(previous(hub, r as usize, KIND_GAMEPAD, 0, &mut before), S_OK);
        assert_eq!((pad(before).left_thumbstick_x, pad(before).left_thumbstick_y), (0.5, -1.0));

        assert_eq!(PAD_READINGS.load(Ordering::SeqCst), 4, "A down, A up, stick out, stick back");
        assert_eq!(KEY_READINGS.load(Ordering::SeqCst), 2);
        assert_eq!(INPUTS.load(Ordering::SeqCst), 6);
        assert_eq!(WRONG.load(Ordering::SeqCst), 0, "every callback had what GameInput gives");
        let ui: unsafe extern "system" fn(*const c_void, *mut u32) -> bool = slot(before, READING.slot("GetUiNavigationState"));
        let mut nav = 0u32;
        assert!(ui(before, &mut nav), "the pad gives UI navigation too");
        assert_eq!(
            nav,
            xsemu_input::abi::ui::RIGHT | xsemu_input::abi::ui::DOWN,
            "the stick at (0.5, -1): half way right counts, and down"
        );

        let mut owner = std::ptr::null_mut();
        let get_device: unsafe extern "system" fn(*const c_void, Out) = slot(r, READING.slot("GetDevice"));
        get_device(r, &mut owner);
        assert_eq!(owner as *const c_void, gamepad);
        let info: unsafe extern "system" fn(*const c_void) -> *const DeviceInfo = slot(gamepad, DEVICE.slot("GetDeviceInfo"));
        let info = &*info(gamepad);
        assert_eq!(
            (info.info_size, info.supported_input, info.device_family, info.vendor_id),
            (320, KIND_GAMEPAD | KIND_UI_NAVIGATION, FAMILY_XBOX_ONE, 0x045E)
        );
        assert!(info.gamepad_info != 0 && info.keyboard_info == 0 && info.display_name != 0);
        let mut found = std::ptr::null_mut();
        assert_eq!(find(hub, info.device_id.as_ptr() as usize, &mut found), S_OK);
        assert_eq!(found as *const c_void, gamepad);

        for t in tokens {
            assert!(t & CORE_TOKEN != 0 && unregister(hub, t, 0));
        }
    }
}
