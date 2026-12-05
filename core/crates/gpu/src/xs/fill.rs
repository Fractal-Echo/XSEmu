//! Placed textures on title memory filled from the title's tiled bytes. A texture the title
//! samples lives in VRAM, laid out the host's way; the title wrote it into its own memory in the
//! console's layout. At the title's next submit after a texture is placed, and after any submit
//! that follows a write to its pages (`xsemu_memory::watch`), its bytes are untiled on the CPU into
//! an upload buffer and copied into the host texture on the Core's own queue, which every queue's
//! submits wait for until it's done. The copy starts from the state the title's submitted
//! transitions left each subresource in ([`Tracked`]) and puts it back. A volume's subresources are its mips, each
//! untiled slice by slice. Render targets, depth and UAV textures are GPU-only: their pages are never read.

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::ops::Range;
use std::sync::{Arc, Mutex, Weak};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery};
use windows::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::Interface;
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use super::com::{ComPtr, E_INVALIDARG, E_NOTIMPL};
use super::failures;
use super::resource::{Resource, console_desc};
use super::states;
use super::tiles::{Cover, Tiles};
use super::untile::{self, Rows};
use crate::d3d;
use crate::formats::xg_layout::Surface;

/// The host's page, the unit the write tracking reports.
const PAGE: u64 = 0x1000;

const SITE: &str = "a placed texture's fill from title memory";

/// The flags of a texture only the GPU writes: render target, depth, unordered access.
const GPU_ONLY: u32 = 0x1 | 0x2 | 0x4;

/// Whether a texture placed with this console description is filled from its title memory and the Core can untile
/// it, so its host texture can take memory a subresource at a time as its pages are mapped.
pub fn fillable(desc: &D3D12_RESOURCE_DESC) -> bool {
    filled(desc) && states::texture_surface(console_desc(desc)).is_ok_and(|s| s.size() != 0 && untile::supported(&s))
}

/// A texture's layout as a number: equal for the same description.
fn layout(d: &D3D12_RESOURCE_DESC) -> u64 {
    let fields = [
        d.Dimension.0 as u64,
        d.Alignment,
        d.Width,
        u64::from(d.Height),
        u64::from(d.DepthOrArraySize),
        u64::from(d.MipLevels),
        d.Format.0 as u64,
        u64::from(d.SampleDesc.Count),
        u64::from(d.SampleDesc.Quality),
        d.Layout.0 as u64,
        d.Flags.0 as u64,
    ];
    fields.iter().fold(0xcbf2_9ce4_8422_2325, |h, &f| (h ^ f).wrapping_mul(0x0100_0000_01b3))
}

/// Whether a texture placed with this console description is filled from its title memory.
pub fn filled(desc: &D3D12_RESOURCE_DESC) -> bool {
    desc.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER && desc.Flags.0 as u32 & GPU_ONLY == 0 && desc.SampleDesc.Count <= 1
}

#[derive(Clone, Copy)]
struct Pending {
    raw: u64,
    serial: u64,
    /// Its watched bytes, `[address, address + bytes)`.
    address: u64,
    bytes: u64,
}

/// A filled texture's watched bytes, and each subresource's host state after the work submitted
/// so far.
pub struct Tracked {
    pub bytes: u64,
    /// Whether the Core can untile it: the layout library lays it out and the untiler reads that layout. A texture
    /// it can't is still tracked, its fill refused by name at the submit.
    pub fillable: bool,
    states: Mutex<Vec<D3D12_RESOURCE_STATES>>,
}

impl Tracked {
    /// For a texture placed with console description `desc` on title memory, made in `state`
    /// with `subresources` subresources; its pages are watched for writes until it's dropped.
    pub fn new(desc: &D3D12_RESOURCE_DESC, address: u64, subresources: u32, state: D3D12_RESOURCE_STATES) -> Option<Tracked> {
        if !filled(desc) {
            if desc.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER && desc.Flags.0 as u32 & GPU_ONLY == 0 {
                failures::failed(E_NOTIMPL, SITE, || {
                    format!("texture at {address:#x}: {} samples, which the host can't copy texels into", desc.SampleDesc.Count)
                });
            }
            return None;
        }
        let _scope = owner_scope(Owner::GpuObjects);
        let surface = states::texture_surface(console_desc(desc)).ok();
        let bytes = surface.as_ref().map_or(0, |s| s.size());
        if bytes != 0 {
            xsemu_memory::watch::arm(address, bytes);
        }
        let fillable = bytes != 0 && surface.as_ref().is_some_and(super::untile::supported);
        Some(Tracked { bytes, fillable, states: Mutex::new(vec![state; subresources as usize]) })
    }

    /// A transition submitted: `subresource`, or every one, is now in `after`.
    pub fn set(&self, subresource: u32, after: D3D12_RESOURCE_STATES) {
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        if subresource == D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES {
            states.fill(after);
        } else if let Some(s) = states.get_mut(subresource as usize) {
            *s = after;
        }
    }

