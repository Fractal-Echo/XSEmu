//! The classes driven through their tables, as a title drives them: every call below goes through
//! the function in the slot the console's layout names. Windows only (and Wine on vkd3d).

use std::ffi::c_void;
use std::time::Duration;

use super::abi::{Guid, IID_COMMAND_ALLOCATOR, IID_COMMAND_QUEUE, IID_FENCE, IID_GRAPHICS_COMMAND_LIST, IID_XBOX_DMA_COMMAND_LIST};
use super::com::{E_INVALIDARG, Hresult, S_OK, Unknown, iface_of};
use super::entry::tests::title_device;

/// The function in `raw`'s slot named `method`.
pub fn call<F: Copy>(raw: *mut c_void, method: &str) -> F {
    // SAFETY: `raw` is a live object of ours.
    let layout = unsafe { iface_of(raw) }.layout();
    let i = layout.slot(method).unwrap_or_else(|| panic!("{} has no {method}", layout.name));
    // SAFETY: an object's first field is its table; `F` is the method's shape.
    unsafe { std::mem::transmute_copy(&*(*raw.cast::<*const usize>()).add(i)) }
}

type Create3 = unsafe extern "system" fn(*mut c_void, *const c_void, *const Guid, *mut *mut c_void) -> Hresult;

fn take(hr: Hresult, out: *mut c_void) -> Unknown {
    assert_eq!(hr, S_OK);
    // SAFETY: the reference the creation call gave.
    unsafe { Unknown::from_raw(out) }.unwrap()
}

pub fn queue(d: &Unknown, kind: u32) -> Unknown {
    let desc: [u32; 4] = [kind, 0, 0, 0];
    let f: Create3 = call(d.as_raw(), "CreateCommandQueueX");
    let mut out = std::ptr::null_mut();
    // SAFETY: CreateCommandQueueX's shape with an X description.
    take(unsafe { f(d.as_raw(), desc.as_ptr().cast(), &IID_COMMAND_QUEUE, &mut out) }, out)
}

pub fn allocator(d: &Unknown, kind: u32) -> Unknown {
    let f: unsafe extern "system" fn(*mut c_void, u32, *const Guid, *mut *mut c_void) -> Hresult =
        call(d.as_raw(), "CreateCommandAllocator");
    let mut out = std::ptr::null_mut();
    // SAFETY: CreateCommandAllocator's shape.
    take(unsafe { f(d.as_raw(), kind, &IID_COMMAND_ALLOCATOR, &mut out) }, out)
}

/// A list of `kind` recording on `allocator`, made with `CreateCommandListX`.
pub fn list(d: &Unknown, kind: u32, allocator: &Unknown) -> Unknown {
    let f: unsafe extern "system" fn(*mut c_void, *const [u32; 4], *mut c_void, *mut c_void, *const Guid, *mut *mut c_void) -> Hresult =
        call(d.as_raw(), "CreateCommandListX");
    let iid = if kind == 16 { IID_XBOX_DMA_COMMAND_LIST } else { IID_GRAPHICS_COMMAND_LIST };
    let mut out = std::ptr::null_mut();
    // SAFETY: CreateCommandListX's shape.
    take(unsafe { f(d.as_raw(), &[kind, 0, 0, 0], allocator.as_raw(), std::ptr::null_mut(), &iid, &mut out) }, out)
}

pub fn fence(d: &Unknown) -> Unknown {
    let f: unsafe extern "system" fn(*mut c_void, u64, u32, *const Guid, *mut *mut c_void) -> Hresult = call(d.as_raw(), "CreateFence");
    let mut out = std::ptr::null_mut();
    // SAFETY: CreateFence's shape.
    take(unsafe { f(d.as_raw(), 0, 0, &IID_FENCE, &mut out) }, out)
}

pub fn completed(f: &Unknown) -> u64 {
    let g: unsafe extern "system" fn(*mut c_void) -> u64 = call(f.as_raw(), "GetCompletedValue");
    // SAFETY: GetCompletedValue's shape.
    unsafe { g(f.as_raw()) }
}

