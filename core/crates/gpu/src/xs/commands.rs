//! The list commands of Phase 5: barriers, render target and depth clears, and copies, on both
//! list classes. Each translates the console's arguments (its resource objects, its state values,
//! its view records) and records the host command on the title's thread.

use std::ffi::c_void;
use std::mem::ManuallyDrop;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::*;

use super::com::{Com, downcast};
use super::descriptors::{DSV, RTV, host_view};
use super::list::{DmaList, GraphicsList, List, Recorder};
use super::resource::Resource;
use super::states;

fn rec<'a, T: List>(p: *mut Com<T>) -> &'a Recorder {
    // SAFETY: the table only reaches these functions through our lists of class `T`.
    unsafe { (*p).inner.rec() }
}

/// The host resource behind a title's resource pointer, borrowed for one recorded command (the
/// title keeps its resources alive until the GPU is done with them).
fn host<'a>(raw: *mut c_void) -> Option<&'a ID3D12Resource> {
    // SAFETY: the title's resource pointer.
    unsafe { downcast::<Resource>(raw) }.map(|r| &r.inner.host)
}

/// An interface pointer copied without a reference, for a struct the host only reads.
fn borrow(r: &ID3D12Resource) -> ManuallyDrop<Option<ID3D12Resource>> {
    // SAFETY: a bitwise copy that is never dropped.
    ManuallyDrop::new(Some(unsafe { std::mem::transmute_copy(r) }))
}

/// The console's barrier (the PC's 32-byte layout, resources the console's objects).
#[repr(C)]
#[derive(Clone, Copy)]
struct Barrier {
    kind: u32,
    flags: u32,
    a: *mut c_void,
    subresource_or_b: u64,
    before: u32,
    after: u32,
}

const _: () = assert!(size_of::<Barrier>() == 32);

fn barriers(count: u32, list: *const Barrier) -> Vec<D3D12_RESOURCE_BARRIER> {
    if list.is_null() {
        return Vec::new();
    }
    // SAFETY: the title's array of `count` barriers.
    let list = unsafe { std::slice::from_raw_parts(list, count as usize) };
    let mut out = Vec::with_capacity(list.len());
    for b in list {
        let flags = D3D12_RESOURCE_BARRIER_FLAGS(states::host_barrier_flags(b.flags) as i32);
        let anon = match D3D12_RESOURCE_BARRIER_TYPE(b.kind as i32) {
            D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => {
                let (before, after) = (states::host_state(b.before), states::host_state(b.after));
                let Some(r) = host(b.a) else { continue };
                if before == after {
                    continue;
                }
                D3D12_RESOURCE_BARRIER_0 {
                    Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: borrow(r),
                        Subresource: b.subresource_or_b as u32,
                        StateBefore: D3D12_RESOURCE_STATES(before as i32),
                        StateAfter: D3D12_RESOURCE_STATES(after as i32),
                    }),
                }
            }
            D3D12_RESOURCE_BARRIER_TYPE_ALIASING => D3D12_RESOURCE_BARRIER_0 {
                Aliasing: ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: host(b.a).map(borrow).unwrap_or_default(),
                    pResourceAfter: host(b.subresource_or_b as *mut c_void).map(borrow).unwrap_or_default(),
                }),
            },
            D3D12_RESOURCE_BARRIER_TYPE_UAV => D3D12_RESOURCE_BARRIER_0 {
                UAV: ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: host(b.a).map(borrow).unwrap_or_default() }),
            },
            _ => continue,
        };
        out.push(D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE(b.kind as i32), Flags: flags, Anonymous: anon });
    }
    out
}

/// `ResourceBarrier` returns the console's "barrier actions" (u64): none to report.
unsafe extern "system" fn resource_barrier<T: List>(p: *mut Com<T>, count: u32, list: *const Barrier) -> u64 {
    let b = barriers(count, list);
    if !b.is_empty() {
        // SAFETY: barriers on live host resources.
        rec(p).record(|l| unsafe { l.ResourceBarrier(&b) });
    }
    0
}

fn rects<'a>(count: u32, rects: *const RECT) -> &'a [RECT] {
    if rects.is_null() || count == 0 {
        &[]
    } else {
        // SAFETY: the title's array of `count` rectangles.
        unsafe { std::slice::from_raw_parts(rects, count as usize) }
    }
}

fn unknown_view(what: &str, handle: u64) {
    eprintln!("xsemu-core: d3d12_xs: {what} on a descriptor at {handle:#x} that holds no live view; skipped");
}

unsafe extern "system" fn clear_rtv(p: *mut Com<GraphicsList>, handle: u64, color: *const [f32; 4], count: u32, list: *const RECT) {
    // SAFETY: a render target view descriptor in title memory.
    let Some((_r, h)) = (unsafe { host_view(handle, RTV) }) else { return unknown_view("ClearRenderTargetView", handle) };
    // SAFETY: the title's colour.
    let color = unsafe { color.as_ref() }.copied().unwrap_or_default();
    let rects = rects(count, list);
    // SAFETY: a live host view.
    rec(p).record(|l| unsafe { l.ClearRenderTargetView(h, &color, (!rects.is_empty()).then_some(rects)) });
}

