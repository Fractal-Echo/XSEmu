//! The list commands of Phase 5: barriers, render target and depth clears, and copies, on both
//! list classes. Each translates the console's arguments (its resource objects, its state values,
//! its view records) and records the host command on the title's thread.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::OnceLock;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::com::{Com, E_NOTIMPL, downcast};
use super::descriptors::{DSV, RTV, host_view};
use super::failures;
use super::fill::Transition;
use super::list::{DmaList, GraphicsList, List, Recorder};
use super::pageables::QueryHeap;
use super::resource::Resource;
use super::states;
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

fn rec<'a, T: List>(p: *mut Com<T>) -> &'a Recorder {
    // SAFETY: the table only reaches these functions through our lists of class `T`.
    unsafe { (*p).inner.rec() }
}

/// The host resource behind a title's resource pointer, borrowed for one recorded command (the
/// title keeps its resources alive until the GPU is done with them).
fn host<'a>(raw: *mut c_void) -> Option<&'a ID3D12Resource> {
    resource(raw).map(|r| &r.host)
}

/// The title's resource behind a pointer.
fn resource<'a>(raw: *mut c_void) -> Option<&'a Resource> {
    // SAFETY: the title's resource pointer.
    unsafe { downcast::<Resource>(raw) }.map(|r| &r.inner)
}

/// Every host resource behind a title's resource pointer: one, or one per run of a buffer on title
/// memory mapped out of order.
fn hosts<'a>(raw: *mut c_void) -> Vec<&'a ID3D12Resource> {
    resource(raw).map(Resource::hosts).unwrap_or_default()
}

/// Bytes `[dst_at, dst_at + bytes)` of `dst` from `[src_at, ..)` of `src` as host buffer copies,
/// split wherever either side moves to another host buffer.
fn buffer_copies<'a>(
    dst: &'a Resource,
    dst_at: u64,
    src: &'a Resource,
    src_at: u64,
    bytes: u64,
) -> Vec<(&'a ID3D12Resource, u64, &'a ID3D12Resource, u64, u64)> {
    let _scope = owner_scope(Owner::TitleGraphics);
    let mut out = Vec::new();
    let mut done = 0;
    for (d, d_off, d_len) in dst.pieces(dst_at, bytes) {
        let mut taken = 0;
        while taken < d_len {
            let Some(&(s, s_off, s_len)) = src.pieces(src_at + done, d_len - taken).first() else { return out };
            let n = s_len.min(d_len - taken);
            out.push((d, d_off + taken, s, s_off, n));
            taken += n;
            done += n;
        }
    }
    out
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

pub(super) fn barriers(count: u32, list: *const Barrier) -> Vec<D3D12_RESOURCE_BARRIER> {
    let _scope = owner_scope(Owner::TitleGraphics);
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
                let writable = resource(b.a).is_some_and(Resource::shader_writable);
                let map = if writable { states::host_buffer_state } else { states::host_state };
                let (before, after) = (map(b.before()), map(b.after()));
                if writable && states::shared_with_fixed_function(b.after()) {
                    failures::failed(
                        E_NOTIMPL,
                        "ID3D12GraphicsCommandList::ResourceBarrier (a writable buffer read by shaders and fixed-function units in one state)",
                        || format!("state {:#x}, kept as {after:#x}", b.after()),
                    );
                }
                if before == after {
                    // Two shader uses the host holds as one state still order the title's work: the second waits
                    // for the first's writes. The end of a split barrier stands for the whole.
                    let begin_only = flags.contains(D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY);
                    if writable && before == D3D12_RESOURCE_STATE_UNORDERED_ACCESS.0 as u32 && b.before() != b.after() && !begin_only {
                        for r in hosts(b.a) {
                            let anon =
                                D3D12_RESOURCE_BARRIER_0 { UAV: ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: borrow(r) }) };
                            out.push(D3D12_RESOURCE_BARRIER {
                                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                                Anonymous: anon,
                            });
                        }
                    }
                    continue;
                }
                for r in hosts(b.a) {
                    let anon = D3D12_RESOURCE_BARRIER_0 {
                        Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: borrow(r),
                            Subresource: b.subresource(),
                            StateBefore: D3D12_RESOURCE_STATES(before as i32),
                            StateAfter: D3D12_RESOURCE_STATES(after as i32),
                        }),
                    };
                    out.push(D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE(b.kind as i32), Flags: flags, Anonymous: anon });
                }
                continue;
            }
            D3D12_RESOURCE_BARRIER_TYPE_ALIASING => D3D12_RESOURCE_BARRIER_0 {
                Aliasing: ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: host(b.a).map(borrow).unwrap_or_default(),
                    pResourceAfter: host(b.b as *mut c_void).map(borrow).unwrap_or_default(),
                }),
            },
            D3D12_RESOURCE_BARRIER_TYPE_UAV if hosts(b.a).len() > 1 => {
                for r in hosts(b.a) {
                    let anon = D3D12_RESOURCE_BARRIER_0 { UAV: ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: borrow(r) }) };
                    out.push(D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE(b.kind as i32), Flags: flags, Anonymous: anon });
                }
                continue;
            }
            D3D12_RESOURCE_BARRIER_TYPE_UAV => D3D12_RESOURCE_BARRIER_0 {
                UAV: ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: host(b.a).map(borrow).unwrap_or_default() }),
            },
            _ => continue,
        };
        out.push(D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE(b.kind as i32), Flags: flags, Anonymous: anon });
    }
    out
}

