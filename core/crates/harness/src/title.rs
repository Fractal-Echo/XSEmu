//! A synthetic title: a thread that drives the console's d3d12 (`d3d12_xs`) the way a title does,
//! through the entry point and IIDs the Core exports and the methods in each object's table, and
//! nothing else of the Core's. Each frame it waits for its origin, clears its display resource,
//! copies a sprite into it from an upload buffer, moves it to the present state and presents it,
//! at the frame rate it sets with `SetFrameIntervalX`. It stands in for a title until titles run.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use xsemu_gpu::xs::abi::{self, Guid, Layout};
use xsemu_settings::{Key, Store};
use xsemu_telemetry::thread::{Role, spawn};

type Hresult = i32;
type Obj = *mut c_void;

pub const WIDTH: u32 = 1920;
pub const HEIGHT: u32 = 1080;
const SPRITE: u32 = 128;
const BUFFERS: usize = 2;
const PRESENT: u32 = 0x0010_0000;
const RENDER_TARGET: u32 = 0x4;
const COPY_DEST: u32 = 0x400;

/// The method in `obj`'s table at the slot `layout` names, as a title compiled against it calls.
fn method<F: Copy>(obj: Obj, layout: &Layout, name: &str) -> F {
    let i = layout.slot(name).unwrap_or_else(|| panic!("{} has no {name}", layout.name));
    // SAFETY: `obj` is a live d3d12_xs object of `layout`'s interface; `F` is the method's shape.
    unsafe { std::mem::transmute_copy(&*(*obj.cast::<*const usize>()).add(i)) }
}

fn iid(name: &str) -> *const Guid {
    xsemu_gpu::xs::exports().iter().find(|e| e.name == name).map_or(std::ptr::null(), |e| e.address as *const Guid)
}

fn check(hr: Hresult, what: &str) -> Result<(), String> {
    if hr < 0 { Err(format!("{what} failed with {hr:#x}")) } else { Ok(()) }
}

fn release(obj: Obj) {
    if !obj.is_null() {
        let r: unsafe extern "system" fn(Obj) -> u32 = method(obj, &abi::DEVICE, "Release");
        // SAFETY: IUnknown's Release, slot 2 of every table.
        unsafe { r(obj) };
    }
}

#[repr(C)]
struct Barrier {
    kind: u32,
    flags: u32,
    resource: Obj,
    subresource: u32,
    before: u32,
    after: u32,
    _pad: u32,
}

#[repr(C)]
struct Location {
    resource: Obj,
    kind: u32,
    _pad: u32,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
}

#[repr(C)]
struct PlaneParams {
    token: u64,
    count: u32,
    resources: *const Obj,
    source: *const c_void,
    dest: *const [f32; 4],
    color_space: u32,
    filter: u32,
    extended_count: u32,
    extended: *const c_void,
    flags: u32,
}

/// Everything the title made, released when it ends.
struct Objects(Vec<Obj>);

impl Objects {
    fn keep(&mut self, o: Obj) -> Obj {
        self.0.push(o);
        o
    }
}

impl Drop for Objects {
    fn drop(&mut self) {
        for o in self.0.drain(..).rev() {
            release(o);
        }
    }
}

pub struct SyntheticTitle {
    stop: Arc<AtomicBool>,
    failure: Arc<std::sync::Mutex<Option<String>>>,
    thread: Option<JoinHandle<()>>,
}

impl SyntheticTitle {
    pub fn start(store: Arc<Store>) -> std::io::Result<SyntheticTitle> {
        let hz = store.key::<i64>("harness.title_hz").map_err(|e| std::io::Error::other(e.to_string()))?;
        let stop = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(std::sync::Mutex::new(None));
        let (flag, report) = (stop.clone(), failure.clone());
        let thread = spawn("title/main", Role::Title, move || {
            if let Err(e) = run(&store, hz, &flag) {
                *report.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
            }
        })?;
        Ok(SyntheticTitle { stop, failure, thread: Some(thread) })
    }

