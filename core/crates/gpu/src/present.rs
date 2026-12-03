//! The swap chain on the Core's window, frame slots, and GPU timestamps per frame.
//!
//! Flip model (`FLIP_DISCARD`), 3 buffers, the frame-latency waitable object with at most 2 frames
//! queued, tearing allowed when the system supports it. Each frame brackets its GPU work with
//! three timestamps (start, overlay start, end), resolved into a readback buffer and read when the
//! slot comes round again, two frames later, so nothing waits on the GPU to measure it.
//!
//! With [`Presenter::keep_frames`] on, each frame is also copied as presented (the title's frame
//! with the overlay drawn over it) into one of three readback buffers in turn, and
//! [`Presenter::last_kept`] reads the newest one the GPU has finished.

use std::sync::Arc;
use std::time::Instant;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObjectEx};
use windows::core::{BOOL, Interface, PCWSTR, Result};
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use crate::d3d;
use crate::device::Gpu;

pub const SLOTS: usize = 2;
/// Kept frames: one more than the frames in flight, so the newest finished one is never the one
/// being written.
const KEPT: usize = SLOTS + 1;
const BUFFERS: u32 = 3;
const QUERIES: u32 = 3;
pub const FORMAT: DXGI_FORMAT = DXGI_FORMAT_R8G8B8A8_UNORM;
/// A committed buffer takes at least this much, whatever its size.
const BUFFER_PLACEMENT: u64 = 64 << 10;

struct Slot {
    allocator: ID3D12CommandAllocator,
    fence_value: u64,
    /// The telemetry frame number this slot last presented.
    frame: Option<u64>,
}

/// GPU time of the last frame whose timestamps were read back.
#[derive(Clone, Copy, Debug, Default)]
pub struct GpuTimes {
    pub frame_ms: f32,
    pub overlay_ms: f32,
}

pub struct Presenter {
    gpu: Arc<Gpu>,
    swapchain: IDXGISwapChain3,
    waitable: HANDLE,
    tearing: bool,
    list: ID3D12GraphicsCommandList,
    slots: Vec<Slot>,
    rtv_heap: ID3D12DescriptorHeap,
    rtv_size: usize,
    buffers: Vec<ID3D12Resource>,
    fence: ID3D12Fence,
    fence_value: u64,
    event: HANDLE,
    queries: ID3D12QueryHeap,
    readback: ID3D12Resource,
    readback_ptr: *const u64,
    width: u32,
    height: u32,
    begun: u64,
    started: Option<Instant>,
    pub last_gpu: GpuTimes,
    refresh_hz: Option<f32>,
    kept: Option<Kept>,
    _charge: Charge,
    _readback_charge: Charge,
}

/// The readback buffers frames are kept in, used in turn, mapped for their whole life.
struct Kept {
    buffers: Vec<ID3D12Resource>,
    mapped: Vec<*const u8>,
    pitch: u32,
    width: u32,
    height: u32,
    /// The fence value of the frame each buffer holds.
    fences: [Option<u64>; KEPT],
    /// The buffer the next frame goes in.
    next: usize,
    _charge: Charge,
}

impl Drop for Kept {
    fn drop(&mut self) {
        for b in &self.buffers {
            // SAFETY: each buffer was mapped once when made.
            unsafe { b.Unmap(0, None) };
        }
    }
}

/// A presented frame's pixels: RGBA, 8 bits a channel, rows top to bottom with no padding.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// The frame being recorded.
#[derive(Clone, Copy, Debug)]
pub struct Frame {
    pub slot: usize,
    pub rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
    pub width: u32,
    pub height: u32,
}