/// The transitions among `list` that end on a texture filled from title memory, for its
/// [`Tracked`](super::fill::Tracked) state once the list is submitted.
fn filled_transitions(count: u32, list: *const Barrier) -> Vec<Transition> {
    if list.is_null() {
        return Vec::new();
    }
    // SAFETY: the title's array of `count` barriers.
    let list = unsafe { std::slice::from_raw_parts(list, count as usize) };
    let ends = list.iter().filter(|b| {
        D3D12_RESOURCE_BARRIER_TYPE(b.kind as i32) == D3D12_RESOURCE_BARRIER_TYPE_TRANSITION
            && !D3D12_RESOURCE_BARRIER_FLAGS(states::host_barrier_flags(b.flags) as i32).contains(D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY)
    });
    ends.filter_map(|b| {
        let r = resource(b.a).filter(|r| r.fill.is_some())?;
        let after = D3D12_RESOURCE_STATES(states::host_state(b.after()) as i32);
        Some(Transition { raw: b.a as u64, serial: r.serial, subresource: b.subresource(), after })
    })
    .collect()
}

/// `ResourceBarrier` returns the console's "barrier actions" (u64): none to report.
unsafe extern "system" fn resource_barrier<T: List>(p: *mut Com<T>, count: u32, list: *const Barrier) -> u64 {
    let _scope = owner_scope(Owner::TitleGraphics);
    let b = barriers(count, list);
    if !b.is_empty() {
        // SAFETY: barriers on live host resources.
        rec(p).record(|l| unsafe { l.ResourceBarrier(&b) });
        rec(p).transitions(filled_transitions(count, list));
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
    let (Some(d), Some(s)) = (resource(dst), resource(src)) else { return };
    let copies = buffer_copies(d, dst_offset, s, src_offset, bytes);
    rec(p).record(|l| {
        for &(d, d_at, s, s_at, n) in &copies {
            // SAFETY: live host buffers.
            unsafe { l.CopyBufferRegion(d, d_at, s, s_at, n) };
        }
    });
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
    let res = resource(l.resource)?;
    let (r, anon) = if l.kind == D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX.0 as u32 {
        (&res.host, D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: l.footprint.Offset as u32 })
    } else {
        let need = footprint_bytes(&l.footprint.Footprint);
        let pieces = res.pieces(l.footprint.Offset, need);
        if pieces.len() > 1 {
            failures::failed(E_NOTIMPL, "ID3D12GraphicsCommandList::CopyTextureRegion (a footprint across runs of title memory)", || {
                format!("buffer at {:#x}, footprint at {:#x}, {need:#x} bytes", res.address, l.footprint.Offset)
            });
            return None;
        }
        let (r, at, _) = *pieces.first()?;
        (r, D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: at, ..l.footprint } })
    };
    Some(D3D12_TEXTURE_COPY_LOCATION { pResource: borrow(r), Type: D3D12_TEXTURE_COPY_TYPE(l.kind as i32), Anonymous: anon })
}