    fn states(&self) -> Vec<D3D12_RESOURCE_STATES> {
        self.states.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// A transition of a filled texture recorded in a list, applied to its [`Tracked`] when the list is
/// submitted.
pub struct Transition {
    pub raw: u64,
    pub serial: u64,
    pub subresource: u32,
    pub after: D3D12_RESOURCE_STATES,
}

impl Transition {
    pub fn apply(&self) {
        if let Some(r) = Resource::live(self.raw, self.serial)
            && let Some(t) = &r.inner.fill
        {
            t.set(self.subresource, self.after);
        }
    }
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
    tiles: Arc<Tiles>,
}

/// Which subresources of a texture a fill writes.
enum Want {
    /// Every one: a texture just placed.
    All,
    /// Those these written pages hold.
    Written(Vec<u64>),
    /// Those these pages hold that have no tiles: a texture newer ones were over till now.
    Bare(Vec<u64>),
    /// Those these pages hold that have no tiles, whatever was placed over them since: a texture a view or a copy
    /// recorded before the submit uses.
    Used(Vec<u64>),
}

/// Each device's pages written since its last submit. The write watch is the process's, and a submit on any device
/// drains it, so what one device takes is kept here for every other one.
static WRITTEN: Mutex<Vec<Weak<Mutex<BTreeSet<u64>>>>> = Mutex::new(Vec::new());

/// The device's textures waiting for their fill, and the queue that fills them.
pub struct Fills {
    pending: Mutex<Vec<Pending>>,
    /// Filled textures, whose pages are watched, and those waiting for their first fill, in the order of their last use.
    watched: Mutex<Cover<Pending>>,
    /// Textures with the bytes of theirs no newer texture is over any more, filled where they have no tiles, and
    /// whether a view or a copy uses them.
    bare: Mutex<Vec<(Pending, Range<u64>, bool)>>,
    host: Mutex<Option<Host>>,
    /// The tile heaps of placed textures made reserved ([`tiles`](super::tiles)), mapped on the fill queue.
    pub tiles: Arc<Tiles>,
    /// Pages written since this device's last submit that another device's submit took from the write watch.
    written: Arc<Mutex<BTreeSet<u64>>>,
}

impl Default for Fills {
    fn default() -> Fills {
        let written = Arc::default();
        WRITTEN.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(&written));
        Fills {
            pending: Mutex::default(),
            watched: Mutex::default(),
            bare: Mutex::default(),
            host: Mutex::default(),
            tiles: Arc::default(),
            written,
        }
    }
}

impl Fills {
    /// Every page written since this device's last submit: those still in the write watch, taken for every device in
    /// the same step, and those another device took meanwhile.
    fn take_written(&self) -> BTreeSet<u64> {
        let mut all = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
        let taken = super::descriptors::take_all_written();
        all.retain(|w| {
            let Some(other) = w.upgrade() else { return false };
            if !Arc::ptr_eq(&other, &self.written) && !taken.is_empty() {
                other.lock().unwrap_or_else(|e| e.into_inner()).extend(&taken);
            }
            true
        });
        let mut pages = std::mem::take(&mut *self.written.lock().unwrap_or_else(|e| e.into_inner()));
        pages.extend(taken);
        pages
    }

    /// Fills `r` at the next submit, and again after each write to its pages.
    pub fn add(&self, r: &ComPtr<Resource>) {
        let _scope = owner_scope(Owner::GpuObjects);
        let bytes = r.inner.fill.as_ref().map_or(0, |t| t.bytes);
        let p = Pending { raw: r.as_raw() as u64, serial: r.inner.serial, address: r.inner.address, bytes };
        self.watched.lock().unwrap_or_else(|e| e.into_inner()).insert(p.address, p.bytes, p.serial, layout(&r.inner.desc), p);
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).push(p);
    }

    /// Gives subresources `subresources` (all of them when none) of `r`, a reserved texture, their tiles before a
    /// copy recorded now writes them: on the fill queue, which the copy's submit waits for.
    pub fn map_for_copy(&self, device: &ID3D12Device, r: &Resource, subresources: Option<&[u32]>) {
        let Some(reserved) = r.reserved() else { return };
        let _scope = owner_scope(Owner::GpuObjects);
        self.touch(r);
        let mut host = self.host.lock().unwrap_or_else(|e| e.into_inner());
        if host.is_none() {
            *host = Host::new(device, &self.tiles).inspect_err(|e| eprintln!("xsemu-core: d3d12_xs: the texture fill queue: {e}")).ok();
        }
        let Some(host) = host.as_mut() else { return };
        let all: Vec<u32> = (0..reserved.subresources()).collect();
        let mut took = false;
        for &i in subresources.unwrap_or(&all) {
            match reserved.map(device, &host.queue, &r.host, i) {
                Ok(t) => took |= t,
                Err(e) => {
                    _ = failures::failed_each(e.code().0, SITE, "a reserved texture's tiles", || {
                        format!("texture at {:#x}: {e}", r.address)
                    });
                }
            }
        }
        if took || self.tiles.pending() {
            host.value += 1;
            // SAFETY: a valid queue and fence.
            if unsafe { host.queue.Signal(&host.fence, host.value) }.is_ok() {
                self.tiles.signalled(host.value);
            }
        }
    }

