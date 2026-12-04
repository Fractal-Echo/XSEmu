//! The console's enhanced barriers (`Barrier`, list slot 146) on the host's. The console's
//! groups, barriers and values are the PC's, except two layouts of its own: `PRESENT` is 31 (the
//! PC's is 0) and 32 is a generic read the compute queue can reach too. The Core makes and
//! transitions resources in legacy states, and the host takes enhanced barriers on textures only
//! in the common layout, so texture and buffer barriers become legacy ones through
//! `ResourceBarrier`'s path: a texture's the transition between its layouts' states, a buffer's
//! between the states its accesses need, each from `UNDEFINED` or no access the state its last
//! transition left it in, and a UAV barrier where both sides are unordered access. A texture
//! barrier with no resource is every texture: a global barrier, which is the host's enhanced one
//! where it has them and else the widest legacy pair. A texture filled from title memory takes its
//! new state, for the fills after.

use std::ffi::c_void;

use windows::Win32::Graphics::Direct3D12::*;
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use super::allocator::Kind;
use super::com::{Com, E_NOTIMPL};
use super::commands::{Barrier, barriers, buffer_states, enhanced, filled_transitions, for_queue, legacy_global, rec, resource};
use super::failures;
use super::list::GraphicsList;
use super::resource::Resource;
use super::states;

const SITE: &str = "ID3D12GraphicsCommandList::Barrier";

