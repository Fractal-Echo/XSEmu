//! Placed textures on title memory filled from the title's tiled bytes. A texture the title
//! samples lives in VRAM, laid out the host's way; the title wrote it into its own memory in the
//! console's layout. At the title's next submit after a texture is placed, its bytes are untiled
//! on the CPU into an upload buffer and copied into the host texture on the Core's own queue, which
//! every queue's submits wait for until it's done. Render targets, depth and UAV textures are GPU-only: their pages
//! are never read.

use std::ffi::c_void;
use std::sync::Mutex;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery};
use windows::core::Interface;
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use super::com::{ComPtr, E_INVALIDARG, E_NOTIMPL};
use super::failures;
use super::resource::{Resource, console_desc};
use super::states;
use super::untile::{self, Rows};
use crate::d3d;

const SITE: &str = "a placed texture's fill from title memory";

/// The flags of a texture only the GPU writes: render target, depth, unordered access.
const GPU_ONLY: u32 = 0x1 | 0x2 | 0x4;

/// Whether a texture placed with this console description is filled from its title memory.
pub fn filled(desc: &D3D12_RESOURCE_DESC) -> bool {
    desc.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER && desc.Flags.0 as u32 & GPU_ONLY == 0 && desc.SampleDesc.Count <= 1
}

struct Pending {
    raw: u64,
    serial: u64,
    state: D3D12_RESOURCE_STATES,
}

/// One submitted fill, held until the GPU is past it.
struct Flight {
    value: u64,
    _allocator: ID3D12CommandAllocator,
    _list: ID3D12GraphicsCommandList,
    _upload: ID3D12Resource,
    /// The textures it writes, alive until it's done even if the title releases them.
    _textures: Vec<ID3D12Resource>,
    _charge: Charge,
}

struct Host {
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    value: u64,
    flights: Vec<Flight>,
}

/// The device's textures waiting for their fill, and the queue that fills them.
#[derive(Default)]
pub struct Fills {
    pending: Mutex<Vec<Pending>>,
    host: Mutex<Option<Host>>,
}

impl Fills {
    /// Fills `r` at the next submit, from the host state it was made in.
    pub fn add(&self, r: &ComPtr<Resource>, state: D3D12_RESOURCE_STATES) {
        let _scope = owner_scope(Owner::TitleGraphics);
        let p = Pending { raw: r.as_raw() as u64, serial: r.inner.serial, state };
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).push(p);
    }

    /// Fills every texture placed since the last submit that is still alive, and retires the
    /// fills the GPU is past. Every submit, on any queue, waits for the fills still running: the
    /// fence and value to wait for, or none. The textures are taken under the queue's lock, so a
    /// submit on another queue meanwhile waits for this fill too.
    pub fn run(&self, device: &ID3D12Device) -> Option<(ID3D12Fence, u64)> {
        let _scope = owner_scope(Owner::TitleGraphics);
        let mut host = self.host.lock().unwrap_or_else(|e| e.into_inner());
        let pending = std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()));
        if host.is_none() && !pending.is_empty() {
            *host = Host::new(device).inspect_err(|e| eprintln!("xsemu-core: d3d12_xs: the texture fill queue: {e}")).ok();
        }
        let host = host.as_mut()?;
        host.retire();
        if !pending.is_empty() {
            let textures: Vec<_> = pending.iter().filter_map(|p| Some((Resource::live(p.raw, p.serial)?, p.state))).collect();
            if let Err(e) = host.fill(device, &textures) {
                eprintln!("xsemu-core: d3d12_xs: filling placed textures: {e}");
            }
        }
        // SAFETY: a valid fence.
        (unsafe { host.fence.GetCompletedValue() } < host.value).then(|| (host.fence.clone(), host.value))
    }
}