    /// A filled texture over `[address, address + bytes)` is gone: the older textures it was over take tiles again
    /// where their pages are mapped, at the next submit.
    pub fn forget(&self, address: u64, bytes: u64, serial: u64) {
        let _scope = owner_scope(Owner::GpuObjects);
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).retain(|p| p.serial != serial);
        let under = self.watched.lock().unwrap_or_else(|e| e.into_inner()).remove(address, bytes, serial);
        if !under.is_empty() {
            self.bare.lock().unwrap_or_else(|e| e.into_inner()).extend(under.into_iter().map(|(p, bytes)| (p, bytes, false)));
        }
    }

    /// A view or a copy uses `r` again: it's used after every other texture, and where newer ones were over it, it
    /// takes tiles again at the next submit, filled from its pages.
    pub fn touch(&self, r: &Resource) {
        let _scope = owner_scope(Owner::GpuObjects);
        let Some(t) = &r.fill else { return };
        let Some(p) = self.watched.lock().unwrap_or_else(|e| e.into_inner()).touch(r.address, t.bytes, r.serial) else { return };
        if r.reserved().is_none() {
            return;
        }
        self.bare.lock().unwrap_or_else(|e| e.into_inner()).push((p, r.address..r.address + t.bytes, true));
    }

    /// Fills every texture placed since the last submit and every one whose pages were written
    /// since, and retires the fills the GPU is past. Every submit, on any queue, waits for the fills still running: the
    /// fence and value to wait for, or none. The textures are taken under the queue's lock, so a
    /// submit on another queue meanwhile waits for this fill too.
    pub fn run(&self, device: &ID3D12Device) -> Option<(ID3D12Fence, u64)> {
        let _scope = owner_scope(Owner::GpuObjects);
        let mut host = self.host.lock().unwrap_or_else(|e| e.into_inner());
        let started = std::time::Instant::now();
        let fresh = std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()));
        // Every page written under any watched texture, taken once for all of them: textures can
        // share pages. A fresh texture's fill reads every page, so writes until now are in it.
        let pages = self.take_written();
        let under = |p: &Pending| pages.range(p.address.saturating_sub(PAGE - 1)..p.address + p.bytes);
        let mut due: Vec<(ComPtr<Resource>, Want)> =
            fresh.iter().filter_map(|p| Resource::live(p.raw, p.serial)).map(|r| (r, Want::All)).collect();
        if !pages.is_empty() {
            // Picked out first: a texture the title releases meanwhile drops here, and its drop takes the lock.
            let written: Vec<Pending> = self
                .watched
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .each()
                .map(|(_, p)| p)
                .filter(|p| under(p).next().is_some())
                .collect();
            for p in &written {
                if !due.iter().any(|(d, _)| d.inner.serial == p.serial)
                    && let Some(r) = Resource::live(p.raw, p.serial)
                {
                    due.push((r, Want::Written(under(p).copied().collect())));
                }
            }
        }
        let bare = std::mem::take(&mut *self.bare.lock().unwrap_or_else(|e| e.into_inner()));
        for (p, bytes, used) in bare {
            let Some(r) = Resource::live(p.raw, p.serial) else { continue };
            let Some(reserved) = r.inner.reserved() else { continue };
            if (0..reserved.subresources()).all(|i| reserved.packed(i) || reserved.mapped(i)) {
                continue;
            }
            let pages = (bytes.start & !(PAGE - 1)..bytes.end).step_by(PAGE as usize).collect();
            due.push((r, if used { Want::Used(pages) } else { Want::Bare(pages) }));
        }
        let mut counted = Counted { started, taking: started.elapsed(), textures: 0, pages: pages.len() as u64 };
        if host.is_none() && !due.is_empty() {
            *host = Host::new(device, &self.tiles).inspect_err(|e| eprintln!("xsemu-core: d3d12_xs: the texture fill queue: {e}")).ok();
        }
        let host = host.as_mut()?;
        host.retire();
        // SAFETY: a valid fence.
        self.tiles.sweep(unsafe { host.fence.GetCompletedValue() });
        if !due.is_empty() {
            let f0 = diag_faults();
            match host.fill(device, &due, &self.watched) {
                Ok(()) => counted.textures = due.len() as u64,
                Err(e) => eprintln!("xsemu-core: d3d12_xs: filling placed textures: {e}"),
            }
            DIAG_FILL_FAULTS.fetch_add(diag_faults() - f0, std::sync::atomic::Ordering::Relaxed);
        }
        diag_report();
        drop(counted);
        // SAFETY: a valid fence.
        (unsafe { host.fence.GetCompletedValue() } < host.value).then(|| (host.fence.clone(), host.value))
    }
}

/// A submit's fill work, added to `gpu.activity` when it ends, however it ends.
struct Counted {
    started: std::time::Instant,
    taking: std::time::Duration,
    textures: u64,
    pages: u64,
}

impl Drop for Counted {
    fn drop(&mut self) {
        use super::activity::{Count, add};
        add(Count::Filled, self.textures);
        add(Count::FillPages, self.pages);
        add(Count::FillTakeUs, self.taking.as_micros() as u64);
        add(Count::FillUs, self.started.elapsed().as_micros() as u64);
    }
}