#[repr(C)]
pub struct Group {
    pub kind: u32,
    pub count: u32,
    pub barriers: *const c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Global {
    pub sync_before: u32,
    pub sync_after: u32,
    pub access_before: u32,
    pub access_after: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Texture {
    pub sync: Global,
    pub layout_before: u32,
    pub layout_after: u32,
    pub resource: *mut c_void,
    /// First mip (or subresource index, or all when `u32::MAX`), mips (0: one subresource by
    /// index), first array slice, slices, first plane, planes.
    pub range: [u32; 6],
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Buffer {
    pub sync: Global,
    pub resource: *mut c_void,
    pub offset: u64,
    pub size: u64,
}

const _: () = assert!(size_of::<Group>() == 16 && size_of::<Global>() == 16 && size_of::<Texture>() == 64 && size_of::<Buffer>() == 40);

const GLOBAL: u32 = 0;
const TEXTURE: u32 = 1;
const BUFFER: u32 = 2;
const UNDEFINED: u32 = u32::MAX;
/// The console's generic read, which its compute queue reaches too.
const GENERIC_READ: u32 = 32;

fn host_global(g: &Global) -> D3D12_GLOBAL_BARRIER {
    D3D12_GLOBAL_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC(g.sync_before as i32),
        SyncAfter: D3D12_BARRIER_SYNC(g.sync_after as i32),
        AccessBefore: D3D12_BARRIER_ACCESS(g.access_before as i32),
        AccessAfter: D3D12_BARRIER_ACCESS(g.access_after as i32),
    }
}

/// The subresource indices a texture barrier's range names in a texture of `mips` mips and
/// `slices` array slices; `None` for all of them.
pub fn subresources(range: [u32; 6], mips: u32, slices: u32) -> Option<Vec<u32>> {
    let [first, count, first_slice, slice_count, first_plane, planes] = range;
    if first == u32::MAX {
        return None;
    }
    if count == 0 {
        return Some(vec![first]);
    }
    let mut out = Vec::new();
    for plane in first_plane..first_plane + planes.max(1) {
        for slice in first_slice..first_slice + slice_count.max(1) {
            for mip in first..first + count {
                out.push(mip + slice * mips + plane * mips * slices);
            }
        }
    }
    Some(out)
}

/// The legacy state a buffer's accesses need.
pub fn state_of_access(access: u32) -> u32 {
    const MAP: [(D3D12_BARRIER_ACCESS, u32); 14] = [
        (D3D12_BARRIER_ACCESS_VERTEX_BUFFER, 0x1),
        (D3D12_BARRIER_ACCESS_CONSTANT_BUFFER, 0x1),
        (D3D12_BARRIER_ACCESS_INDEX_BUFFER, 0x2),
        (D3D12_BARRIER_ACCESS_RENDER_TARGET, 0x4),
        (D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, 0x8),
        (D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE, 0x10),
        (D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ, 0x20),
        (D3D12_BARRIER_ACCESS_SHADER_RESOURCE, 0x40 | 0x80),
        (D3D12_BARRIER_ACCESS_STREAM_OUTPUT, 0x100),
        (D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT, 0x200),
        (D3D12_BARRIER_ACCESS_COPY_DEST, 0x400),
        (D3D12_BARRIER_ACCESS_COPY_SOURCE, 0x800),
        (D3D12_BARRIER_ACCESS_RESOLVE_DEST, 0x1000),
        (D3D12_BARRIER_ACCESS_RESOLVE_SOURCE, 0x2000),
    ];
    MAP.iter().filter(|(a, _)| access & a.0 as u32 != 0).fold(0, |s, (_, state)| s | state)
}

const UNORDERED: u32 = 0x8;

/// A UAV barrier: the order between unordered accesses, which a transition between equal states
/// doesn't give.
fn uav(resource: *mut c_void) -> Barrier {
    Barrier { kind: 2, flags: 0, a: resource, b: 0, c: 0 }
}

/// The transitions of `subresources` (all when none) to `after`, each from `before`, or from the
/// state its last transition left it in when `before` is `None`; and a UAV barrier where both sides
/// are unordered access, which the transitions drop as no change.
fn legacy(r: &Resource, resource: *mut c_void, subresources: Option<Vec<u32>>, before: Option<u32>, after: u32) -> Vec<Barrier> {
    let each = r.states.each();
    let tracked = |i: u32| each.get(i as usize).copied().unwrap_or(0);
    let pairs: Vec<(u32, u32)> = match (subresources, before) {
        (None, Some(b)) => vec![(D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, b)],
        (None, None) if each.iter().all(|&s| s == each[0]) => vec![(D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, each[0])],
        (None, None) => (0..each.len() as u32).map(|i| (i, tracked(i))).collect(),
        (Some(list), b) => list.into_iter().map(|i| (i, b.unwrap_or_else(|| tracked(i)))).collect(),
    };
    let mut out: Vec<Barrier> = pairs.iter().map(|&(i, b)| Barrier::transition(resource, i, b, after)).collect();
    if after & UNORDERED != 0 && pairs.iter().any(|&(_, b)| b & UNORDERED != 0) {
        out.push(uav(resource));
    }
    out
}

/// A texture barrier as legacy ones, without the buffer-only reads a layout's state names, which
/// the host takes on a texture only as the whole of `GENERIC_READ`. The console's generic read is
/// `GENERIC_READ` after a direct list's barrier and `COMMON` after a compute list's, which a
/// compute queue may hold and a direct queue's reads promote from. From it, or from `UNDEFINED`,
/// each subresource starts from its tracked state. To `UNDEFINED`, the texture stays as it is, and
/// only unordered writes before it are ordered.
fn texture(t: &Texture, compute: bool) -> Vec<Barrier> {
    const BUFFER_ONLY: u32 = 0x1 | 0x2 | 0x200;
    let state = |layout: u32| match (compute, layout, states::state_of_layout(layout)) {
        (true, GENERIC_READ, _) => 0,
        (false, GENERIC_READ, _) => states::GENERIC_READ,
        (_, _, s) if s == states::GENERIC_READ => s,
        (_, _, s) => s & !BUFFER_ONLY,
    };
    let Some(r) = resource(t.resource) else { return Vec::new() };
    if t.layout_after == UNDEFINED {
        return if t.layout_before != UNDEFINED && state(t.layout_before) & UNORDERED != 0 { vec![uav(t.resource)] } else { Vec::new() };
    }
    let before = (t.layout_before != UNDEFINED && t.layout_before != GENERIC_READ).then(|| state(t.layout_before));
    let slices = if r.desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(r.desc.DepthOrArraySize) };
    let mips = u32::from(r.desc.MipLevels.max(1));
    legacy(r, t.resource, subresources(t.range, mips, slices), before, state(t.layout_after))
}

/// A buffer barrier as legacy ones. To no access, the buffer stays as it is, and only unordered
/// writes before it are ordered.
fn buffer(b: &Buffer) -> Vec<Barrier> {
    const NO_ACCESS: u32 = D3D12_BARRIER_ACCESS_NO_ACCESS.0 as u32;
    let Some(r) = resource(b.resource) else { return Vec::new() };
    if b.sync.access_after == NO_ACCESS {
        return if b.sync.access_before != NO_ACCESS && state_of_access(b.sync.access_before) & UNORDERED != 0 {
            vec![uav(b.resource)]
        } else {
            Vec::new()
        };
    }
    let before = (b.sync.access_before != NO_ACCESS).then(|| state_of_access(b.sync.access_before));
    legacy(r, b.resource, None, before, state_of_access(b.sync.access_after))
}

/// `Barrier(group count, groups)`.
unsafe extern "system" fn barrier(p: *mut Com<GraphicsList>, count: u32, groups: *const Group) {
    let _scope = owner_scope(Owner::GpuObjects);
    if count == 0 || groups.is_null() {
        return;
    }
    // SAFETY: the title's `count` groups.
    let groups = unsafe { std::slice::from_raw_parts(groups, count as usize) };
    let (mut globals, mut textures, mut buffers): (Vec<Global>, Vec<Texture>, Vec<Buffer>) = (Vec::new(), Vec::new(), Vec::new());
    for g in groups {
        if g.count == 0 || g.barriers.is_null() {
            continue;
        }
        let n = g.count as usize;
        // SAFETY (each arm): the group's `count` barriers of its type.
        match g.kind {
            GLOBAL => globals.extend_from_slice(unsafe { std::slice::from_raw_parts(g.barriers.cast::<Global>(), n) }),
            TEXTURE => {
                for t in unsafe { std::slice::from_raw_parts(g.barriers.cast::<Texture>(), n) } {
                    if t.resource.is_null() {
                        globals.push(t.sync);
                    } else if resource(t.resource).is_some() {
                        textures.push(*t);
                    }
                }
            }
            BUFFER => buffers.extend(
                unsafe { std::slice::from_raw_parts(g.barriers.cast::<Buffer>(), n) }.iter().filter(|b| resource(b.resource).is_some()),
            ),
            k => {
                failures::failed(E_NOTIMPL, SITE, || format!("a barrier group of type {k}"));
            }
        }
    }
    let kind = rec(p).kind;
    let compute = kind != Kind::Direct;
    let legacy: Vec<Barrier> = textures.iter().flat_map(|t| texture(t, compute)).chain(buffers.iter().flat_map(buffer)).collect();
    let filled = filled_transitions(legacy.len() as u32, legacy.as_ptr());
    let rec = rec(p);
    let noted = rec.record(|l| {
        if !globals.is_empty() {
            match enhanced(l) {
                Some(l7) => {
                    let g: Vec<D3D12_GLOBAL_BARRIER> = globals.iter().map(host_global).collect();
                    let group = D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_GLOBAL,
                        NumBarriers: g.len() as u32,
                        Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: g.as_ptr() },
                    };
                    // SAFETY: global barriers, alive for the call.
                    unsafe { l7.Barrier(&[group]) };
                }
                None => legacy_global(l),
            }
        }
        let mut host = barriers(legacy.len() as u32, legacy.as_ptr());
        for_queue(kind, &mut host);
        if !host.is_empty() {
            // SAFETY: barriers on live host resources.
            unsafe { l.ResourceBarrier(&host) };
        }
        buffer_states(kind, legacy.len() as u32, legacy.as_ptr())
    });
    rec.transitions(filled);
    rec.note_buffer_states(noted.unwrap_or_default());
}