    /// Why the title failed, once it has.
    pub fn failed(&self) -> Option<String> {
        self.failure.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Drop for SyntheticTitle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn create<F: FnOnce(*mut Obj) -> Hresult>(objects: &mut Objects, what: &str, f: F) -> Result<Obj, String> {
    let mut out: Obj = std::ptr::null_mut();
    check(f(&mut out), what)?;
    Ok(objects.keep(out))
}

fn run(store: &Store, hz: Key<i64>, stop: &AtomicBool) -> Result<(), String> {
    let mut o = Objects(Vec::new());
    let entry =
        xsemu_gpu::xs::exports().iter().find(|e| e.name == "D3D12XboxCreateDevice").map(|e| e.address).ok_or("no D3D12XboxCreateDevice")?;
    // SAFETY: the export's signature.
    let create_device: unsafe extern "system" fn(Obj, *const [u32; 20], *const Guid, *mut Obj) -> Hresult =
        unsafe { std::mem::transmute(entry as usize) };
    let mut params = [0u32; 20];
    params[0] = 2 << 16;
    // SAFETY: a 0x50-byte parameter block and out pointer.
    let d = create(&mut o, "D3D12XboxCreateDevice", |out| unsafe {
        create_device(std::ptr::null_mut(), &params, iid("IID_ID3D12Device"), out)
    })?;
    let dev = &abi::DEVICE;

    let mut rate = store.get(hz);
    let set_interval: unsafe extern "system" fn(Obj, Obj, u32, u32, u32) -> Hresult = method(d, dev, "SetFrameIntervalX");
    // SAFETY: SetFrameIntervalX's shape.
    check(unsafe { set_interval(d, std::ptr::null_mut(), (1_000_000 / rate) as u32, 1, 0) }, "SetFrameIntervalX")?;

    let queue_x: unsafe extern "system" fn(Obj, *const [u32; 4], *const Guid, *mut Obj) -> Hresult = method(d, dev, "CreateCommandQueueX");
    // SAFETY: CreateCommandQueueX's shape: a direct queue.
    let q = create(&mut o, "CreateCommandQueueX", |out| unsafe { queue_x(d, &[0, 0, 0, 0], iid("IID_ID3D12CommandQueue"), out) })?;
    let fence_new: unsafe extern "system" fn(Obj, u64, u32, *const Guid, *mut Obj) -> Hresult = method(d, dev, "CreateFence");
    // SAFETY: CreateFence's shape.
    let fence = create(&mut o, "CreateFence", |out| unsafe { fence_new(d, 0, 0, iid("IID_ID3D12Fence"), out) })?;
    let alloc_new: unsafe extern "system" fn(Obj, u32, *const Guid, *mut Obj) -> Hresult = method(d, dev, "CreateCommandAllocator");
    let mut allocators = [std::ptr::null_mut(); BUFFERS];
    for a in &mut allocators {
        // SAFETY: CreateCommandAllocator's shape.
        *a = create(&mut o, "CreateCommandAllocator", |out| unsafe { alloc_new(d, 0, iid("IID_ID3D12CommandAllocator"), out) })?;
    }
    let list_new: unsafe extern "system" fn(Obj, *const [u32; 4], Obj, Obj, *const Guid, *mut Obj) -> Hresult =
        method(d, dev, "CreateCommandListX");
    // SAFETY: CreateCommandListX's shape; the list starts open on the first allocator.
    let list = create(&mut o, "CreateCommandListX", |out| unsafe {
        list_new(d, &[0, 0, 0, 0], allocators[0], std::ptr::null_mut(), iid("IID_ID3D12GraphicsCommandList"), out)
    })?;
    let gl = &abi::GRAPHICS_COMMAND_LIST;
    let close: unsafe extern "system" fn(Obj) -> Hresult = method(list, gl, "Close");
    // SAFETY: Close's shape.
    check(unsafe { close(list) }, "Close")?;

    let committed: unsafe extern "system" fn(
        Obj,
        *const D3D12_HEAP_PROPERTIES,
        u32,
        *const D3D12_RESOURCE_DESC,
        u32,
        *const c_void,
        *const Guid,
        *mut Obj,
    ) -> Hresult = method(d, dev, "CreateCommittedResourceX");
    let texture = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(WIDTH),
        Height: HEIGHT,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        ..Default::default()
    };
    let default = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let mut targets = [std::ptr::null_mut(); BUFFERS];
    for t in &mut targets {
        // SAFETY: CreateCommittedResource's shape; display resources start in the present state.
        *t = create(&mut o, "CreateCommittedResourceX", |out| unsafe {
            committed(d, &default, 0, &texture, PRESENT, std::ptr::null(), iid("IID_ID3D12Resource"), out)
        })?;
    }
    let pitch = SPRITE * 4;
    let upload_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: u64::from(pitch * SPRITE),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let upload_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
    // SAFETY: CreateCommittedResource's shape.
    let sprite = create(&mut o, "CreateCommittedResourceX", |out| unsafe {
        committed(d, &upload_heap, 0, &upload_desc, 0xac3, std::ptr::null(), iid("IID_ID3D12Resource"), out)
    })?;
    let map: unsafe extern "system" fn(Obj, u32, *const c_void, *mut *mut c_void) -> Hresult = method(sprite, &abi::RESOURCE, "Map");
    let mut pixels: *mut c_void = std::ptr::null_mut();
    // SAFETY: Map's shape.
    check(unsafe { map(sprite, 0, std::ptr::null(), &mut pixels) }, "Map")?;
    for y in 0..SPRITE {
        for x in 0..SPRITE {
            let ring = ((x as i32 - 64).pow(2) + (y as i32 - 64).pow(2)) < 56 * 56;
            let px: [u8; 4] = if ring { [255, 255, 255, 255] } else { [20, 20, 30, 255] };
            // SAFETY: inside the mapped upload buffer.
            unsafe { std::ptr::copy_nonoverlapping(px.as_ptr(), pixels.cast::<u8>().add((y * pitch + x * 4) as usize), 4) };
        }
    }

    let heap_new: unsafe extern "system" fn(Obj, *const D3D12_DESCRIPTOR_HEAP_DESC, *const Guid, *mut Obj) -> Hresult =
        method(d, dev, "CreateDescriptorHeap");
    let heap_desc =
        D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: BUFFERS as u32, ..Default::default() };
    // SAFETY: CreateDescriptorHeap's shape.
    let heap = create(&mut o, "CreateDescriptorHeap", |out| unsafe { heap_new(d, &heap_desc, iid("IID_ID3D12DescriptorHeap"), out) })?;
    let start: unsafe extern "system" fn(Obj) -> u64 = method(heap, &abi::DESCRIPTOR_HEAP, "GetCPUDescriptorHandleForHeapStart");
    let size: unsafe extern "system" fn(Obj, u32) -> u32 = method(d, dev, "GetDescriptorHandleIncrementSize");
    let rtv: unsafe extern "system" fn(Obj, Obj, *const c_void, u64) = method(d, dev, "CreateRenderTargetView");
    // SAFETY: the methods' shapes; an 8-byte struct return.
    let (first, stride) = unsafe { (start(heap), u64::from(size(d, 2))) };
    for (i, t) in targets.iter().enumerate() {
        // SAFETY: CreateRenderTargetView's shape, into the heap's i-th descriptor.
        unsafe { rtv(d, *t, std::ptr::null(), first + i as u64 * stride) };
    }