/// The bytes a buffer footprint spans: every row of every slice, the last row only as wide as the
/// texture (rows of 4x4 blocks for block-compressed formats).
fn footprint_bytes(f: &D3D12_SUBRESOURCE_FOOTPRINT) -> u64 {
    let block = matches!(f.Format.0, 70..=84 | 94..=99);
    let (rows, columns) = if block { (f.Height.div_ceil(4), f.Width.div_ceil(4)) } else { (f.Height, f.Width) };
    let element = crate::formats::dxgi::format(f.Format.0 as u32).map_or(u64::from(f.RowPitch), |x| u64::from(x.bytes));
    let last = (u64::from(columns) * element).min(u64::from(f.RowPitch));
    (u64::from(rows) * u64::from(f.Depth)).saturating_sub(1) * u64::from(f.RowPitch) + last
}

/// The bytes one query of `kind` resolves to.
fn query_bytes(kind: u32) -> u64 {
    match kind {
        3 => 88,
        4..=7 => 16,
        _ => 8,
    }
}

/// The host's query type for a console one: the types the two share (occlusion, binary occlusion,
/// timestamp, pipeline statistics and the four stream-output streams). The console's predication
/// status has no host query.
fn host_query(method: &'static str, kind: u32) -> Option<D3D12_QUERY_TYPE> {
    if kind <= 7 {
        return Some(D3D12_QUERY_TYPE(kind as i32));
    }
    failures::failed(E_NOTIMPL, method, || format!("query type {kind}"));
    None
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
    let (Some(dr), Some(sr)) = (resource(dst), resource(src)) else { return };
    let (d, d_at, s, s_at) = (&dr.host, dr.offset, &sr.host, sr.offset);
    if d_at == 0 && s_at == 0 && dr.runs.is_empty() && sr.runs.is_empty() {
        // SAFETY: live host resources.
        rec(p).record(|l| unsafe { l.CopyResource(d, s) });
        return;
    }
    let copies = buffer_copies(dr, 0, sr, 0, dr.desc.Width);
    rec(p).record(|l| {
        for &(d, d_at, s, s_at, n) in &copies {
            // SAFETY: live host buffers.
            unsafe { l.CopyBufferRegion(d, d_at, s, s_at, n) };
        }
    });
}

unsafe extern "system" fn copy_resource_x(p: *mut Com<GraphicsList>, dst: *mut c_void, src: *mut c_void, _flags: u32) {
    // SAFETY: the same shape without the flags.
    unsafe { copy_resource(p, dst, src) }
}

/// `SyncTopOfPipeX`/`SyncBottomOfPipeX(list, sync, control, address, size)`: the console's
/// explicit pipeline sync points, where later work waits for earlier work and its caches are
/// written back or invalidated over a range. The host has no ranged form. With enhanced barriers,
/// each is a global barrier from all work to all work, `COMMON` access on both sides: every write
/// before it made visible to any access after it (access bits named one by one would depend on the
/// device's features, resolve ones on sampler feedback). Without them, it is the widest legacy
/// pair: every UAV access, and an aliasing barrier over every placed resource.
unsafe extern "system" fn sync_x(p: *mut Com<GraphicsList>, _sync: u32, _control: u32, _address: u64, _size: usize) {
    rec(p).record(|l| {
        if let Some(l7) = enhanced(l) {
            let global = D3D12_GLOBAL_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_ALL,
                SyncAfter: D3D12_BARRIER_SYNC_ALL,
                AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
            };
            let group = D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: &global },
            };
            // SAFETY: one global barrier, alive for the call.
            unsafe { l7.Barrier(&[group]) };
            return;
        }
        let uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: ManuallyDrop::new(None) }),
            },
        };
        let aliasing = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Aliasing: ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: ManuallyDrop::new(None),
                    pResourceAfter: ManuallyDrop::new(None),
                }),
            },
        };
        // SAFETY: barriers naming no resource.
        unsafe { l.ResourceBarrier(&[uav, aliasing]) };
    });
}