impl Host {
    fn new(device: &ID3D12Device, tiles: &Arc<Tiles>) -> windows::core::Result<Host> {
        let desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() };
        // SAFETY: a valid device and descriptions.
        unsafe {
            Ok(Host {
                queue: device.CreateCommandQueue(&desc)?,
                fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                value: 0,
                flights: Vec::new(),
                tiles: tiles.clone(),
            })
        }
    }

    fn retire(&mut self) {
        // SAFETY: a valid fence.
        let done = unsafe { self.fence.GetCompletedValue() };
        self.flights.retain(|f| f.value > done);
    }

    /// Untiles `textures` into one upload buffer and copies them into their host textures, the subresources each
    /// one wants; `watched` says which bytes of theirs newer textures are over.
    fn fill(
        &mut self,
        device: &ID3D12Device,
        textures: &[(ComPtr<Resource>, Want)],
        watched: &Mutex<Cover<Pending>>,
    ) -> windows::core::Result<()> {
        let mut plans = Vec::new();
        let mut total = 0u64;
        for (r, want) in textures {
            let Some(tracked) = &r.inner.fill else { continue };
            let res = &r.inner;
            let covered = |bytes: Range<u64>| {
                watched.lock().unwrap_or_else(|e| e.into_inner()).covered(res.address, tracked.bytes, res.serial, bytes)
            };
            let Some((surface, footprints, end)) = plan(device, &self.queue, res, want, &covered, total) else { continue };
            if footprints.is_empty() {
                continue;
            }
            total = end;
            plans.push((r, tracked.states(), surface, footprints));
        }
        if plans.is_empty() {
            if self.tiles.pending() {
                self.value += 1;
                // SAFETY: a valid queue and fence.
                unsafe { self.queue.Signal(&self.fence, self.value)? };
                self.tiles.signalled(self.value);
            }
            return Ok(());
        }
        let upload = d3d::buffer(device, D3D12_HEAP_TYPE_UPLOAD, total, D3D12_RESOURCE_STATE_GENERIC_READ)?;
        let ram = charge(Owner::GpuStaging, Domain::Ram, total);
        let mut at: *mut c_void = std::ptr::null_mut();
        // SAFETY: a new upload buffer, mapped whole.
        unsafe { upload.Map(0, None, Some(&mut at))? };
        // SAFETY: the mapping is `total` bytes and nothing else uses it until the copy is recorded.
        let out = unsafe { std::slice::from_raw_parts_mut(at.cast::<u8>(), total as usize) };
        #[cfg(test)]
        between_plan_and_untile(plans.iter().map(|(r, ..)| r.inner.address));
        let untiling = std::time::Instant::now();
        for (r, _, surface, footprints) in &plans {
            let whole = 0..surface.size();
            let volume = r.inner.desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
            let spans: Vec<Range<u64>> = footprints
                .iter()
                .map(|(_, _, rows)| if volume { None } else { span(surface, rows.slice, rows.mip) }.unwrap_or(whole.clone()))
                .collect();
            let copy = readable_spans(r.inner.address, surface.size(), spans);
            for (_, _, rows) in footprints {
                if !untile::untile(surface, &copy, rows, out) {
                    failures::failed(E_INVALIDARG, SITE, || format!("texture at {:#x}, {rows:?}", r.inner.address));
                }
            }
        }
        super::activity::add(super::activity::Count::FillUntileUs, untiling.elapsed().as_micros() as u64);
        // SAFETY: as above.
        unsafe { upload.Unmap(0, None) };
        // SAFETY: a valid device; the list records only resources alive until its flight retires.
        let (allocator, list) = unsafe {
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            for (r, states, _, footprints) in &plans {
                let host = &r.inner.host;
                let subresources: Vec<u32> = footprints.iter().map(|(i, ..)| *i).collect();
                let to = transitions(host, states, &subresources, true);
                if !to.is_empty() {
                    list.ResourceBarrier(&to);
                }
                for (i, footprint, _) in footprints {
                    let dst =
                        location(host, D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: *i }, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX);
                    let src = location(
                        &upload,
                        D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
                        D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    );
                    list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                }
                let back = transitions(host, states, &subresources, false);
                if !back.is_empty() {
                    list.ResourceBarrier(&back);
                }
            }
            list.Close()?;
            self.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
            self.value += 1;
            self.queue.Signal(&self.fence, self.value)?;
            self.tiles.signalled(self.value);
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

/// A texture's console layout and the footprints in the upload buffer, from `base`, of the
/// subresources to fill: each one's index, footprint and rows; then where the next texture's
/// start; and whether every byte under it is readable. The subresources it `want`s; of a reserved texture, only
/// those with a page mapped, and, unless it is `Used`, not those whose bytes are all `covered` by newer textures, which give their tiles
/// back. None, the reason logged, when the Core can't fill it.
#[allow(clippy::type_complexity)]
fn plan(
    device: &ID3D12Device,
    queue: &ID3D12CommandQueue,
    r: &Resource,
    want: &Want,
    covered: &dyn Fn(Range<u64>) -> bool,
    base: u64,
) -> Option<(Surface, Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, Rows)>, u64)> {
    let (pages, bare, used) = match want {
        Want::All => (None, false, false),
        Want::Written(p) => (Some(&p[..]), false, false),
        Want::Bare(p) => (Some(&p[..]), true, false),
        Want::Used(p) => (Some(&p[..]), true, true),
    };
    let surface = match states::texture_surface(console_desc(&r.desc)) {
        Ok(s) if untile::supported(&s) => s,
        Ok(_) => {
            let d = &r.desc;
            failures::failed(E_NOTIMPL, SITE, || {
                format!(
                    "texture at {:#x} (dimension {}, format {}, {} samples, flags {:#x}): untiling depth and multisampled textures",
                    r.address, d.Dimension.0, d.Format.0, d.SampleDesc.Count, d.Flags.0
                )
            });
            return None;
        }
        Err(hr) => {
            failures::failed(hr, SITE, || format!("texture at {:#x}: {:?}", r.address, console_desc(&r.desc)));
            return None;
        }
    };
    xsemu_memory::commit::range(r.address, surface.size());
    // SAFETY: a valid resource.
    let desc = unsafe { r.host.GetDesc() };
    let mips = u32::from(desc.MipLevels);
    let volume = desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    let count = if volume { mips } else { mips * u32::from(desc.DepthOrArraySize) };
    let mut end = base;
    let mut each = Vec::new();
    for i in 0..count {
        let (mip, slice) = (i % mips, i / mips);
        if let Some(pages) = pages
            && let Some(span) = if volume { Some(0..surface.size()) } else { span(&surface, slice, mip) }
            && !pages.iter().any(|&p| p < r.address + span.end && p + PAGE > r.address + span.start)
        {
            continue;
        }
        if let Some(reserved) = r.reserved() {
            if bare && reserved.mapped(i) {
                continue;
            }
            let span = if volume { Some(0..surface.size()) } else { span(&surface, slice, mip) };
            let over = !used && !reserved.packed(i) && span.as_ref().is_some_and(|s| covered(r.address + s.start..r.address + s.end));
            let mapped = !over && span.is_some_and(|s| any_mapped(r.address + s.start, s.end - s.start));
            if !mapped && !(reserved.packed(i) && reserved.mapped(i)) {
                reserved.unmap(queue, &r.host, i);
                continue;
            }
            if mapped && let Err(e) = reserved.map(device, queue, &r.host, i) {
                failures::failed_each(e.code().0, SITE, "a reserved texture's tiles", || format!("texture at {:#x}: {e}", r.address));
                continue;
            }
        }
        let mut f = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let (mut rows, mut row_bytes, mut bytes) = (0u32, 0u64, 0u64);
        // SAFETY: one entry each.
        unsafe { device.GetCopyableFootprints(&desc, i, 1, end, Some(&mut f), Some(&mut rows), Some(&mut row_bytes), Some(&mut bytes)) };
        end = (f.Offset + bytes).next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT));
        let to = Rows {
            mip,
            slice,
            offset: f.Offset as usize,
            pitch: f.Footprint.RowPitch as usize,
            rows,
            row_bytes: row_bytes as usize,
            depth: f.Footprint.Depth,
        };
        each.push((i, f, to));
    }
    Some((surface, each, end))
}