/// Blocks until `f` reaches `value` (a null event blocks, as on the PC).
pub fn wait_cpu(f: &Unknown, value: u64) {
    let s: unsafe extern "system" fn(*mut c_void, u64, *mut c_void) -> Hresult = call(f.as_raw(), "SetEventOnCompletion");
    // SAFETY: SetEventOnCompletion's shape.
    assert_eq!(unsafe { s(f.as_raw(), value, std::ptr::null_mut()) }, S_OK);
}

pub fn signal(q: &Unknown, f: &Unknown, value: u64) {
    let s: unsafe extern "system" fn(*mut c_void, *mut c_void, u64, u32) -> Hresult = call(q.as_raw(), "SignalX");
    // SAFETY: SignalX's shape.
    assert_eq!(unsafe { s(q.as_raw(), f.as_raw(), value, 0) }, S_OK);
}

pub fn execute(q: &Unknown, lists: &[&Unknown]) {
    let e: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void) = call(q.as_raw(), "ExecuteCommandLists");
    let raw: Vec<*mut c_void> = lists.iter().map(|l| l.as_raw()).collect();
    // SAFETY: ExecuteCommandLists's shape.
    unsafe { e(q.as_raw(), raw.len() as u32, raw.as_ptr()) };
}

pub fn close(l: &Unknown) -> Hresult {
    let c: unsafe extern "system" fn(*mut c_void) -> Hresult = call(l.as_raw(), "Close");
    // SAFETY: Close's shape.
    unsafe { c(l.as_raw()) }
}

fn reset(l: &Unknown, a: &Unknown) -> Hresult {
    let r: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> Hresult = call(l.as_raw(), "Reset");
    // SAFETY: Reset's shape.
    unsafe { r(l.as_raw(), a.as_raw(), std::ptr::null_mut()) }
}

fn simple(o: &Unknown, method: &str) -> Hresult {
    let f: unsafe extern "system" fn(*mut c_void) -> Hresult = call(o.as_raw(), method);
    // SAFETY: a method that takes only the object.
    unsafe { f(o.as_raw()) }
}

#[test]
fn queue_fences_move_only_when_the_host_gets_there() {
    let Some(d) = title_device() else { return };
    let q = queue(&d, 0);
    let (gate, done) = (fence(&d), fence(&d));
    let w: unsafe extern "system" fn(*mut c_void, *mut c_void, u64) -> Hresult = call(q.as_raw(), "Wait");
    // SAFETY: Wait's shape.
    assert_eq!(unsafe { w(q.as_raw(), gate.as_raw(), 1) }, S_OK);
    signal(&q, &done, 1);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(completed(&done), 0, "the queue waits on the gate");
    let cpu: unsafe extern "system" fn(*mut c_void, u64) -> Hresult = call(gate.as_raw(), "Signal");
    // SAFETY: Fence::Signal's shape.
    assert_eq!(unsafe { cpu(gate.as_raw(), 1) }, S_OK);
    wait_cpu(&done, 1);
    assert_eq!(completed(&done), 1);
}

#[test]
fn lists_record_and_run_on_every_queue_type() {
    let Some(d) = title_device() else { return };
    for kind in [0u32, 2, 16] {
        let (q, a, f) = (queue(&d, kind), allocator(&d, kind), fence(&d));
        let l = list(&d, kind, &a);
        let get_type: unsafe extern "system" fn(*mut c_void) -> u32 = call(l.as_raw(), "GetType");
        // SAFETY: GetType's shape.
        assert_eq!(unsafe { get_type(l.as_raw()) }, kind);
        let begin: unsafe extern "system" fn(*mut c_void, u32, *const c_void, u32) = call(l.as_raw(), "BeginEvent");
        let end: unsafe extern "system" fn(*mut c_void) = call(l.as_raw(), "EndEvent");
        for frame in 1..=3u64 {
            // SAFETY: the PIX calls' shapes with a 4-byte payload.
            unsafe {
                begin(l.as_raw(), 1, c"abc".as_ptr().cast(), 4);
                end(l.as_raw());
            }
            assert_eq!(close(&l), S_OK);
            execute(&q, &[&l]);
            signal(&q, &f, frame);
            wait_cpu(&f, frame);
            assert_eq!(simple(&a, "Reset"), S_OK);
            assert_eq!(reset(&l, &a), S_OK);
        }
        assert_eq!(close(&l), S_OK);
        let mut desc = [9u32; 4];
        let g: unsafe extern "system" fn(*mut c_void, *mut [u32; 4]) = call(q.as_raw(), "GetDesc");
        // SAFETY: GetDesc's out-pointer shape.
        unsafe { g(q.as_raw(), &mut desc) };
        assert_eq!(desc[0], kind);
    }
}