    let wait: unsafe extern "system" fn(Obj, u32, u32, *const c_void, u32, *mut u64) -> Hresult = method(d, dev, "WaitFrameEventX");
    let completed: unsafe extern "system" fn(Obj) -> u64 = method(fence, &abi::FENCE, "GetCompletedValue");
    let on_completion: unsafe extern "system" fn(Obj, u64, *mut c_void) -> Hresult = method(fence, &abi::FENCE, "SetEventOnCompletion");
    let alloc_reset: unsafe extern "system" fn(Obj) -> Hresult = method(allocators[0], &abi::COMMAND_ALLOCATOR, "Reset");
    let reset: unsafe extern "system" fn(Obj, Obj, Obj) -> Hresult = method(list, gl, "Reset");
    let barrier: unsafe extern "system" fn(Obj, u32, *const Barrier) -> u64 = method(list, gl, "ResourceBarrier");
    let clear: unsafe extern "system" fn(Obj, u64, *const [f32; 4], u32, *const c_void) = method(list, gl, "ClearRenderTargetView");
    let copy: unsafe extern "system" fn(Obj, *const Location, u32, u32, u32, *const Location, *const c_void) =
        method(list, gl, "CopyTextureRegion");
    let execute: unsafe extern "system" fn(Obj, u32, *const Obj) = method(q, &abi::COMMAND_QUEUE, "ExecuteCommandLists");
    let present: unsafe extern "system" fn(Obj, u32, *const PlaneParams, *const c_void) -> Hresult =
        method(q, &abi::COMMAND_QUEUE, "PresentX");
    let signal: unsafe extern "system" fn(Obj, Obj, u64) -> Hresult = method(q, &abi::COMMAND_QUEUE, "Signal");

