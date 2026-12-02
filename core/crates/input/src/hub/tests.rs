//! The hub driven through its table, as a title drives it: alone (the Core's GameInput) and in front
//! of a stand-in for the PC's.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use super::*;
use crate::abi::{DEVICE_NOT_FOUND, READING_NOT_FOUND};

/// The function in slot `method` of the object at `object`, as a title reads it.
fn slot<F: Copy>(object: *const c_void, method: &str) -> F {
    assert_eq!(std::mem::size_of::<F>(), 8);
    // SAFETY: an object whose first field is its table, with the slot in it.
    let at = if method == "QueryInterface" { 0 } else { GAME_INPUT.slot(method) };
    // SAFETY: as above.
    unsafe { std::mem::transmute_copy(&*(*(object as *const *const usize)).add(at)) }
}

#[test]
fn alone_it_answers_as_gameinput_with_no_device() {
    let hub = Hub::new(0) as *const c_void;
    let now: unsafe extern "system" fn(*const c_void) -> u64 = slot(hub, "GetCurrentTimestamp");
    // SAFETY: the hub's own methods, called through its table.
    unsafe {
        let a = now(hub);
        assert!(now(hub) >= a && a > 0, "microseconds that never go back");

        let mut out = std::ptr::dangling_mut::<c_void>();
        let current: unsafe extern "system" fn(*const c_void, u32, usize, Out) -> i32 = slot(hub, "GetCurrentReading");
        assert_eq!((current(hub, 0x0004_0000, 0, &mut out), out), (READING_NOT_FOUND, std::ptr::null_mut()));
        let find: unsafe extern "system" fn(*const c_void, usize, Out) -> i32 = slot(hub, "FindDeviceFromId");
        let id = [7u8; 32];
        assert_eq!(find(hub, id.as_ptr() as usize, &mut out), DEVICE_NOT_FOUND);

        let (mut a, mut b) = (0u64, 0u64);
        let reading: unsafe extern "system" fn(*const c_void, usize, u32, f32, usize, usize, *mut u64) -> i32 =
            slot(hub, "RegisterReadingCallback");
        assert_eq!(reading(hub, 0, 0x0004_0000, 0.1, 0, never as *const () as usize, &mut a), S_OK);
        let guide: unsafe extern "system" fn(*const c_void, usize, usize, usize, *mut u64) -> i32 =
            slot(hub, "RegisterGuideButtonCallback");
        assert_eq!(guide(hub, 0, 0, never as *const () as usize, &mut b), S_OK);
        assert!(a & CORE_TOKEN != 0 && b & CORE_TOKEN != 0 && a != b, "the Core's own tokens: {a:x} {b:x}");
        let unregister: unsafe extern "system" fn(*const c_void, u64, u64) -> bool = slot(hub, "UnregisterCallback");
        assert!(unregister(hub, a, 0));

        let mut dispatcher = std::ptr::null_mut();
        let create: unsafe extern "system" fn(*const c_void, Out) -> i32 = slot(hub, "CreateDispatcher");
        assert_eq!(create(hub, &mut dispatcher), S_OK);
        let table = *(dispatcher as *const *const usize);
        let dispatch: unsafe extern "system" fn(*mut c_void, u64) -> bool = std::mem::transmute(*table.add(DISPATCHER.slot("Dispatch")));
        assert!(!dispatch(dispatcher, 1000), "nothing to dispatch");
        let open: unsafe extern "system" fn(*mut c_void, *mut HANDLE) -> i32 =
            std::mem::transmute(*table.add(DISPATCHER.slot("OpenWaitHandle")));
        let mut event = HANDLE::default();
        assert_eq!(open(dispatcher, &mut event), S_OK);
        assert_eq!(windows::Win32::System::Threading::WaitForSingleObject(event, 0), windows::Win32::Foundation::WAIT_TIMEOUT);
        let _ = windows::Win32::Foundation::CloseHandle(event);

        let query: unsafe extern "system" fn(*const c_void, *const Guid, Out) -> i32 = slot(hub, "QueryInterface");
        assert_eq!((query(hub, &GAME_INPUT.iid, &mut out), out as *const c_void), (S_OK, hub));
        assert_eq!(query(hub, &DISPATCHER.iid, &mut out), E_NOINTERFACE);
    }
}

unsafe extern "system" fn never(_: u64, _: usize, _: usize, _: bool) {
    panic!("the Core's GameInput never calls back");
}

/// A stand-in for the PC's `IGameInput`: a timestamp, a reading callback it calls from a thread of
/// its own, no guide button, and a count of what reached it.
#[repr(C)]
struct Pc {
    table: &'static Table<{ GAME_INPUT.slots() }>,
}

static PC_CALLS: AtomicUsize = AtomicUsize::new(0);
static PC: Pc = Pc { table: &PC_TABLE };
static PC_TABLE: Table<{ GAME_INPUT.slots() }> = {
    let mut t = [unused as *const (); GAME_INPUT.slots()];
    t[GAME_INPUT.slot("GetCurrentTimestamp")] = pc_timestamp as *const ();
    t[GAME_INPUT.slot("RegisterReadingCallback")] = pc_register_reading as *const ();
    t[GAME_INPUT.slot("RegisterGuideButtonCallback")] = pc_no_guide_button as *const ();
    t[GAME_INPUT.slot("StopCallback")] = pc_stop as *const ();
    t[GAME_INPUT.slot("UnregisterCallback")] = pc_unregister as *const ();
    Table(t)
};