unsafe extern "system" fn clear_dsv(
    p: *mut Com<GraphicsList>,
    handle: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    list: *const RECT,
) {
    // SAFETY: a depth view descriptor in title memory.
    let Some((_r, h)) = (unsafe { host_view(handle, DSV) }) else { return unknown_view("ClearDepthStencilView", handle) };
    let rects = rects(count, list);
    // SAFETY: a live host view.
    rec(p).record(|l| unsafe {
        l.ClearDepthStencilView(h, D3D12_CLEAR_FLAGS(flags as i32), depth, stencil, (!rects.is_empty()).then_some(rects))
    });
}

unsafe extern "system" fn copy_buffer_region<T: List>(
    p: *mut Com<T>,
    dst: *mut c_void,
    dst_offset: u64,
    src: *mut c_void,
    src_offset: u64,
    bytes: u64,
) {
    let (Some(d), Some(s)) = (host(dst), host(src)) else { return };
    // SAFETY: live host buffers.
    rec(p).record(|l| unsafe { l.CopyBufferRegion(d, dst_offset, s, src_offset, bytes) });
}

/// The console's copy location: the PC's layout, its resource the console's object.
#[repr(C)]
#[derive(Clone, Copy)]
struct Location {
    resource: *mut c_void,
    kind: u32,
    _pad: u32,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
}

const _: () = assert!(size_of::<Location>() == size_of::<D3D12_TEXTURE_COPY_LOCATION>());

fn location(at: *const Location) -> Option<D3D12_TEXTURE_COPY_LOCATION> {
    // SAFETY: the title's location, or null.
    let l = unsafe { at.as_ref() }?;
    let r = host(l.resource)?;
    let anon = if l.kind == D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX.0 as u32 {
        D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: l.footprint.Offset as u32 }
    } else {
        D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: l.footprint }
    };
    Some(D3D12_TEXTURE_COPY_LOCATION { pResource: borrow(r), Type: D3D12_TEXTURE_COPY_TYPE(l.kind as i32), Anonymous: anon })
}

unsafe extern "system" fn copy_texture_region<T: List>(
    p: *mut Com<T>,
    dst: *const Location,
    x: u32,
    y: u32,
    z: u32,
    src: *const Location,
    area: *const D3D12_BOX,
) {
    let (Some(d), Some(s)) = (location(dst), location(src)) else { return };
    // SAFETY: live host resources; the title's box, or null.
    rec(p).record(|l| unsafe { l.CopyTextureRegion(&d, x, y, z, &s, (!area.is_null()).then_some(area)) });
}

/// `CopyTextureRegionX`: the console's copy flags only tune its own copy engines.
unsafe extern "system" fn copy_texture_region_x(
    p: *mut Com<GraphicsList>,
    dst: *const Location,
    x: u32,
    y: u32,
    z: u32,
    src: *const Location,
    area: *const D3D12_BOX,
    _flags: u32,
) {
    // SAFETY: the same shape without the flags.
    unsafe { copy_texture_region(p, dst, x, y, z, src, area) }
}

unsafe extern "system" fn copy_resource<T: List>(p: *mut Com<T>, dst: *mut c_void, src: *mut c_void) {
    let (Some(d), Some(s)) = (host(dst), host(src)) else { return };
    // SAFETY: live host resources.
    rec(p).record(|l| unsafe { l.CopyResource(d, s) });
}

unsafe extern "system" fn copy_resource_x(p: *mut Com<GraphicsList>, dst: *mut c_void, src: *mut c_void, _flags: u32) {
    // SAFETY: the same shape without the flags.
    unsafe { copy_resource(p, dst, src) }
}

pub fn graphics() -> Vec<(&'static str, usize)> {
    vec![
        ("ResourceBarrier", resource_barrier::<GraphicsList> as *const () as usize),
        ("ClearRenderTargetView", clear_rtv as *const () as usize),
        ("ClearDepthStencilView", clear_dsv as *const () as usize),
        ("CopyBufferRegion", copy_buffer_region::<GraphicsList> as *const () as usize),
        ("CopyTextureRegion", copy_texture_region::<GraphicsList> as *const () as usize),
        ("CopyTextureRegionX", copy_texture_region_x as *const () as usize),
        ("CopyResource", copy_resource::<GraphicsList> as *const () as usize),
        ("CopyResourceX", copy_resource_x as *const () as usize),
    ]
}

pub fn dma() -> Vec<(&'static str, usize)> {
    vec![
        ("ResourceBarrier", resource_barrier::<DmaList> as *const () as usize),
        ("CopyBufferRegion", copy_buffer_region::<DmaList> as *const () as usize),
        ("CopyTextureRegion", copy_texture_region::<DmaList> as *const () as usize),
        ("CopyResource", copy_resource::<DmaList> as *const () as usize),
    ]
}