impl Presenter {
    pub fn new(gpu: Arc<Gpu>, hwnd: HWND, width: u32, height: u32) -> Result<Presenter> {
        let device = &gpu.device;
        let tearing = allows_tearing(&gpu.factory);
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width.max(1),
            Height: height.max(1),
            Format: FORMAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: BUFFERS,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: swap_flags(tearing),
            ..Default::default()
        };
        // SAFETY: a valid queue, window and description.
        let swapchain: IDXGISwapChain3 = unsafe {
            let sc = gpu.factory.CreateSwapChainForHwnd(&gpu.queue, hwnd, &desc, None, None)?;
            gpu.factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            sc.cast()?
        };
        // SAFETY: the swap chain was made with the waitable flag.
        let waitable = unsafe {
            swapchain.SetMaximumFrameLatency(2)?;
            swapchain.GetFrameLatencyWaitableObject()
        };
        // SAFETY: plain object creation on a valid device.
        let (slots, list, rtv_heap, fence, event, queries) = unsafe {
            let mut slots = Vec::new();
            for _ in 0..SLOTS {
                slots.push(Slot { allocator: device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?, fence_value: 0, frame: None });
            }
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &slots[0].allocator, None)?;
            list.Close()?;
            let rtv_heap: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: BUFFERS,
                ..Default::default()
            })?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let event = CreateEventW(None, false, false, None)?;
            let mut queries: Option<ID3D12QueryHeap> = None;
            device.CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: QUERIES * SLOTS as u32, NodeMask: 0 },
                &mut queries,
            )?;
            (slots, list, rtv_heap, fence, event, queries.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?)
        };
        let readback_bytes = u64::from(QUERIES) * SLOTS as u64 * 8;
        let readback = d3d::buffer(device, D3D12_HEAP_TYPE_READBACK, readback_bytes, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let mut mapped = std::ptr::null_mut();
        // SAFETY: a readback buffer may stay mapped; the CPU reads only slots the fence says are done.
        unsafe { readback.Map(0, None, Some(&mut mapped))? };
        // SAFETY: a valid device.
        let rtv_size = unsafe { device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) } as usize;
        let mut p = Presenter {
            gpu: gpu.clone(),
            swapchain,
            waitable,
            tearing,
            list,
            slots,
            rtv_heap,
            rtv_size,
            buffers: Vec::new(),
            fence,
            fence_value: 0,
            event,
            queries,
            readback,
            readback_ptr: mapped.cast::<u64>().cast_const(),
            width: desc.Width,
            height: desc.Height,
            begun: 0,
            started: None,
            last_gpu: GpuTimes::default(),
            refresh_hz: None,
            kept: None,
            _charge: charge(Owner::GpuTargets, Domain::Vram, u64::from(desc.Width) * u64::from(desc.Height) * 4 * u64::from(BUFFERS)),
            _readback_charge: charge(Owner::Telemetry, Domain::Ram, readback_bytes.next_multiple_of(BUFFER_PLACEMENT)),
        };
        p.make_targets()?;
        p.refresh_hz = p.read_refresh();
        Ok(p)
    }

    pub fn gpu(&self) -> &Arc<Gpu> {
        &self.gpu
    }

    pub fn list(&self) -> &ID3D12GraphicsCommandList {
        &self.list
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// The display's refresh rate, when DXGI can tell which output the window is on.
    pub fn refresh_hz(&self) -> Option<f32> {
        self.refresh_hz
    }

    pub fn tearing(&self) -> bool {
        self.tearing
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        let (width, height) = (width.max(1), height.max(1));
        if (width, height) == (self.width, self.height) {
            return Ok(());
        }
        self.idle()?;
        self.buffers.clear();
        // SAFETY: every reference to the old buffers is gone and the GPU is idle.
        unsafe { self.swapchain.ResizeBuffers(BUFFERS, width, height, FORMAT, DXGI_SWAP_CHAIN_FLAG(swap_flags(self.tearing) as i32))? };
        self.width = width;
        self.height = height;
        self._charge.resize(u64::from(width) * u64::from(height) * 4 * u64::from(BUFFERS));
        self.make_targets()?;
        if self.kept.is_some() {
            self.kept = None;
            self.keep_frames()?;
        }
        self.refresh_hz = self.read_refresh();
        Ok(())
    }

    /// Waits for the swap chain to accept a frame and for this slot's last use to finish, reads that
    /// use's timestamps into telemetry, and opens the command list on the back buffer.
    pub fn begin_frame(&mut self) -> Result<Frame> {
        // SAFETY: the waitable handle belongs to the swap chain.
        unsafe { WaitForSingleObjectEx(self.waitable, 1000, true) };
        self.started = Some(Instant::now());
        let slot = (self.begun % SLOTS as u64) as usize;
        d3d::wait(&self.fence, self.slots[slot].fence_value, self.event)?;
        if let Some(n) = self.slots[slot].frame.take() {
            self.read_times(slot, n);
        }
        // SAFETY: the slot's previous work is complete.
        unsafe {
            self.slots[slot].allocator.Reset()?;
            self.list.Reset(&self.slots[slot].allocator, None)?;
        }
        // SAFETY: a valid swap chain.
        let back = unsafe { self.swapchain.GetCurrentBackBufferIndex() } as usize;
        let rtv = self.rtv(back);
        let list = &self.list;
        // SAFETY: recording on an open list; the back buffer is alive.
        unsafe {
            list.ResourceBarrier(&[d3d::transition(&self.buffers[back], D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
            list.EndQuery(&self.queries, D3D12_QUERY_TYPE_TIMESTAMP, query(slot, 0));
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.RSSetViewports(&[D3D12_VIEWPORT {
                Width: self.width as f32,
                Height: self.height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]);
            list.RSSetScissorRects(&[windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: self.width as i32,
                bottom: self.height as i32,
            }]);
            list.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0], None);
        }
        self.begun += 1;
        Ok(Frame { slot, rtv, width: self.width, height: self.height })
    }

    /// Marks where the overlay's pass starts, so its GPU cost is measured apart from the frame's.
    pub fn mark_overlay(&self, frame: &Frame) {
        // SAFETY: recording on an open list.
        unsafe { self.list.EndQuery(&self.queries, D3D12_QUERY_TYPE_TIMESTAMP, query(frame.slot, 1)) };
    }

    /// Closes and submits the frame, presents it, and records it in the telemetry frame ring.
    pub fn end_frame(&mut self, frame: Frame, vsync: bool) -> Result<()> {
        // SAFETY: a valid swap chain.
        let back = unsafe { self.swapchain.GetCurrentBackBufferIndex() } as usize;
        let list = &self.list;
        // SAFETY: recording on an open list, then submitting it once.
        unsafe {
            list.EndQuery(&self.queries, D3D12_QUERY_TYPE_TIMESTAMP, query(frame.slot, 2));
            let buffer = &self.buffers[back];
            match &self.kept {
                Some(k) => {
                    list.ResourceBarrier(&[d3d::transition(buffer, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    let src = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(buffer),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    let dst = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&k.buffers[k.next]),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                Offset: 0,
                                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                    Format: FORMAT,
                                    Width: k.width,
                                    Height: k.height,
                                    Depth: 1,
                                    RowPitch: k.pitch,
                                },
                            },
                        },
                    };
                    list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                    list.ResourceBarrier(&[d3d::transition(buffer, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_PRESENT)]);
                }
                None => list.ResourceBarrier(&[d3d::transition(buffer, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT)]),
            }
            list.ResolveQueryData(
                &self.queries,
                D3D12_QUERY_TYPE_TIMESTAMP,
                query(frame.slot, 0),
                QUERIES,
                &self.readback,
                u64::from(query(frame.slot, 0)) * 8,
            );
            list.Close()?;
            self.gpu.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
        }
        let (interval, flags) = if vsync {
            (1, DXGI_PRESENT(0))
        } else if self.tearing {
            (0, DXGI_PRESENT_ALLOW_TEARING)
        } else {
            (0, DXGI_PRESENT(0))
        };
        // SAFETY: a valid swap chain; occluded and similar statuses aren't errors.
        let hr = unsafe { self.swapchain.Present(interval, flags) };
        if hr.is_err() {
            hr.ok()?;
        }
        self.fence_value += 1;
        // SAFETY: a valid queue and fence.
        unsafe { self.gpu.queue.Signal(&self.fence, self.fence_value)? };
        self.slots[frame.slot].fence_value = self.fence_value;
        if let Some(k) = &mut self.kept {
            k.fences[k.next] = Some(self.fence_value);
            k.next = (k.next + 1) % KEPT;
        }
        let now = Instant::now();
        let cpu_ms = self.started.map_or(0.0, |s| now.duration_since(s).as_secs_f32() * 1000.0);
        self.slots[frame.slot].frame = Some(xsemu_telemetry::sampler::frames().present(now, cpu_ms));
        Ok(())
    }

    /// The fence value the last submitted frame signals.
    pub fn submitted(&self) -> u64 {
        self.fence_value
    }

    /// The last frame fence value the GPU has reached.
    pub fn completed(&self) -> u64 {
        // SAFETY: a valid fence.
        unsafe { self.fence.GetCompletedValue() }
    }

    /// Keeps every frame from now on as presented, for [`Presenter::last_kept`]: readback buffers
    /// the size of the window, used in turn, and a copy into one at the end of each frame. A buffer
    /// is written again three frames on, after `begin_frame` has waited for the frame two back, so
    /// the newest finished one is never being written.
    pub fn keep_frames(&mut self) -> Result<()> {
        if self.kept.is_some() {
            return Ok(());
        }
        let pitch = (self.width * 4).next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT);
        let bytes = u64::from(pitch) * u64::from(self.height);
        let mut buffers = Vec::new();
        let mut mapped = Vec::new();
        for _ in 0..KEPT {
            let b = d3d::buffer(&self.gpu.device, D3D12_HEAP_TYPE_READBACK, bytes, D3D12_RESOURCE_STATE_COPY_DEST)?;
            let mut p = std::ptr::null_mut();
            // SAFETY: a readback buffer may stay mapped; the CPU reads one only once its fence passed.
            unsafe { b.Map(0, None, Some(&mut p))? };
            buffers.push(b);
            mapped.push(p.cast::<u8>().cast_const());
        }
        self.kept = Some(Kept {
            buffers,
            mapped,
            pitch,
            width: self.width,
            height: self.height,
            fences: [None; KEPT],
            next: 0,
            _charge: charge(Owner::Telemetry, Domain::Ram, bytes.next_multiple_of(BUFFER_PLACEMENT) * KEPT as u64),
        });
        Ok(())
    }

    /// The newest kept frame the GPU has finished, or none before the first one is.
    pub fn last_kept(&self) -> Option<Picture> {
        let k = self.kept.as_ref()?;
        let done = self.completed();
        let slot = (0..KEPT).filter(|&s| k.fences[s].is_some_and(|f| f <= done)).max_by_key(|&s| k.fences[s])?;
        let row = k.width as usize * 4;
        let mut rgba = Vec::with_capacity(row * k.height as usize);
        for y in 0..k.height as usize {
            // SAFETY: the buffer's copy finished and nothing writes it until this thread records a
            // frame into it again; each row lies inside the buffer.
            rgba.extend_from_slice(unsafe { std::slice::from_raw_parts(k.mapped[slot].add(y * k.pitch as usize), row) });
        }
        Some(Picture { width: k.width, height: k.height, rgba })
    }

    /// Waits until the GPU has finished everything submitted.
    pub fn idle(&mut self) -> Result<()> {
        self.fence_value += 1;
        // SAFETY: a valid queue and fence.
        unsafe { self.gpu.queue.Signal(&self.fence, self.fence_value)? };
        d3d::wait(&self.fence, self.fence_value, self.event)
    }

    fn read_times(&mut self, slot: usize, frame: u64) {
        // SAFETY: the slot's fence passed, so its three resolved timestamps are in the mapped buffer.
        let t = unsafe { std::slice::from_raw_parts(self.readback_ptr.add(query(slot, 0) as usize), QUERIES as usize) };
        let hz = self.gpu.timestamp_hz;
        let ms = |a: u64, b: u64| xsemu_telemetry::gpu::ticks_to_ms(b.saturating_sub(a), hz);
        self.last_gpu = GpuTimes { frame_ms: ms(t[0], t[2]), overlay_ms: ms(t[1], t[2]) };
        xsemu_telemetry::sampler::frames().set_gpu(frame, self.last_gpu.frame_ms);
    }

    fn rtv(&self, index: usize) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: a valid heap.
        let base = unsafe { self.rtv_heap.GetCPUDescriptorHandleForHeapStart() };
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: base.ptr + index * self.rtv_size }
    }

    fn make_targets(&mut self) -> Result<()> {
        for i in 0..BUFFERS {
            // SAFETY: the index is below the buffer count.
            let b: ID3D12Resource = unsafe { self.swapchain.GetBuffer(i)? };
            // SAFETY: a valid back buffer and descriptor slot.
            unsafe { self.gpu.device.CreateRenderTargetView(&b, None, self.rtv(i as usize)) };
            self.buffers.push(b);
        }
        Ok(())
    }

    fn read_refresh(&self) -> Option<f32> {
        // SAFETY: plain queries; the name buffer is NUL-terminated by DXGI.
        unsafe {
            let output = self.swapchain.GetContainingOutput().ok()?;
            let desc = output.GetDesc().ok()?;
            let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
            EnumDisplaySettingsW(PCWSTR(desc.DeviceName.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode).ok().ok()?;
            Some(mode.dmDisplayFrequency as f32).filter(|hz| *hz > 1.0)
        }
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        let _ = self.idle();
        // SAFETY: the readback buffer was mapped once; the events are ours.
        unsafe {
            self.readback.Unmap(0, None);
            let _ = CloseHandle(self.event);
            let _ = CloseHandle(self.waitable);
        }
    }
}

fn query(slot: usize, i: u32) -> u32 {
    slot as u32 * QUERIES + i
}

fn swap_flags(tearing: bool) -> u32 {
    let mut f = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
    if tearing {
        f |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
    }
    f
}

fn allows_tearing(factory: &IDXGIFactory6) -> bool {
    let mut allowed = BOOL(0);
    // SAFETY: the out value is the size passed.
    let ok =
        unsafe { factory.CheckFeatureSupport(DXGI_FEATURE_PRESENT_ALLOW_TEARING, (&raw mut allowed).cast(), size_of::<BOOL>() as u32) };
    ok.is_ok() && allowed.as_bool()
}