    let mut done = [0u64; BUFFERS];
    let mut frame = 0u64;
    while !stop.load(Ordering::Acquire) {
        let now_rate = store.get(hz);
        if now_rate != rate {
            rate = now_rate;
            // SAFETY: SetFrameIntervalX's shape.
            check(unsafe { set_interval(d, std::ptr::null_mut(), (1_000_000 / rate) as u32, 1, 0) }, "SetFrameIntervalX")?;
        }
        let mut token = 0u64;
        // SAFETY: WaitFrameEventX's shape: the origin, at most 100 ms so a stop is seen.
        if unsafe { wait(d, 0, 100, std::ptr::null(), 0, &mut token) } != 0 {
            continue;
        }
        let i = (frame % BUFFERS as u64) as usize;
        // SAFETY (whole block): the methods' shapes, on objects this title made.
        unsafe {
            if completed(fence) < done[i] {
                check(on_completion(fence, done[i], std::ptr::null_mut()), "SetEventOnCompletion")?;
            }
            check(alloc_reset(allocators[i]), "CommandAllocator::Reset")?;
            check(reset(list, allocators[i], std::ptr::null_mut()), "Reset")?;
            let target = targets[i];
            let to = |before, after| Barrier { kind: 0, flags: 0, resource: target, subresource: 0xffff_ffff, before, after, _pad: 0 };
            barrier(list, 1, &to(PRESENT, RENDER_TARGET));
            let t = frame as f32 / rate as f32;
            let colour = [0.15 + 0.1 * (t * 0.9).sin(), 0.2 + 0.1 * (t * 0.6).sin(), 0.35 + 0.15 * (t * 0.4).cos(), 1.0];
            clear(list, first + i as u64 * stride, &colour, 0, std::ptr::null());
            barrier(list, 1, &to(RENDER_TARGET, COPY_DEST));
            let x = ((t * 0.8).sin() * 0.5 + 0.5) * (WIDTH - SPRITE) as f32;
            let y = ((t * 1.3).cos() * 0.5 + 0.5) * (HEIGHT - SPRITE) as f32;
            let dst = Location { resource: target, kind: 0, _pad: 0, footprint: Default::default() };
            let src = Location {
                resource: sprite,
                kind: 1,
                _pad: 0,
                footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        Width: SPRITE,
                        Height: SPRITE,
                        Depth: 1,
                        RowPitch: pitch,
                    },
                },
            };
            copy(list, &dst, x as u32, y as u32, 0, &src, std::ptr::null());
            barrier(list, 1, &to(COPY_DEST, PRESENT));
            check(close(list), "Close")?;
            execute(q, 1, &list);
            let resources = [target];
            let plane = PlaneParams {
                token,
                count: 1,
                resources: resources.as_ptr(),
                source: std::ptr::null(),
                dest: std::ptr::null(),
                color_space: 0,
                filter: 0,
                extended_count: 0,
                extended: std::ptr::null(),
                flags: 0,
            };
            check(present(q, 1, &plane, std::ptr::null()), "PresentX")?;
            frame += 1;
            done[i] = frame;
            check(signal(q, fence, frame), "Signal")?;
        }
    }
    // SAFETY: waiting for the title's last work before its objects go.
    unsafe { on_completion(fence, frame, std::ptr::null_mut()) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    /// The title's frames come out of the Core's screen at the rate it set, each with a newer
    /// token than the last.
    #[test]
    fn the_title_presents_at_the_rate_it_set() {
        if xsemu_gpu::device::Gpu::new(true).or_else(|_| xsemu_gpu::device::Gpu::new(false)).is_err() {
            println!("SKIPPED: no D3D12 adapter");
            return;
        }
        let store = Arc::new(Store::new(crate::SETTINGS.to_vec()).unwrap());
        let _title = SyntheticTitle::start(store).unwrap();
        let first = xsemu_gpu::xs::screen::next(Duration::from_secs(5)).expect("a first frame");
        xsemu_gpu::xs::screen::flipped(first.token);
        let started = Instant::now();
        let mut tokens = Vec::new();
        while started.elapsed() < Duration::from_secs(1) {
            if let Some(f) = xsemu_gpu::xs::screen::next(Duration::from_millis(200)) {
                assert_eq!(f.planes.len(), 1);
                tokens.push(f.token);
                xsemu_gpu::xs::screen::flipped(f.token);
            }
        }
        assert!(tokens.windows(2).all(|w| w[1] > w[0]), "{tokens:?}");
        assert!((26..=34).contains(&tokens.len()), "{} frames in a second at 30 Hz", tokens.len());

        let mut unflipped = Vec::new();
        let held = Instant::now();
        while held.elapsed() < Duration::from_millis(500) {
            if let Some(f) = xsemu_gpu::xs::screen::next(Duration::from_millis(50)) {
                unflipped.push(f.token);
            }
        }
        assert!(unflipped.len() <= 1, "the pacing holds the title before it reuses a target the screen may still read: {unflipped:?}");
        let last = unflipped.last().copied().unwrap_or(*tokens.last().unwrap());
        xsemu_gpu::xs::screen::flipped(last);
        assert!(xsemu_gpu::xs::screen::next(Duration::from_secs(1)).is_some(), "a flip frees it again");
    }
}
