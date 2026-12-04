//! With a dispatcher made, the script's callbacks wait for the title's `Dispatch`, as GameInput's
//! do: none runs on the Core's thread, and the dispatcher's wait handle is set while some wait. A
//! process of its own, since the script's devices are the process's.
#![cfg(windows)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{GetCurrentThreadId, WaitForSingleObject};
use xsemu_input::abi::{DISPATCHER, GAME_INPUT, KIND_GAMEPAD, S_OK};
use xsemu_input::hub::Hub;
use xsemu_input::script::{parse, status};
use xsemu_input::scripted::{Hooks, install, play};

type Out = *mut *mut c_void;

/// The function in slot `at` of the object at `object`.
fn slot<F: Copy>(object: *const c_void, at: usize) -> F {
    assert_eq!(size_of::<F>(), 8);
    // SAFETY: an object whose first field is its table, with the slot in it.
    unsafe { std::mem::transmute_copy(&*(*(object as *const *const usize)).add(at)) }
}

static CALLED: AtomicUsize = AtomicUsize::new(0);
/// The thread the callbacks ran on.
static THREAD: AtomicU64 = AtomicU64::new(0);

unsafe extern "system" fn on_reading(_: u64, _: usize, _: *const c_void, _: bool) {
    CALLED.fetch_add(1, Ordering::SeqCst);
    // SAFETY: no arguments.
    THREAD.store(u64::from(unsafe { GetCurrentThreadId() }), Ordering::SeqCst);
}

fn counts() -> (u64, u64) {
    (0, 0)
}

fn on_input() {}

#[test]
fn with_a_dispatcher_the_scripts_callbacks_run_in_dispatch() {
    let hub = Hub::new(0) as *const c_void;
    let script = parse("0.5s pad A hold 0.2\n").unwrap();
    install(&script);
    let create: unsafe extern "system" fn(*const c_void, Out) -> i32 = slot(hub, GAME_INPUT.slot("CreateDispatcher"));
    let readings: unsafe extern "system" fn(*const c_void, usize, u32, f32, usize, usize, *mut u64) -> i32 =
        slot(hub, GAME_INPUT.slot("RegisterReadingCallback"));
    // SAFETY: the hub's and its dispatcher's own methods, called through their tables.
    unsafe {
        let mut dispatcher = std::ptr::null_mut();
        assert_eq!(create(hub, &mut dispatcher), S_OK);
        let dispatch: unsafe extern "system" fn(*mut c_void, u64) -> bool = slot(dispatcher, DISPATCHER.slot("Dispatch"));
        let open: unsafe extern "system" fn(*mut c_void, *mut HANDLE) -> i32 = slot(dispatcher, DISPATCHER.slot("OpenWaitHandle"));
        let mut event = HANDLE::default();
        assert_eq!(open(dispatcher, &mut event), S_OK);
        assert_eq!(WaitForSingleObject(event, 0), WAIT_TIMEOUT, "nothing waits yet");
        let mut token = 0;
        assert_eq!(readings(hub, 0, KIND_GAMEPAD, 0.0, 0, on_reading as *const () as usize, &mut token), S_OK);

        play(script, "dispatch".into(), Instant::now(), Hooks { counts, on_input }).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while !status().is_some_and(|s| s.done) {
            assert!(Instant::now() < until, "the script finishes");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(CALLED.load(Ordering::SeqCst), 0, "no callback ran outside Dispatch");
        assert_eq!(WaitForSingleObject(event, 0), WAIT_OBJECT_0, "the wait handle says callbacks wait");
        assert!(!dispatch(dispatcher, 0), "all of them run, none left");
        assert_eq!(CALLED.load(Ordering::SeqCst), 2, "the press and the release");
        assert_eq!(THREAD.load(Ordering::SeqCst), u64::from(GetCurrentThreadId()), "on the thread that dispatched");
        assert_eq!(WaitForSingleObject(event, 0), WAIT_TIMEOUT, "nothing left to wait for");
        let _ = CloseHandle(event);
    }
}