impl Host {
    fn new(device: &ID3D12Device) -> windows::core::Result<Host> {
        let desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() };
        // SAFETY: a valid device and descriptions.
        unsafe {
            Ok(Host {
                queue: device.CreateCommandQueue(&desc)?,
                fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                value: 0,
                flights: Vec::new(),
            })
        }
    }

    fn retire(&mut self) {
        // SAFETY: a valid fence.
        let done = unsafe { self.fence.GetCompletedValue() };
        self.flights.retain(|f| f.value > done);
    }

    /// Untiles `textures` into one upload buffer and copies them into their host textures.
    fn fill(&mut self, device: &ID3D12Device, textures: &[(ComPtr<Resource>, D3D12_RESOURCE_STATES)]) -> windows::core::Result<()> {
        let mut plans = Vec::new();
        let mut total = 0u64;
        for (r, state) in textures {
            let Some((surface, footprints)) = plan(device, &r.inner, total) else { continue };
            let last = footprints.last().map_or(0, |(f, rows)| f.Offset + u64::from(f.Footprint.RowPitch) * u64::from(rows.rows));
            total = last.next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT));
            plans.push((r, *state, surface, footprints));
        }
        if plans.is_empty() {
            return Ok(());
        }
        let upload = d3d::buffer(device, D3D12_HEAP_TYPE_UPLOAD, total, D3D12_RESOURCE_STATE_GENERIC_READ)?;
        let ram = charge(Owner::TitleGraphics, Domain::Ram, total);
        let mut at: *mut c_void = std::ptr::null_mut();
        // SAFETY: a new upload buffer, mapped whole.
        unsafe { upload.Map(0, None, Some(&mut at))? };
        // SAFETY: the mapping is `total` bytes and nothing else uses it until the copy is recorded.
        let out = unsafe { std::slice::from_raw_parts_mut(at.cast::<u8>(), total as usize) };
        for (r, _, surface, footprints) in &plans {
            // SAFETY: `plan` checked that the title's bytes under the texture are readable.
            let tiled = unsafe { std::slice::from_raw_parts(r.inner.address as *const u8, surface.size() as usize) };
            for (_, rows) in footprints {
                if !untile::untile(surface, tiled, rows, out) {
                    failures::failed(E_INVALIDARG, SITE, || format!("texture at {:#x}, {rows:?}", r.inner.address));
                }
            }
        }
        // SAFETY: as above.
        unsafe { upload.Unmap(0, None) };
        // SAFETY: a valid device; the list records only resources alive until its flight retires.
        let (allocator, list) = unsafe {
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            for (r, state, _, footprints) in &plans {
                let host = &r.inner.host;
                if *state != D3D12_RESOURCE_STATE_COPY_DEST {
                    list.ResourceBarrier(&[d3d::transition(host, *state, D3D12_RESOURCE_STATE_COPY_DEST)]);
                }
                for (i, (footprint, _)) in footprints.iter().enumerate() {
                    let dst = location(
                        host,
                        D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i as u32 },
                        D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    );
                    let src = location(
                        &upload,
                        D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
                        D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    );
                    list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                }
                if *state != D3D12_RESOURCE_STATE_COPY_DEST {
                    list.ResourceBarrier(&[d3d::transition(host, D3D12_RESOURCE_STATE_COPY_DEST, *state)]);
                }
            }
            list.Close()?;
            self.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
            self.value += 1;
            self.queue.Signal(&self.fence, self.value)?;
            (allocator, list)
        };
        let textures = plans.iter().map(|(r, ..)| r.inner.host.clone()).collect();
        self.flights.push(Flight {
            value: self.value,
            _allocator: allocator,
            _list: list,
            _upload: upload,
            _textures: textures,
            _charge: ram,
        });
        Ok(())
    }
}

/// A texture's console layout and each subresource's footprint in the upload buffer from `base`,
/// or none, the reason logged, when the Core can't fill it.
fn plan(
    device: &ID3D12Device,
    r: &Resource,
    base: u64,
) -> Option<(crate::formats::xg_layout::Surface, Vec<(D3D12_PLACED_SUBRESOURCE_FOOTPRINT, Rows)>)> {
    let surface = match states::texture_surface(console_desc(&r.desc)) {
        Ok(s) if untile::supported(&s) => s,
        Ok(_) => {
            failures::failed(E_NOTIMPL, SITE, || format!("texture at {:#x}: volumes, depth and multisampled", r.address));
            return None;
        }
        Err(hr) => {
            failures::failed(hr, SITE, || format!("texture at {:#x}: {:?}", r.address, console_desc(&r.desc)));
            return None;
        }
    };
    if !readable(r.address, surface.size()) {
        failures::failed(E_INVALIDARG, SITE, || format!("texture at {:#x}: {:#x} bytes not all committed", r.address, surface.size()));
        return None;
    }
    // SAFETY: a valid resource.
    let desc = unsafe { r.host.GetDesc() };
    let count = u32::from(desc.MipLevels) * u32::from(desc.DepthOrArraySize);
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count as usize];
    let mut rows = vec![0u32; count as usize];
    let mut row_bytes = vec![0u64; count as usize];
    // SAFETY: arrays of `count` entries each.
    unsafe {
        device.GetCopyableFootprints(
            &desc,
            0,
            count,
            base,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            Some(row_bytes.as_mut_ptr()),
            None,
        );
    }
    let mips = u32::from(desc.MipLevels);
    let each = (0..count as usize).map(|i| {
        let f = footprints[i];
        let r = Rows {
            mip: i as u32 % mips,
            slice: i as u32 / mips,
            offset: f.Offset as usize,
            pitch: f.Footprint.RowPitch as usize,
            rows: rows[i],
            row_bytes: row_bytes[i] as usize,
        };
        (f, r)
    });
    Some((surface, each.collect()))
}

/// Whether `[address, address + len)` is committed memory the Core can read.
fn readable(address: u64, len: u64) -> bool {
    let mut at = address;
    while at < address + len {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: a query on an address of this process.
        if unsafe { VirtualQuery(Some(at as *const c_void), &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0
            || info.State != MEM_COMMIT
            || info.Protect.0 & (PAGE_NOACCESS.0 | PAGE_GUARD.0) != 0
        {
            return false;
        }
        at = info.BaseAddress as u64 + info.RegionSize as u64;
    }
    true
}

fn location(r: &ID3D12Resource, anon: D3D12_TEXTURE_COPY_LOCATION_0, kind: D3D12_TEXTURE_COPY_TYPE) -> D3D12_TEXTURE_COPY_LOCATION {
    // SAFETY: a bitwise copy of the interface pointer without AddRef, never dropped as an owner;
    // the location is used while `r` is alive.
    D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(unsafe { std::mem::transmute_copy(r) })),
        Type: kind,
        Anonymous: anon,
    }
}