/// Whether a page of `[address, address + len)` has memory: a section's view, or committed memory of another kind.
fn any_mapped(address: u64, len: u64) -> bool {
    let end = address + len.max(1);
    let mut page = address & !(PAGE64K - 1);
    while page < end {
        let (from, to) = (page.max(address), (page + PAGE64K).min(end));
        if xsemu_memory::sections::views(from, to - from).is_some() {
            return true;
        }
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: a query of our own address space.
        let n = unsafe { VirtualQuery(Some(from as *const c_void), &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        if n != 0 && info.State == MEM_COMMIT {
            return true;
        }
        page += PAGE64K;
    }
    false
}

const PAGE64K: u64 = 0x1_0000;

/// A test's step between a fill's plan and its untile, for the fill of the texture at its address.
#[cfg(test)]
#[allow(clippy::type_complexity)]
pub(super) static BETWEEN_PLAN_AND_UNTILE: std::sync::Mutex<Option<(u64, Box<dyn FnOnce() + Send>)>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn between_plan_and_untile(mut addresses: impl Iterator<Item = u64>) {
    let mut step = BETWEEN_PLAN_AND_UNTILE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, _)) = &*step
        && addresses.any(|a| a == *at)
        && let Some((_, step)) = step.take()
    {
        step();
    }
}

/// The `len` bytes at `address`, read only in their `spans` (offsets from `address`; the subresources a fill untiles
/// read nothing outside their own bytes), with zeros elsewhere and for the pages the Core can't read (not committed, or
/// not readable to the host); once they are, write tracking sees them as written and the texture is filled again.
/// Copied by calls that fail instead of faulting, since the title's other threads can unmap a texture's pages while its
/// fill is planned and untiled: one call a span, else a call a page.
fn readable_spans(address: u64, len: u64, mut spans: Vec<Range<u64>>) -> Vec<u8> {
    let mut bytes = vec![0_u8; len as usize];
    spans.sort_unstable_by_key(|s| s.start);
    let mut merged: Vec<Range<u64>> = Vec::with_capacity(spans.len());
    for s in spans.into_iter().map(|s| s.start.min(len)..s.end.min(len)).filter(|s| !s.is_empty()) {
        match merged.last_mut() {
            Some(last) if s.start <= last.end => last.end = last.end.max(s.end),
            _ => merged.push(s),
        }
    }
    for span in merged {
        read_into(address + span.start, &mut bytes[span.start as usize..span.end as usize]);
    }
    bytes
}

/// Copies the bytes at `address` into `into`, leaving zeros where a page can't be read.
fn read_into(address: u64, into: &mut [u8]) {
    // SAFETY: copies `into.len()` bytes of this process into `into`; the call fails instead of faulting where a page
    // can't be read.
    if unsafe { ReadProcessMemory(GetCurrentProcess(), address as *const c_void, into.as_mut_ptr().cast(), into.len(), None) }.is_ok() {
        return;
    }
    into.fill(0);
    let end = address + into.len() as u64;
    let mut at = address;
    while at < end {
        let next = ((at & !(PAGE - 1)) + PAGE).min(end);
        let part = &mut into[(at - address) as usize..(next - address) as usize];
        // SAFETY: copies part of one page of this process into `part`, which holds that many bytes; the call fails
        // instead of faulting where the page can't be read.
        let _ = unsafe { ReadProcessMemory(GetCurrentProcess(), at as *const c_void, part.as_mut_ptr().cast(), part.len(), None) };
        at = next;
    }
}

/// The bytes of the resource mip `mip` of `slice` sits in: its own, or for a mip in the packed tail
/// the whole tail's, which its elements can sit anywhere in.
fn span(surface: &Surface, slice: u32, mip: u32) -> Option<Range<u64>> {
    let plane = surface.plane();
    let tail = plane.unpacked_mip_count()..plane.mip_count();
    if !tail.contains(&mip) {
        return plane.mip_range_in_slice(slice, mip);
    }
    let ranges: Vec<_> = tail.filter_map(|m| plane.mip_range_in_slice(slice, m)).collect();
    Some(ranges.iter().map(|r| r.start).min()?..ranges.iter().map(|r| r.end).max()?)
}

/// The barriers that take `subresources` of a texture whose subresources are in `states` to
/// `COPY_DEST`, or with `to_copy` false back from it: one for the whole texture when that's all
/// of them and they agree.
fn transitions(
    host: &ID3D12Resource,
    states: &[D3D12_RESOURCE_STATES],
    subresources: &[u32],
    to_copy: bool,
) -> Vec<D3D12_RESOURCE_BARRIER> {
    let copy = D3D12_RESOURCE_STATE_COPY_DEST;
    let barrier = |s: D3D12_RESOURCE_STATES| if to_copy { d3d::transition(host, s, copy) } else { d3d::transition(host, copy, s) };
    if subresources.len() == states.len() && states.iter().all(|&s| s == states[0]) {
        return if states[0] == copy { Vec::new() } else { vec![barrier(states[0])] };
    }
    let each = subresources.iter().filter_map(|&i| Some((i, *states.get(i as usize)?))).filter(|&(_, s)| s != copy);
    each.map(|(i, s)| {
        let mut b = barrier(s);
        // SAFETY: a transition barrier, made just above.
        unsafe { (*b.Anonymous.Transition).Subresource = i };
        b
    })
    .collect()
}

