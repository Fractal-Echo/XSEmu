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
use super::pageables::QueryHeap;
use super::resource::Resource;
use super::states;

fn rec<'a, T: List>(p: *mut Com<T>) -> &'a Recorder {
    // SAFETY: the table only reaches these functions through our lists of class `T`.
    unsafe { (*p).inner.rec() }
}

/// The host resource behind a title's resource pointer, borrowed for one recorded command (the
/// title keeps its resources alive until the GPU is done with them).
fn host<'a>(raw: *mut c_void) -> Option<&'a ID3D12Resource> {
    at(raw).map(|(r, _)| r)
}

/// The host resource and where the title's resource starts in it (a buffer placed inside a
/// larger host buffer, see `resource.rs`).
fn at<'a>(raw: *mut c_void) -> Option<(&'a ID3D12Resource, u64)> {
    // SAFETY: the title's resource pointer.
    unsafe { downcast::<Resource>(raw) }.map(|r| (&r.inner.host, r.inner.offset))
}

/// An interface pointer copied without a reference, for a struct the host only reads.
fn borrow(r: &ID3D12Resource) -> ManuallyDrop<Option<ID3D12Resource>> {
    // SAFETY: a bitwise copy that is never dropped.
    ManuallyDrop::new(Some(unsafe { std::mem::transmute_copy(r) }))
}

/// The console's barrier: the PC's 32-byte layout, its resources the console's objects. After the
/// type and flags comes a union: a transition (resource, subresource u32 at +16, states at +20 and
/// +24), an aliasing pair (resources at +8 and +16) or a UAV barrier (resource at +8).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Barrier {
    pub kind: u32,
    pub flags: u32,
    pub a: *mut c_void,
    pub b: u64,
    pub c: u64,
}

const _: () = assert!(size_of::<Barrier>() == 32);

impl Barrier {
    #[cfg(test)]
    pub fn transition(resource: *mut c_void, subresource: u32, before: u32, after: u32) -> Barrier {
        Barrier { kind: 0, flags: 0, a: resource, b: u64::from(subresource) | u64::from(before) << 32, c: u64::from(after) }
    }

    fn subresource(&self) -> u32 {
        self.b as u32
    }

    fn before(&self) -> u32 {
        (self.b >> 32) as u32
    }

    fn after(&self) -> u32 {
        self.c as u32
    }
}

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
                let (before, after) = (states::host_state(b.before()), states::host_state(b.after()));
                let Some(r) = host(b.a) else { continue };
                if before == after {
                    continue;
                }
                D3D12_RESOURCE_BARRIER_0 {
                    Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: borrow(r),
                        Subresource: b.subresource(),
                        StateBefore: D3D12_RESOURCE_STATES(before as i32),
                        StateAfter: D3D12_RESOURCE_STATES(after as i32),
                    }),
                }
            }
            D3D12_RESOURCE_BARRIER_TYPE_ALIASING => D3D12_RESOURCE_BARRIER_0 {
                Aliasing: ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: host(b.a).map(borrow).unwrap_or_default(),
                    pResourceAfter: host(b.b as *mut c_void).map(borrow).unwrap_or_default(),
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

fn unknown_view(what: &str, handle: u64, kind: u32) {
    // SAFETY: the handle the title passed, already read once by `host_view`.
    if unsafe { super::descriptors::ViewRecord::read(handle, kind) }.is_some_and(|r| r.is_null()) {
        return;
    }
    eprintln!("xsemu-core: d3d12_xs: {what} on a descriptor at {handle:#x} that holds no live view; skipped");
}

unsafe extern "system" fn clear_rtv(p: *mut Com<GraphicsList>, handle: u64, color: *const [f32; 4], count: u32, list: *const RECT) {
    // SAFETY: a render target view descriptor in title memory.
    let Some((_r, h)) = (unsafe { host_view(handle, RTV) }) else { return unknown_view("ClearRenderTargetView", handle, RTV) };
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
    let Some((_r, h)) = (unsafe { host_view(handle, DSV) }) else { return unknown_view("ClearDepthStencilView", handle, DSV) };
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
    let (Some((d, d_at)), Some((s, s_at))) = (at(dst), at(src)) else { return };
    // SAFETY: live host buffers.
    rec(p).record(|l| unsafe { l.CopyBufferRegion(d, d_at + dst_offset, s, s_at + src_offset, bytes) });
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

fn location(loc: *const Location) -> Option<D3D12_TEXTURE_COPY_LOCATION> {
    // SAFETY: the title's location, or null.
    let l = unsafe { loc.as_ref() }?;
    let (r, offset) = at(l.resource)?;
    let anon = if l.kind == D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX.0 as u32 {
        D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: l.footprint.Offset as u32 }
    } else {
        let mut footprint = l.footprint;
        footprint.Offset += offset;
        D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint }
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

/// A buffer that starts inside its host buffer copies as a region of its own width.
unsafe extern "system" fn copy_resource<T: List>(p: *mut Com<T>, dst: *mut c_void, src: *mut c_void) {
    let (Some((d, d_at)), Some((s, s_at))) = (at(dst), at(src)) else { return };
    // SAFETY: the title's resource pointer, checked above.
    let width = unsafe { downcast::<Resource>(dst) }.map_or(0, |r| r.inner.desc.Width);
    // SAFETY: live host resources.
    rec(p).record(|l| unsafe { if d_at == 0 && s_at == 0 { l.CopyResource(d, s) } else { l.CopyBufferRegion(d, d_at, s, s_at, width) } });
}

unsafe extern "system" fn copy_resource_x(p: *mut Com<GraphicsList>, dst: *mut c_void, src: *mut c_void, _flags: u32) {
    // SAFETY: the same shape without the flags.
    unsafe { copy_resource(p, dst, src) }
}

/// `SyncTopOfPipeX`/`SyncBottomOfPipeX(list, sync, control, address, size)`: the console's
/// explicit pipeline sync points, where later work waits for earlier work and its caches are
/// flushed or invalidated over a range. The host has no partial form, so each is a full barrier
/// between the work before and after it.
unsafe extern "system" fn sync_x(p: *mut Com<GraphicsList>, _sync: u32, _control: u32, _address: u64, _size: usize) {
    let b = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 { UAV: ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: ManuallyDrop::new(None) }) },
    };
    // SAFETY: a barrier on every UAV access, naming no resource.
    rec(p).record(|l| unsafe { l.ResourceBarrier(&[b]) });
}

