//! With the PC's GameInput behind the hub, a title walking readings one by one with no device named
//! sees the script's and the PC's in timestamp order, from either source. A stand-in for the PC's
//! GameInput with two keyboard readings, one older and one newer than the script's. A process of
//! its own, since the script's devices are the process's.
#![cfg(windows)]

use std::ffi::c_void;

use xsemu_input::abi::{E_NOTIMPL, GAME_INPUT, KIND_KEYBOARD, READING, READING_NOT_FOUND, S_OK};
use xsemu_input::hub::Hub;
use xsemu_input::script::parse;
use xsemu_input::scripted::{install, is_reading};

type Out = *mut *mut c_void;

/// A table of slots.
#[repr(transparent)]
struct Table<const N: usize>([*const (); N]);

// SAFETY: function addresses, never written.
unsafe impl<const N: usize> Sync for Table<N> {}

#[repr(C)]
struct Object {
    table: &'static Table<25>,
}

/// The PC's two readings: long before the script's, and long after.
static OLD: Object = Object { table: &READING_TABLE };
static NEW: Object = Object { table: &NEW_TABLE };

unsafe extern "system" fn not_implemented() -> i32 {
    E_NOTIMPL
}

unsafe extern "system" fn count(_: *const Object) -> u32 {
    1
}

unsafe extern "system" fn old_at(_: *const Object) -> u64 {
    1
}

unsafe extern "system" fn new_at(_: *const Object) -> u64 {
    u64::MAX / 2
}

const fn reading_table(at: *const ()) -> Table<25> {
    let mut t = [not_implemented as *const (); 25];
    t[1] = count as *const ();
    t[2] = count as *const ();
    t[READING.slot("GetTimestamp")] = at;
    Table(t)
}

static READING_TABLE: Table<25> = reading_table(old_at as *const ());
static NEW_TABLE: Table<25> = reading_table(new_at as *const ());

fn old() -> usize {
    &OLD as *const Object as usize
}

fn new() -> usize {
    &NEW as *const Object as usize
}

unsafe extern "system" fn pc_current(_: *const Object, kind: u32, device: usize, out: Out) -> i32 {
    if kind & KIND_KEYBOARD == 0 || device != 0 {
        return READING_NOT_FOUND;
    }
    // SAFETY: the caller's out pointer.
    unsafe { *out = new() as *mut c_void };
    S_OK
}

unsafe extern "system" fn pc_next(_: *const Object, reference: usize, _: u32, _: usize, out: Out) -> i32 {
    if reference != old() {
        return READING_NOT_FOUND;
    }
    // SAFETY: the caller's out pointer.
    unsafe { *out = new() as *mut c_void };
    S_OK
}

unsafe extern "system" fn pc_previous(_: *const Object, reference: usize, _: u32, _: usize, out: Out) -> i32 {
    if reference != new() {
        return READING_NOT_FOUND;
    }
    // SAFETY: the caller's out pointer.
    unsafe { *out = old() as *mut c_void };
    S_OK
}

const fn pc_table() -> Table<22> {
    let mut t = [not_implemented as *const (); 22];
    t[1] = count as *const ();
    t[2] = count as *const ();
    t[GAME_INPUT.slot("GetCurrentReading")] = pc_current as *const ();
    t[GAME_INPUT.slot("GetNextReading")] = pc_next as *const ();
    t[GAME_INPUT.slot("GetPreviousReading")] = pc_previous as *const ();
    Table(t)
}

#[repr(C)]
struct Pc {
    table: &'static Table<22>,
}

static PC_TABLE: Table<22> = pc_table();
static PC: Pc = Pc { table: &PC_TABLE };

/// The function in slot `at` of the object at `object`.
fn slot<F: Copy>(object: *const c_void, at: usize) -> F {
    assert_eq!(size_of::<F>(), 8);
    // SAFETY: an object whose first field is its table, with the slot in it.
    unsafe { std::mem::transmute_copy(&*(*(object as *const *const usize)).add(at)) }
}

#[test]
fn readings_of_both_come_in_timestamp_order() {
    install(&parse("1s key F").unwrap());
    let hub = Hub::new(&PC as *const Pc as usize) as *const c_void;
    let current: unsafe extern "system" fn(*const c_void, u32, usize, Out) -> i32 = slot(hub, GAME_INPUT.slot("GetCurrentReading"));
    let next: unsafe extern "system" fn(*const c_void, usize, u32, usize, Out) -> i32 = slot(hub, GAME_INPUT.slot("GetNextReading"));
    let previous: unsafe extern "system" fn(*const c_void, usize, u32, usize, Out) -> i32 =
        slot(hub, GAME_INPUT.slot("GetPreviousReading"));
    // SAFETY: the hub's methods, in front of the stand-in, as a title calls them.
    unsafe {
        let mut r = std::ptr::null_mut();
        assert_eq!(current(hub, KIND_KEYBOARD, 0, &mut r), S_OK);
        assert_eq!(r as usize, new(), "the newest of both: the PC's later reading");

        assert_eq!(next(hub, old(), KIND_KEYBOARD, 0, &mut r), S_OK);
        assert!(is_reading(r as usize), "after the PC's old reading comes the script's, not the PC's next");
        let script = r as usize;
        assert_eq!(next(hub, script, KIND_KEYBOARD, 0, &mut r), S_OK);
        assert_eq!(r as usize, new(), "after the script's comes the PC's newer one, found by walking back");
        assert_eq!(next(hub, new(), KIND_KEYBOARD, 0, &mut r), READING_NOT_FOUND);

        assert_eq!(previous(hub, new(), KIND_KEYBOARD, 0, &mut r), S_OK);
        assert_eq!(r as usize, script, "before the PC's newer reading, the script's");
        assert_eq!(previous(hub, script, KIND_KEYBOARD, 0, &mut r), S_OK);
        assert_eq!(r as usize, old(), "before the script's, the PC's older one");
        assert_eq!(previous(hub, old(), KIND_KEYBOARD, 0, &mut r), READING_NOT_FOUND);
    }
}