pub fn graphics() -> Vec<(&'static str, usize)> {
    vec![("Barrier", barrier as *const () as usize)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_buffers_accesses_name_its_legacy_state() {
        let a = |x: D3D12_BARRIER_ACCESS| x.0 as u32;
        assert_eq!(state_of_access(a(D3D12_BARRIER_ACCESS_COMMON)), 0);
        assert_eq!(state_of_access(a(D3D12_BARRIER_ACCESS_SHADER_RESOURCE)), 0xc0);
        assert_eq!(state_of_access(a(D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT) | a(D3D12_BARRIER_ACCESS_SHADER_RESOURCE)), 0x2c0);
        assert_eq!(state_of_access(a(D3D12_BARRIER_ACCESS_COPY_DEST)), 0x400);
    }

    #[test]
    fn a_range_names_its_subresources_or_all() {
        assert_eq!(subresources([u32::MAX, 0, 0, 0, 0, 0], 4, 2), None);
        assert_eq!(subresources([5, 0, 0, 0, 0, 0], 4, 2), Some(vec![5]));
        assert_eq!(subresources([1, 2, 1, 1, 0, 1], 4, 2), Some(vec![5, 6]));
        assert_eq!(subresources([0, 1, 0, 2, 1, 1], 3, 2), Some(vec![6, 9]), "the second plane's two slices");
    }
}