fn query_heap<'a>(raw: *mut c_void) -> Option<&'a ID3D12QueryHeap> {
    // SAFETY: the title's query heap pointer.
    unsafe { downcast::<QueryHeap>(raw) }.map(|q| &q.inner.host)
}

unsafe extern "system" fn begin_query<T: List>(p: *mut Com<T>, heap: *mut c_void, kind: u32, index: u32) {
    let Some(h) = query_heap(heap) else { return };
    // SAFETY: a live host query heap.
    rec(p).record(|l| unsafe { l.BeginQuery(h, D3D12_QUERY_TYPE(kind as i32), index) });
}

unsafe extern "system" fn end_query<T: List>(p: *mut Com<T>, heap: *mut c_void, kind: u32, index: u32) {
    let Some(h) = query_heap(heap) else { return };
    // SAFETY: a live host query heap.
    rec(p).record(|l| unsafe { l.EndQuery(h, D3D12_QUERY_TYPE(kind as i32), index) });
}

/// `ResolveQueryData(heap, type, first, count, buffer, offset)`: the results as 64-bit values into
/// the title's buffer.
unsafe extern "system" fn resolve_query_data<T: List>(
    p: *mut Com<T>,
    heap: *mut c_void,
    kind: u32,
    first: u32,
    count: u32,
    dst: *mut c_void,
    dst_offset: u64,
) {
    let (Some(h), Some((d, d_at))) = (query_heap(heap), at(dst)) else { return };
    // SAFETY: a live host query heap and buffer.
    rec(p).record(|l| unsafe { l.ResolveQueryData(h, D3D12_QUERY_TYPE(kind as i32), first, count, d, d_at + dst_offset) });
}

fn queries<T: List>() -> [(&'static str, usize); 3] {
    [
        ("BeginQuery", begin_query::<T> as *const () as usize),
        ("EndQuery", end_query::<T> as *const () as usize),
        ("ResolveQueryData", resolve_query_data::<T> as *const () as usize),
    ]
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
        ("SyncTopOfPipeX", sync_x as *const () as usize),
        ("SyncBottomOfPipeX", sync_x as *const () as usize),
    ]
    .into_iter()
    .chain(queries::<GraphicsList>())
    .collect()
}

pub fn dma() -> Vec<(&'static str, usize)> {
    vec![
        ("ResourceBarrier", resource_barrier::<DmaList> as *const () as usize),
        ("CopyBufferRegion", copy_buffer_region::<DmaList> as *const () as usize),
        ("CopyTextureRegion", copy_texture_region::<DmaList> as *const () as usize),
        ("CopyResource", copy_resource::<DmaList> as *const () as usize),
    ]
    .into_iter()
    .chain(queries::<DmaList>())
    .collect()
}
