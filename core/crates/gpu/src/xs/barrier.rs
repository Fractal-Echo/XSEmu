//! The console's enhanced barriers (`Barrier`, list slot 146) on the host's. The console's
//! groups, barriers and values are the PC's, except two layouts of its own: `PRESENT` is 31 (the
//! PC's is 0) and 32 is a generic read the compute queue can reach too, the PC's `GENERIC_READ`.
//! A texture barrier with no resource is every texture: a global barrier. Where the host has
//! enhanced barriers they are recorded as they are, each title resource as its host ones; else as
//! legacy barriers: a global one as the widest pair, a buffer's as UAV barriers on its host
//! buffers, a texture's as the transition between its layouts' states. A texture filled from title
//! memory takes its new state either way, for the fills after.

use std::ffi::c_void;

use windows::Win32::Graphics::Direct3D12::*;
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use super::com::{Com, E_NOTIMPL};
use super::commands::{Barrier, barriers, borrow, enhanced, filled_transitions, hosts, legacy_global, rec, resource};
use super::failures;
use super::list::GraphicsList;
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

/// The host's layout for the console's.
pub fn host_layout(layout: u32) -> D3D12_BARRIER_LAYOUT {
    D3D12_BARRIER_LAYOUT(match layout {
        31 => D3D12_BARRIER_LAYOUT_PRESENT.0,
        32 => D3D12_BARRIER_LAYOUT_GENERIC_READ.0,
        l => l as i32,
    })
}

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

/// A texture barrier as the console's legacy transitions, one per subresource it names (or all);
/// none from `UNDEFINED`, whose state the legacy barriers can't name.
fn transitions(t: &Texture) -> Vec<Barrier> {
    let Some(r) = super::commands::resource(t.resource) else { return Vec::new() };
    if t.layout_before == UNDEFINED || t.layout_after == UNDEFINED {
        return Vec::new();
    }
    let (before, after) = (states::state_of_layout(t.layout_before), states::state_of_layout(t.layout_after));
    let slices = if r.desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(r.desc.DepthOrArraySize) };
    let mips = u32::from(r.desc.MipLevels.max(1));
    match subresources(t.range, mips, slices) {
        None => vec![Barrier::transition(t.resource, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, before, after)],
        Some(list) => list.into_iter().map(|i| Barrier::transition(t.resource, i, before, after)).collect(),
    }
}

/// `Barrier(group count, groups)`.
unsafe extern "system" fn barrier(p: *mut Com<GraphicsList>, count: u32, groups: *const Group) {
    let _scope = owner_scope(Owner::TitleGraphics);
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
    let legacy: Vec<Barrier> = textures.iter().flat_map(transitions).collect();
    let rec = rec(p);
    rec.record(|l| {
        if let Some(l7) = enhanced(l) {
            let g: Vec<D3D12_GLOBAL_BARRIER> = globals.iter().map(host_global).collect();
            let t: Vec<D3D12_TEXTURE_BARRIER> = textures
                .iter()
                .filter_map(|t| {
                    let host = *hosts(t.resource).first()?;
                    let [a, b, c, d, e, f] = t.range;
                    Some(D3D12_TEXTURE_BARRIER {
                        SyncBefore: D3D12_BARRIER_SYNC(t.sync.sync_before as i32),
                        SyncAfter: D3D12_BARRIER_SYNC(t.sync.sync_after as i32),
                        AccessBefore: D3D12_BARRIER_ACCESS(t.sync.access_before as i32),
                        AccessAfter: D3D12_BARRIER_ACCESS(t.sync.access_after as i32),
                        LayoutBefore: host_layout(t.layout_before),
                        LayoutAfter: host_layout(t.layout_after),
                        pResource: borrow(host),
                        Subresources: D3D12_BARRIER_SUBRESOURCE_RANGE {
                            IndexOrFirstMipLevel: a,
                            NumMipLevels: b,
                            FirstArraySlice: c,
                            NumArraySlices: d,
                            FirstPlane: e,
                            NumPlanes: f,
                        },
                        Flags: D3D12_TEXTURE_BARRIER_FLAGS(t.flags as i32),
                    })
                })
                .collect();
            let b: Vec<D3D12_BUFFER_BARRIER> = buffers
                .iter()
                .flat_map(|b| {
                    let g = host_global(&b.sync);
                    hosts(b.resource).into_iter().map(move |h| D3D12_BUFFER_BARRIER {
                        SyncBefore: g.SyncBefore,
                        SyncAfter: g.SyncAfter,
                        AccessBefore: g.AccessBefore,
                        AccessAfter: g.AccessAfter,
                        pResource: borrow(h),
                        Offset: 0,
                        Size: u64::MAX,
                    })
                })
                .collect();
            let mut out = Vec::new();
            if !g.is_empty() {
                out.push(D3D12_BARRIER_GROUP {
                    Type: D3D12_BARRIER_TYPE_GLOBAL,
                    NumBarriers: g.len() as u32,
                    Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: g.as_ptr() },
                });
            }
            if !t.is_empty() {
                out.push(D3D12_BARRIER_GROUP {
                    Type: D3D12_BARRIER_TYPE_TEXTURE,
                    NumBarriers: t.len() as u32,
                    Anonymous: D3D12_BARRIER_GROUP_0 { pTextureBarriers: t.as_ptr() },
                });
            }
            if !b.is_empty() {
                out.push(D3D12_BARRIER_GROUP {
                    Type: D3D12_BARRIER_TYPE_BUFFER,
                    NumBarriers: b.len() as u32,
                    Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: b.as_ptr() },
                });
            }
            if !out.is_empty() {
                // SAFETY: barriers on live host resources, alive for the call.
                unsafe { l7.Barrier(&out) };
            }
            return;
        }
        if !globals.is_empty() {
            legacy_global(l);
        }
        let mut list = legacy.clone();
        list.extend(buffers.iter().map(|b| Barrier { kind: 2, flags: 0, a: b.resource, b: 0, c: 0 }));
        let host = barriers(list.len() as u32, list.as_ptr());
        if !host.is_empty() {
            // SAFETY: barriers on live host resources.
            unsafe { l.ResourceBarrier(&host) };
        }
        if textures.iter().any(|t| t.layout_before == UNDEFINED && t.layout_after != UNDEFINED) {
            failures::failed(E_NOTIMPL, "ID3D12GraphicsCommandList::Barrier (from UNDEFINED, on a host without enhanced barriers)", || {
                format!("{} texture barriers", textures.len())
            });
        }
    });
    rec.transitions(filled_transitions(legacy.len() as u32, legacy.as_ptr()));
}

pub fn graphics() -> Vec<(&'static str, usize)> {
    vec![("Barrier", barrier as *const () as usize)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_names_its_subresources_or_all() {
        assert_eq!(subresources([u32::MAX, 0, 0, 0, 0, 0], 4, 2), None);
        assert_eq!(subresources([5, 0, 0, 0, 0, 0], 4, 2), Some(vec![5]));
        assert_eq!(subresources([1, 2, 1, 1, 0, 1], 4, 2), Some(vec![5, 6]));
        assert_eq!(subresources([0, 1, 0, 2, 1, 1], 3, 2), Some(vec![6, 9]), "the second plane's two slices");
    }

    #[test]
    fn the_consoles_own_layouts_are_the_hosts() {
        assert_eq!(host_layout(31), D3D12_BARRIER_LAYOUT_PRESENT);
        assert_eq!(host_layout(32), D3D12_BARRIER_LAYOUT_GENERIC_READ);
        assert_eq!(host_layout(2), D3D12_BARRIER_LAYOUT_RENDER_TARGET);
    }
}