/// The list's enhanced-barrier interface, when the host's device supports enhanced barriers
/// (asked once per process).
fn enhanced(l: &ID3D12GraphicsCommandList) -> Option<ID3D12GraphicsCommandList7> {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    let supported = *SUPPORTED.get_or_init(|| {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: a valid list and out pointer.
        if unsafe { l.GetDevice(&mut device) }.is_err() {
            return false;
        }
        // SAFETY: a valid device and the feature's own structure.
        device.is_some_and(|d| {
            unsafe { d.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS12, (&raw mut o).cast(), size_of_val(&o) as u32) }.is_ok()
        }) && o.EnhancedBarriersSupported.as_bool()
    });
    if supported { l.cast().ok() } else { None }
}

fn query_heap<'a>(raw: *mut c_void) -> Option<&'a ID3D12QueryHeap> {
    // SAFETY: the title's query heap pointer.
    unsafe { downcast::<QueryHeap>(raw) }.map(|q| &q.inner.host)
}

unsafe extern "system" fn begin_query<T: List>(p: *mut Com<T>, heap: *mut c_void, kind: u32, index: u32) {
    let (Some(h), Some(kind)) = (query_heap(heap), host_query("ID3D12GraphicsCommandList::BeginQuery", kind)) else { return };
    // SAFETY: a live host query heap.
    rec(p).record(|l| unsafe { l.BeginQuery(h, kind, index) });
}

unsafe extern "system" fn end_query<T: List>(p: *mut Com<T>, heap: *mut c_void, kind: u32, index: u32) {
    let (Some(h), Some(kind)) = (query_heap(heap), host_query("ID3D12GraphicsCommandList::EndQuery", kind)) else { return };
    // SAFETY: a live host query heap.
    rec(p).record(|l| unsafe { l.EndQuery(h, kind, index) });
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
    let (Some(h), Some(res)) = (query_heap(heap), resource(dst)) else { return };
    let Some(host) = host_query("ID3D12GraphicsCommandList::ResolveQueryData", kind) else { return };
    let need = u64::from(count) * query_bytes(kind);
    let pieces = res.pieces(dst_offset, need.max(1));
    if pieces.len() > 1 {
        failures::failed(E_NOTIMPL, "ID3D12GraphicsCommandList::ResolveQueryData (results across runs of title memory)", || {
            format!("buffer at {:#x}, offset {dst_offset:#x}, {need:#x} bytes", res.address)
        });
        return;
    }
    let Some(&(d, d_at, _)) = pieces.first() else { return };
    // SAFETY: a live host query heap and buffer.
    rec(p).record(|l| unsafe { l.ResolveQueryData(h, host, first, count, d, d_at) });
}

/// `SetPredication(buffer, offset, op)`: draws and dispatches skip while the 64-bit value there is
/// zero (or not zero); a null buffer turns predication off.
unsafe extern "system" fn set_predication(p: *mut Com<GraphicsList>, buffer: *mut c_void, offset: u64, op: i32) {
    if buffer.is_null() {
        rec(p).record(|l| unsafe { l.SetPredication(None, 0, D3D12_PREDICATION_OP(op)) });
        return;
    }
    let Some(res) = resource(buffer) else { return };
    let Some(&(b, at, _)) = res.pieces(offset, 8).first() else { return };
    // SAFETY: a live host buffer.
    rec(p).record(|l| unsafe { l.SetPredication(b, at, D3D12_PREDICATION_OP(op)) });
}

/// `SetPerfectOcclusionQueriesX(enable)`: the host's occlusion counts are always exact.
unsafe extern "system" fn set_perfect_occlusion_queries_x(_: *mut Com<GraphicsList>, _: i32) {}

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
        ("SetPredication", set_predication as *const () as usize),
        ("SetPerfectOcclusionQueriesX", set_perfect_occlusion_queries_x as *const () as usize),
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