unsafe extern "system" fn unused(_: *const c_void) -> i32 {
    panic!("a method the test doesn't call");
}

unsafe extern "system" fn pc_timestamp(_: *const Pc) -> u64 {
    0x1234
}

const PC_TOKEN: u64 = 7;

unsafe extern "system" fn pc_register_reading(
    _: *const Pc,
    _device: usize,
    kind: u32,
    threshold: f32,
    context: usize,
    callback: usize,
    token: *mut u64,
) -> i32 {
    assert_eq!((kind, threshold), (0x0004_0000, 0.25), "the title's arguments, the float included");
    // SAFETY: the caller's token pointer.
    unsafe { *token = PC_TOKEN };
    let callback: unsafe extern "system" fn(u64, usize, usize, bool) = unsafe { std::mem::transmute(callback) };
    // SAFETY: GameInput calls a reading callback from a thread of its own.
    std::thread::spawn(move || unsafe { callback(PC_TOKEN, context, 0xbeef, true) }).join().unwrap();
    S_OK
}

unsafe extern "system" fn pc_no_guide_button(_: *const Pc, _: usize, _: usize, _: usize, _: *mut u64) -> i32 {
    E_NOTIMPL
}

unsafe extern "system" fn pc_stop(_: *const Pc, _: u64) {
    PC_CALLS.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "system" fn pc_unregister(_: *const Pc, token: u64, _: u64) -> bool {
    PC_CALLS.fetch_add(1, Ordering::SeqCst);
    token == PC_TOKEN
}

static READIED: AtomicUsize = AtomicUsize::new(0);

fn ready_thread() {
    READIED.fetch_add(1, Ordering::SeqCst);
}

/// What the title's callback saw: token, context, reading, overrun, and how often a thread was readied.
type Seen = (u64, usize, usize, bool, usize);

static SENDER: Mutex<Option<mpsc::Sender<Seen>>> = Mutex::new(None);

unsafe extern "system" fn title_reading(token: u64, context: usize, reading: usize, overrun: bool) {
    let readied = READIED.load(Ordering::SeqCst);
    let tx = SENDER.lock().unwrap().clone().unwrap();
    tx.send((token, context, reading, overrun, readied)).unwrap();
}

#[test]
fn in_front_of_the_pcs_it_forwards_and_stands_in_where_they_differ() {
    crate::set_title_thread(ready_thread);
    let (tx, rx) = mpsc::channel();
    *SENDER.lock().unwrap() = Some(tx);
    let hub = Hub::new(&PC as *const Pc as usize) as *const c_void;
    // SAFETY: the hub's own methods, called through its table, in front of the stand-in.
    unsafe {
        let now: unsafe extern "system" fn(*const c_void) -> u64 = slot(hub, "GetCurrentTimestamp");
        assert_eq!(now(hub), 0x1234, "the PC's clock");

        let mut token = 0;
        let reading: unsafe extern "system" fn(*const c_void, usize, u32, f32, usize, usize, *mut u64) -> i32 =
            slot(hub, "RegisterReadingCallback");
        assert_eq!(reading(hub, 0, 0x0004_0000, 0.25, 0x5555, title_reading as *const () as usize, &mut token), S_OK);
        assert_eq!(token, PC_TOKEN, "the PC's token");
        let (t, context, r, overrun, readied) = rx.recv().unwrap();
        assert_eq!((t, context, r, overrun), (PC_TOKEN, 0x5555, 0xbeef, true), "the title's context, the PC's arguments");
        assert!(readied >= 1, "the thread was readied for title code first");

        let mut guide = 0;
        let register: unsafe extern "system" fn(*const c_void, usize, usize, usize, *mut u64) -> i32 =
            slot(hub, "RegisterGuideButtonCallback");
        assert_eq!(register(hub, 0, 0, title_reading as *const () as usize, &mut guide), S_OK, "the PC has none: the Core's registration");
        assert!(guide & CORE_TOKEN != 0);
        let before = PC_CALLS.load(Ordering::SeqCst);
        let stop: unsafe extern "system" fn(*const c_void, u64) = slot(hub, "StopCallback");
        let unregister: unsafe extern "system" fn(*const c_void, u64, u64) -> bool = slot(hub, "UnregisterCallback");
        stop(hub, guide);
        assert!(unregister(hub, guide, 0));
        assert_eq!(PC_CALLS.load(Ordering::SeqCst), before, "the Core's registrations never reach the PC's");
        assert!(unregister(hub, token, 0));
        assert_eq!(PC_CALLS.load(Ordering::SeqCst), before + 1);
        assert!(REGISTRATIONS.lock().unwrap().iter().all(|&(t, _)| t != PC_TOKEN), "freed once unregistered");
    }
}

#[test]
fn game_input_create_hands_out_one_hub_and_says_whose_it_is() {
    let (mut a, mut b) = (std::ptr::null(), std::ptr::null());
    // SAFETY: the export, as a title calls it.
    unsafe {
        assert_eq!(game_input_create(&mut a), S_OK);
        assert_eq!(game_input_create(&mut b), S_OK);
        assert_eq!(game_input_create(std::ptr::null_mut()), E_POINTER);
    }
    assert!(!a.is_null() && a == b, "one per process");
    let status = crate::status();
    assert!(
        status == "GameInput: the PC's" || status.starts_with("GameInput: the Core's, no devices (the PC's isn't available"),
        "{status}"
    );
}