/// Whether `[address, address + len)` is committed memory the Core can read. A resident page is answered from its
/// page-table entry (`K32QueryWorkingSetEx`, 64 at a time); one that isn't, from its region's `VirtualQuery`, which
/// costs milliseconds on the title's large regions and answers for the whole region.
pub(super) fn readable(address: u64, len: u64) -> bool {
    const VALID: usize = 1;
    let bad = |protect: u32| protect & (PAGE_NOACCESS.0 | PAGE_GUARD.0) != 0;
    if len == 0 {
        return true;
    }
    let Some(end) = address.checked_add(len) else { return false };
    let mut at = address & !(PAGE - 1);
    let mut batch = [PSAPI_WORKING_SET_EX_INFORMATION::default(); 64];
    while at < end {
        let n = ((end.div_ceil(PAGE) - at / PAGE) as usize).min(batch.len());
        for (i, e) in batch[..n].iter_mut().enumerate() {
            e.VirtualAddress = (at + i as u64 * PAGE) as *mut c_void;
        }
        let size = (n * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32;
        // SAFETY: `batch` holds `n` entries; the query reads this process's own page tables.
        let queried = unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), batch.as_mut_ptr().cast(), size) }.as_bool();
        let mut next = at + n as u64 * PAGE;
        for (i, e) in batch[..n].iter().enumerate() {
            // SAFETY: every bit pattern is a valid `usize`.
            let flags = if queried { unsafe { e.VirtualAttributes.Flags } } else { 0 };
            if flags & VALID != 0 {
                if bad(((flags >> 4) & 0x7FF) as u32) {
                    return false;
                }
                continue;
            }
            let page = at + i as u64 * PAGE;
            let mut info = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: a query on an address of this process.
            if unsafe { VirtualQuery(Some(page as *const c_void), &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0
                || info.State != MEM_COMMIT
                || bad(info.Protect.0)
            {
                return false;
            }
            next = (info.BaseAddress as u64 + info.RegionSize as u64).max(page + PAGE);
            break;
        }
        at = next;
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

#[cfg(test)]
mod tests {
    use windows::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_PROTECTION_FLAGS, PAGE_READONLY, PAGE_READWRITE, VirtualAlloc,
        VirtualFree, VirtualProtect,
    };

    use super::*;

    /// `pages` pages reserved, the first `committed` of them committed read-write and untouched; freed on drop.
    struct Pages(u64);

    impl Pages {
        fn new(pages: u64, committed: u64) -> Pages {
            // SAFETY: a fresh reservation of our own.
            let base = unsafe { VirtualAlloc(None, (pages * PAGE) as usize, MEM_RESERVE, PAGE_NOACCESS) } as u64;
            assert_ne!(base, 0);
            // SAFETY: inside the reservation above.
            let made = unsafe { VirtualAlloc(Some(base as *const c_void), (committed * PAGE) as usize, MEM_COMMIT, PAGE_READWRITE) };
            assert!(!made.is_null());
            Pages(base)
        }

        fn at(&self, page: u64) -> u64 {
            self.0 + page * PAGE
        }

        fn touch(&self, pages: Range<u64>) {
            for p in pages {
                // SAFETY: a committed read-write page of ours.
                unsafe { std::ptr::write_volatile(self.at(p) as *mut u8, 1) };
            }
        }

        fn protect(&self, page: u64, p: PAGE_PROTECTION_FLAGS) {
            let mut old = PAGE_PROTECTION_FLAGS::default();
            // SAFETY: a committed page of ours.
            unsafe { VirtualProtect(self.at(page) as *const c_void, PAGE as usize, p, &mut old) }.unwrap();
        }
    }

    impl Drop for Pages {
        fn drop(&mut self) {
            // SAFETY: the reservation `new` made.
            unsafe { VirtualFree(self.0 as *mut c_void, 0, MEM_RELEASE) }.unwrap();
        }
    }

    #[test]
    fn resident_and_untouched_pages_are_readable_across_batches() {
        let m = Pages::new(200, 200);
        m.touch(0..70);
        m.touch(130..200);
        // Untouched pages of a protection of their own: a region that ends, so the walk goes on to resident pages.
        for p in 70..130 {
            m.protect(p, PAGE_READONLY);
        }
        assert!(readable(m.at(0) + 0x123, 199 * PAGE), "resident pages over several batches, untouched ones between");
        assert!(readable(m.at(100), PAGE), "an untouched page alone");
        assert!(readable(m.at(5), 0), "an empty range");
    }

    #[test]
    fn resident_read_only_pages_are_readable() {
        let m = Pages::new(4, 4);
        m.touch(0..4);
        m.protect(1, PAGE_READONLY);
        m.protect(2, PAGE_EXECUTE_READ);
        // SAFETY: committed pages of ours, read so they stay in the working set.
        unsafe { (1..3).for_each(|p| _ = std::ptr::read_volatile(m.at(p) as *const u8)) };
        assert!(readable(m.at(0), 4 * PAGE), "the working set's protection bits are the PAGE_* constants");
    }

    #[test]
    fn no_access_guard_and_reserved_pages_are_not_readable_by_either_path() {
        let m = Pages::new(10, 8);
        m.touch(0..8);
        m.protect(2, PAGE_NOACCESS);
        assert!(!readable(m.at(0), 3 * PAGE), "a no-access page");
        assert!(readable(m.at(0), 2 * PAGE));
        m.protect(4, PAGE_READWRITE | PAGE_GUARD);
        assert!(!readable(m.at(3), 2 * PAGE), "a guard page");
        assert!(readable(m.at(7), PAGE));
        assert!(!readable(m.at(7), 2 * PAGE), "a page reserved, not committed");
        assert!(!readable(m.at(9), PAGE));
        assert!(!readable(u64::MAX - PAGE, 2 * PAGE), "a range past the address space");
    }

    #[test]
    fn a_copy_of_title_memory_has_zeros_where_pages_cant_be_read() {
        let m = Pages::new(4, 3);
        for p in 0..3 {
            // SAFETY: committed read-write pages of ours.
            unsafe { std::ptr::write_bytes(m.at(p) as *mut u8, p as u8 + 1, PAGE as usize) };
        }
        m.protect(1, PAGE_NOACCESS);
        let len = 4 * PAGE - 0x1000;
        let copy = readable_spans(m.at(0) + 0x800, len, std::iter::once(0..len).collect());
        assert_eq!(copy.len(), 4 * PAGE as usize - 0x1000);
        let page = |p: u64| &copy[(p * PAGE).saturating_sub(0x800) as usize..((p + 1) * PAGE - 0x800).min(copy.len() as u64) as usize];
        assert!(page(0).iter().all(|&b| b == 1), "the readable bytes as they are");
        assert!(page(1).iter().all(|&b| b == 0), "a no-access page as zeros");
        assert!(page(2).iter().all(|&b| b == 3));
        assert!(page(3).iter().all(|&b| b == 0), "and a page only reserved");
    }

    #[test]
    fn a_copy_of_some_spans_of_title_memory_reads_only_those() {
        let m = Pages::new(3, 3);
        // SAFETY: committed read-write pages of ours.
        unsafe { std::ptr::write_bytes(m.at(0) as *mut u8, 7, 3 * PAGE as usize) };
        let copy = readable_spans(m.at(0), 3 * PAGE, vec![0x180..0x300, 0x100..0x200, 2 * PAGE..2 * PAGE + 16, 3 * PAGE..4 * PAGE]);
        assert_eq!(copy.len(), 3 * PAGE as usize);
        let read: Vec<usize> = (0..copy.len()).filter(|&i| copy[i] == 7).collect();
        let want: Vec<usize> = (0x100..0x300).chain(2 * PAGE as usize..2 * PAGE as usize + 16).collect();
        assert_eq!(read, want, "the spans, merged where they overlap, and nothing past the end");
    }
}

static DIAG_FILL_FAULTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DIAG_LAST: Mutex<Option<(std::time::Instant, u64)>> = Mutex::new(None);

fn diag_faults() -> u64 {
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    let mut c = PROCESS_MEMORY_COUNTERS::default();
    // SAFETY: this process's counters into `c`, of the size given.
    let _ = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, size_of::<PROCESS_MEMORY_COUNTERS>() as u32) };
    u64::from(c.PageFaultCount)
}