#[test]
fn a_list_of_another_type_is_refused() {
    let Some(d) = title_device() else { return };
    let (direct, dma) = (allocator(&d, 0), allocator(&d, 16));
    let l = list(&d, 0, &direct);
    assert_eq!(close(&l), S_OK);
    assert_eq!(reset(&l, &dma), E_INVALIDARG);
}

#[test]
fn an_open_list_holds_the_queue_until_it_closes() {
    let Some(d) = title_device() else { return };
    let (q, a, f) = (queue(&d, 0), allocator(&d, 0), fence(&d));
    let l = list(&d, 0, &a);
    execute(&q, &[&l]);
    signal(&q, &f, 1);
    simple(&l, "KickoffX");
    let kick: unsafe extern "system" fn(*mut c_void) = call(q.as_raw(), "KickoffX");
    // SAFETY: the queue's KickoffX shape.
    unsafe { kick(q.as_raw()) };
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(completed(&f), 0, "work after an open list waits for it to close");
    assert_eq!(close(&l), S_OK);
    wait_cpu(&f, 1);
}

#[test]
fn a_list_dropped_while_recording_is_reused_closed() {
    let Some(d) = title_device() else { return };
    let a = allocator(&d, 2);
    let f: unsafe extern "system" fn(*mut c_void, *const [u32; 4], *mut c_void, *mut c_void, *const Guid, *mut *mut c_void) -> Hresult =
        call(d.as_raw(), "CreateCommandListX");
    // SAFETY: CreateCommandListX's shape with no out pointer: a validation call, its list dropped open.
    assert_eq!(
        unsafe { f(d.as_raw(), &[2, 0, 0, 0], a.as_raw(), std::ptr::null_mut(), &IID_GRAPHICS_COMMAND_LIST, std::ptr::null_mut()) },
        1
    );
    drop(list(&d, 2, &a));
    for _ in 0..2 {
        let l = list(&d, 2, &a);
        assert_eq!(close(&l), S_OK, "a pooled list resets and records again");
        assert_eq!(reset(&l, &a), S_OK);
        assert_eq!(close(&l), S_OK);
    }
}

#[test]
fn a_queue_goes_away_with_an_open_list_still_streaming_to_it() {
    let Some(d) = title_device() else { return };
    let (q, a) = (queue(&d, 0), allocator(&d, 0));
    let l = list(&d, 0, &a);
    execute(&q, &[&l]);
    let (tx, rx) = std::sync::mpsc::channel();
    let (q, l) = (std::mem::ManuallyDrop::new(q), std::mem::ManuallyDrop::new(l));
    let (q, l) = (q.as_raw() as usize, l.as_raw() as usize);
    std::thread::spawn(move || {
        // SAFETY: the references this test holds, released in the title's order: the list, then the queue.
        unsafe {
            drop(Unknown::from_raw(l as *mut c_void));
            drop(Unknown::from_raw(q as *mut c_void));
        }
        let _ = tx.send(());
    });
    assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), "the queue's teardown finished");
}

#[test]
fn the_graphics_list_sends_every_packet_method_to_its_table() {
    let Some(d) = title_device() else { return };
    let a = allocator(&d, 0);
    let l = list(&d, 0, &a);
    let raw = l.as_raw().cast::<u8>();
    // SAFETY: the list object's fields, read as the title's inlined code reads them.
    unsafe {
        assert_eq!(*raw.add(0x10).cast::<u32>(), 0, "m_Type");
        for limit in [0x20, 0x28, 0x30, 0x38] {
            assert_eq!(*raw.add(limit).cast::<u64>(), 0, "put buffer limit at +{limit:#x}");
        }
    }
    assert_eq!(close(&l), S_OK);
}