fn diag_report() {
    let mut last = DIAG_LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = diag_faults();
    match *last {
        Some((at, before)) if at.elapsed().as_secs() >= 10 => {
            let fills = DIAG_FILL_FAULTS.swap(0, std::sync::atomic::Ordering::Relaxed);
            let av = DIAG_AV.swap(0, std::sync::atomic::Ordering::Relaxed);
            let guard = DIAG_GUARD.swap(0, std::sync::atomic::Ordering::Relaxed);
            let st = &xsemu_memory::pages::STATS;
            let remapped = st.mapped.load(std::sync::atomic::Ordering::Relaxed) + st.unmapped.load(std::sync::atomic::Ordering::Relaxed);
            let pages = remapped - DIAG_REMAPPED.swap(remapped, std::sync::atomic::Ordering::Relaxed);
            let d = |c: &std::sync::atomic::AtomicU64| c.swap(0, std::sync::atomic::Ordering::Relaxed);
            eprintln!(
                "xsemu-core: fill diag: process faults {} in {} ms, {fills} of them in fills; access violations {av}, guard pages {guard}; remapped pages {pages}; title MB committed {}, reset {}, decommitted {}, releases {}; core view pages {}",
                now - before,
                at.elapsed().as_millis(),
                d(&xsemu_memory::diag::COMMIT) >> 20,
                d(&xsemu_memory::diag::RESET) >> 20,
                d(&xsemu_memory::diag::DECOMMIT) >> 20,
                d(&xsemu_memory::diag::RELEASE),
                d(&xsemu_memory::diag::CORE_VIEW_PAGES)
            );
            *last = Some((std::time::Instant::now(), now));
        }
        Some(_) => {}
        None => {
            *last = Some((std::time::Instant::now(), now));
            let _ = xsemu_telemetry::thread::spawn("diag.ws-watch", xsemu_telemetry::thread::Role::Telemetry, ws_watch);
            // SAFETY: a handler that only counts, for the life of the process.
            unsafe { windows::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler(1, Some(diag_count)) };
        }
    }
}

static DIAG_AV: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DIAG_GUARD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DIAG_REMAPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

unsafe extern "system" fn diag_count(info: *mut windows::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS) -> i32 {
    // SAFETY: Windows hands the handler a valid record.
    let code = unsafe { (*(*info).ExceptionRecord).ExceptionCode.0 } as u32;
    match code {
        0xC000_0005 => _ = DIAG_AV.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        0x8000_0001 => _ = DIAG_GUARD.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        _ => {}
    }
    0
}

fn thread_name(tid: u32) -> String {
    use windows::Win32::System::Threading::{GetThreadDescription, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
    // SAFETY: a thread of this process by id, its description read and freed.
    unsafe {
        let Ok(h) = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, tid) else { return format!("tid {tid}") };
        let name = GetThreadDescription(h).ok().map(|p| {
            let s = p.to_string().unwrap_or_default();
            let _ = windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(p.0.cast())));
            s
        });
        let _ = windows::Win32::Foundation::CloseHandle(h);
        match name {
            Some(n) if !n.is_empty() => n,
            _ => format!("tid {tid}"),
        }
    }
}

fn region(at: usize) -> String {
    use windows::Win32::System::Memory::{MEM_IMAGE, MEM_MAPPED, MEM_PRIVATE};
    let mut m = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: queries this process's own address space into `m`.
    if unsafe { VirtualQuery(Some(at as *const c_void), &mut m, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
        return "?".into();
    }
    let kind = match m.Type {
        MEM_IMAGE => "image",
        MEM_MAPPED => "mapped",
        MEM_PRIVATE => "private",
        _ => "other",
    };
    let base = m.AllocationBase as usize;
    let image = if m.Type == MEM_IMAGE {
        let mut name = [0u16; 260];
        // SAFETY: the image's base as its module handle, the name into `name`.
        let n = unsafe {
            windows::Win32::System::LibraryLoader::GetModuleFileNameW(Some(windows::Win32::Foundation::HMODULE(base as *mut c_void)), &mut name)
        } as usize;
        let full = String::from_utf16_lossy(&name[..n]);
        full.rsplit(['\\', '/']).next().unwrap_or("").to_string()
    } else {
        String::new()
    };
    let prot = m.Protect.0;
    if image.is_empty() { format!("{kind}@{base:#x} p{prot:#x}") } else { format!("{image}+{:#x}", at - base) }
}

fn ws_watch() {
    use windows::Win32::System::ProcessStatus::{InitializeProcessForWsWatch, K32GetWsChangesEx, PSAPI_WS_WATCH_INFORMATION_EX};
    use windows::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
    let mut process = HANDLE::default();
    // SAFETY: a real handle to this process from its own pseudo-handle, with the same access.
    if let Err(e) = unsafe { DuplicateHandle(GetCurrentProcess(), GetCurrentProcess(), GetCurrentProcess(), &mut process, 0, false, DUPLICATE_SAME_ACCESS) } {
        eprintln!("xsemu-core: ws diag: no handle: {e}");
        return;
    }
    // SAFETY: this process.
    if let Err(e) = unsafe { InitializeProcessForWsWatch(process) } {
        eprintln!("xsemu-core: ws diag: no watch: {e}");
        return;
    }
    let mut buf = vec![PSAPI_WS_WATCH_INFORMATION_EX::default(); 1 << 16];
    let mut counts: std::collections::HashMap<(String, String), u64> = std::collections::HashMap::new();
    let mut threads: std::collections::HashMap<usize, u64> = std::collections::HashMap::new();
    let (mut seen, mut full, mut started) = (0u64, 0u64, std::time::Instant::now());
    let mut k = 0u64;
    loop {
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut cb = (buf.len() * size_of::<PSAPI_WS_WATCH_INFORMATION_EX>()) as u32;
        // SAFETY: `buf` holds `cb` bytes.
        let mut ok = unsafe { K32GetWsChangesEx(process, buf.as_mut_ptr(), &mut cb) }.as_bool();
        if !ok {
            // SAFETY: this thread's last error.
            let e = unsafe { windows::Win32::Foundation::GetLastError() }.0;
            if e == 122 && (cb as usize) < (64 << 20) {
                buf.resize(cb as usize / size_of::<PSAPI_WS_WATCH_INFORMATION_EX>() * 2 + 1024, PSAPI_WS_WATCH_INFORMATION_EX::default());
                let mut cb2 = (buf.len() * size_of::<PSAPI_WS_WATCH_INFORMATION_EX>()) as u32;
                // SAFETY: `buf` holds `cb2` bytes.
                ok = unsafe { K32GetWsChangesEx(process, buf.as_mut_ptr(), &mut cb2) }.as_bool();
            }
            if !ok {
                full += 1;
                if full < 3 {
                    // SAFETY: as above.
                    eprintln!("xsemu-core: ws diag: drain failed: error {e}, {cb} bytes asked for, buffer {} entries", buf.len());
                }
            }
        }
        for r in buf.iter().take_while(|r| !r.BasicInfo.FaultingPc.is_null()) {
            seen += 1;
            k += 1;
            if k.is_multiple_of(64) {
                *threads.entry(r.FaultingThreadId).or_default() += 64;
                let pc = r.BasicInfo.FaultingPc as usize;
                let va = r.BasicInfo.FaultingVa as usize & !1;
                let pc = region(pc);
                let pc = pc.split(" p").next().unwrap_or("").to_string();
                let pc = match pc.split_once('+') { Some((m, off)) => format!("{m}+{:#x}", usize::from_str_radix(off.trim_start_matches("0x"), 16).unwrap_or(0) & !0xfff), None => pc };
                *counts.entry((pc, region(va))).or_default() += 64;
            }
        }
        buf.iter_mut().for_each(|r| *r = PSAPI_WS_WATCH_INFORMATION_EX::default());
        if started.elapsed().as_secs() >= 10 {
            let mut top: Vec<_> = counts.drain().collect();
            top.sort_by(|a, b| b.1.cmp(&a.1));
            eprintln!("xsemu-core: ws diag: {seen} faults in {} ms ({full} full drains)", started.elapsed().as_millis());
            for ((pc, va), n) in top.into_iter().take(12) {
                eprintln!("xsemu-core: ws diag:   {n} at {pc} on {va}");
            }
            let mut by: Vec<_> = threads.drain().collect();
            by.sort_by(|a, b| b.1.cmp(&a.1));
            for (tid, n) in by.into_iter().take(6) {
                eprintln!("xsemu-core: ws diag:   thread {n} by {}", thread_name(tid as u32));
            }
            (seen, full, started) = (0, 0, std::time::Instant::now());
        }
    }
}
