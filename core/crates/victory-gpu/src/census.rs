//! `VICTORY_MEMORY_CENSUS=1` (off by default; unset, nothing is
//! registered, walked or logged): where the process's memory and the card's
//! go, by class, every ten seconds, in four lines.
//!
//! - `memory census, PC:` the address space by owner, committed and in
//!   memory. The walk is `crate::procmem`'s; what is in memory comes from
//!   `QueryWorkingSetEx` on a sample of each region's pages, every
//!   [`stride`]-th page (about [`SAMPLES`] in all), the same stride
//!   everywhere. The title's heaps and our views of its page sections are
//!   told apart by the ranges the title layer registers ([`title_range`],
//!   [`title_view`]); the layer's D3D12 objects in the PC's memory by the
//!   address their mapping has ([`named`]).
//! - `memory census, objects:` every D3D12 object the layer names
//!   (`crate::host::name`), by its name with the numbers in it put to `#`
//!   ([`class_of`]): how many are alive and their bytes, by where they lie:
//!   on the card, in the PC's memory, or placed in a heap of ours (whose own
//!   count already holds those bytes). Pipeline states, command allocators
//!   and lists are counted, without bytes: the driver holds those.
//! - `memory census, card:` the system's count of the card's memory and of
//!   the PC's memory shared with it, beside what the named objects and our
//!   pools' blocks hold there; the rest is the driver's (pipelines, view
//!   heaps, command memory, the swap chain) and objects nobody names.
//! - `memory census, other private:` the PC line's "other private at host
//!   addresses" (4.8 GB in run 81, which nothing named) split by what can be
//!   told of it without a walk over the heaps' blocks: thread stacks (the
//!   allocations with a guard page), with `VICTORY_MEMORY_CENSUS_HEAPS=1`
//!   each process heap's own count (`HeapSummary`, which holds the heap's
//!   lock: the default heap, which Rust's allocator and the C runtime take
//!   from, apart from the others, the driver's among them), what
//!   our own counters say we hold in the default heap ([`holder`] adds the
//!   title layer's), and the rest by the size of its allocations.
//!
//! An object is followed to its end by a small COM object of ours set as its
//! private data (`SetPrivateDataInterface`), which the runtime lets go when
//! the object goes.

#[cfg(windows)]
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

/// How often a census is made (ms).
#[cfg_attr(not(windows), allow(dead_code))]
const EVERY_MS: u64 = 10_000;
/// About how many pages a census asks the working set about.
const SAMPLES: u64 = 1 << 17;
/// A page of the PC.
const PAGE: u64 = 4096;
/// Classes a line names in a segment, the biggest first; the rest are summed.
const NAMED: usize = 14;
/// The longest class name kept.
const CLASS_CHARS: usize = 72;

/// Whether the census reports now (`VICTORY_MEMORY_CENSUS=1`; with
/// `VICTORY_AB` naming it, diagnostics builds, by phase).
#[cfg(windows)]
pub fn on() -> bool {
    crate::asked_for!("VICTORY_MEMORY_CENSUS")
}

/// Whether the census keeps its books, for the whole run: whenever it may
/// report ([`on`]), whatever the phase. Objects, ranges and sections are
/// counted from their start to their end, so the books may not follow a
/// phase.
#[cfg(windows)]
pub fn recording() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        #[cfg(any(feature = "diagnostics", feature = "ab"))]
        if crate::ab::bit("VICTORY_MEMORY_CENSUS").is_some() {
            return true;
        }
        std::env::var("VICTORY_MEMORY_CENSUS").is_ok_and(|v| v.trim() == "1")
    })
}

/// Where an object's memory lies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Segment {
    /// The card's own memory (a committed resource or heap in the card's pool).
    Card,
    /// The PC's memory the card reads (upload, read-back, custom heaps in L0).
    Pc,
    /// Placed in a block of our pools (`crate::pool`), or reserved: its
    /// bytes are the block's, or its tiles'.
    Placed,
    /// No bytes of its own we can know (pipeline states, allocators, lists).
    Counted,
}

/// A class name: `name` with each number in it (decimal, or hexadecimal
/// after `0x`) put to `#`, so objects named alike are one class; at most
/// [`CLASS_CHARS`] characters.
pub(crate) fn class_of(name: &str) -> String {
    let mut out = String::new();
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        if out.chars().count() >= CLASS_CHARS {
            break;
        }
        if !c.is_ascii_digit() {
            out.push(c);
            continue;
        }
        if c == '0' && chars.peek() == Some(&'x') {
            chars.next();
            while chars.next_if(char::is_ascii_hexdigit).is_some() {}
        } else {
            while chars.next_if(char::is_ascii_digit).is_some() {}
        }
        out.push('#');
    }
    out
}

/// Where a committed resource or heap lies, by its heap's type and memory
/// pool (D3D12's numbers: default 1, upload 2, read-back 3, custom 4, GPU
/// upload 5; pools: unknown 0, L0 1, L1 2).
pub(crate) fn segment_of(heap_type: i32, pool: i32) -> Segment {
    match (heap_type, pool) {
        (2 | 3, _) => Segment::Pc,
        (4, 1) => Segment::Pc,
        _ => Segment::Card,
    }
}

/// What owns a range the census was told of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Owner {
    /// A heap the title reserved (`XMemVirtualAlloc`).
    TitleHeap,
    /// Our view of a section of the title's physical pages at a host address.
    TitleView,
    /// The mapping of one of our D3D12 objects in the PC's memory.
    D3d12,
}

/// The owner of a range told of (start, (bytes, owner, number)) that
/// overlaps `len` bytes at `base`, if any: the one that starts last before
/// their end.
pub(crate) fn owner_of(owners: &std::collections::BTreeMap<usize, (usize, Owner, u64)>, base: usize, len: u64) -> Option<Owner> {
    let end = base.saturating_add(len as usize);
    let (&at, &(n, owner, _)) = owners.range(..end).next_back()?;
    (at.saturating_add(n) > base).then_some(owner)
}

/// What file a mapped region at a host address maps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum File {
    /// None: a section of the pagefile.
    Pagefile,
    /// The NVIDIA driver's shader cache (`.nvph`).
    DriverCache,
    /// Our pipeline library (`host-pipelines.bin`).
    Library,
    Other,
}

/// [`File`] by the file's name (its last part); `None`: no file.
pub(crate) fn file_of(name: Option<&str>) -> File {
    match name {
        None => File::Pagefile,
        Some(n) if n.to_ascii_lowercase().ends_with(".nvph") => File::DriverCache,
        Some(n) if n.eq_ignore_ascii_case("host-pipelines.bin") => File::Library,
        Some(_) => File::Other,
    }
}

/// The census's "other private at host addresses" ([`Place::OtherPrivate`]) by what the walk
/// tells of it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Other {
    pub(crate) bytes: u64,
    /// Thread stacks: allocations with a guard page, and their committed bytes. A stack
    /// committed whole (no guard page left) is in the rest.
    pub(crate) stacks: (u64, u64),
    /// Bytes of the allocations a process heap begins (a heap's handle is the address of its first
    /// reservation). Its later segments and the blocks it gives the system's own allocations
    /// for (large ones) lie elsewhere, so this is less than the heaps hold.
    pub(crate) at_heaps: u64,
    /// The rest by the size of the allocation they are part of (`crate::procmem`'s classes:
    /// 256 MiB and more, 16 to 256 MiB, 1 to 16 MiB, under 1 MiB): bytes, and how many.
    pub(crate) rest: [(u64, u64); 4],
}

/// Splits the committed `regions` of the other private at host addresses; `heaps` are the
/// process heaps' handles.
pub(crate) fn other(regions: impl IntoIterator<Item = crate::procmem::Region>, heaps: &[usize]) -> Other {
    let mut allocations: std::collections::HashMap<usize, (u64, bool)> = std::collections::HashMap::new();
    let mut o = Other::default();
    for r in regions {
        o.bytes += r.size;
        let a = allocations.entry(r.allocation).or_default();
        a.0 += r.size;
        a.1 |= r.guard;
    }
    for (base, (bytes, guard)) in allocations {
        if guard {
            o.stacks.0 += 1;
            o.stacks.1 += bytes;
        } else if heaps.contains(&base) {
            o.at_heaps += bytes;
        } else {
            let class = &mut o.rest[crate::procmem::size_class(bytes)];
            class.0 += bytes;
            class.1 += 1;
        }
    }
    o
}

/// The process heaps' own counts for the census's other private line. They are said beside the
/// walk and not taken from it: a heap's bytes may lie in another of the PC line's owners (a
/// driver's heap mapped write-combined, say), and the counts are read after the walk.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct HeapTotals {
    /// The default heap's, then the others': heaps counted, bytes committed, bytes allocated.
    pub(crate) default: (u64, u64, u64),
    pub(crate) others: (u64, u64, u64),
    /// Heaps whose `HeapSummary` failed: not counted, rather than counted as empty.
    pub(crate) failed: u64,
}

/// Sums `heaps` by their own counts.
pub(crate) fn heap_totals(heaps: &[crate::procmem::HeapSum]) -> HeapTotals {
    let mut t = HeapTotals::default();
    for h in heaps {
        match h.summary {
            Some((allocated, committed)) => {
                let side = if h.default { &mut t.default } else { &mut t.others };
                side.0 += 1;
                side.1 += committed;
                side.2 += allocated;
            }
            None => t.failed += 1,
        }
    }
    t
}

/// The owners of the PC's memory in the census, in the order of the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    TitleHeaps,
    ConsoleOther,
    TitlePages,
    TitleViews,
    D3d12Wb,
    D3d12Wc,
    OtherWc,
    OtherPrivate,
    DriverCache,
    Library,
    Sections,
    OtherFiles,
    Images,
}

/// [`Place`]s in order, with their names in the line.
pub(crate) const PLACES: [(Place, &str); 13] = [
    (Place::TitleHeaps, "the title's heaps"),
    (Place::ConsoleOther, "other private at console addresses"),
    (Place::TitlePages, "the title's page sections at console addresses"),
    (Place::TitleViews, "our views of the title's page sections"),
    (Place::D3d12Wb, "our D3D12 objects in the PC's memory, write-back"),
    (Place::D3d12Wc, "our D3D12 objects in the PC's memory, write-combined"),
    (Place::OtherWc, "write-combined no object of ours maps (the driver's, or objects nobody names)"),
    (Place::OtherPrivate, "other private at host addresses (heaps, stacks, the driver)"),
    (Place::DriverCache, "the driver's shader cache files"),
    (Place::Library, "the pipeline library file"),
    (Place::Sections, "other sections of the pagefile"),
    (Place::OtherFiles, "other mapped files"),
    (Place::Images, "images"),
];

/// Whose a committed region is: of `kind`, at a console address or not
/// (`title`), write-combined or not, overlapping a range told of by
/// `owner`, mapping `file`.
pub(crate) fn place(kind: crate::procmem::Kind, title: bool, write_combined: bool, owner: Option<Owner>, file: File) -> Place {
    use crate::procmem::Kind;
    match kind {
        Kind::Image => Place::Images,
        Kind::Mapped if title => Place::TitlePages,
        Kind::Mapped => match (owner, file) {
            (Some(Owner::TitleView), _) => Place::TitleViews,
            (_, File::DriverCache) => Place::DriverCache,
            (_, File::Library) => Place::Library,
            (_, File::Other) => Place::OtherFiles,
            (_, File::Pagefile) => Place::Sections,
        },
        Kind::Private if title => {
            if owner == Some(Owner::TitleHeap) {
                Place::TitleHeaps
            } else {
                Place::ConsoleOther
            }
        }
        Kind::Private => match (owner == Some(Owner::D3d12), write_combined) {
            (true, false) => Place::D3d12Wb,
            (true, true) => Place::D3d12Wc,
            (false, true) => Place::OtherWc,
            (false, false) => Place::OtherPrivate,
        },
    }
}

/// The stride, in pages, at which a census of `total` committed bytes looks
/// at about [`SAMPLES`] pages.
pub(crate) fn stride(total: u64) -> u64 {
    (total / PAGE).div_ceil(SAMPLES).max(1)
}

/// The addresses of the pages looked at in `len` bytes at `base`: every
/// `stride`-th page from the first, and the first in any case.
pub(crate) fn sampled_pages(base: usize, len: u64, stride: u64) -> impl Iterator<Item = usize> {
    let pages = len.div_ceil(PAGE).max(1);
    (0..pages.div_ceil(stride)).map(move |i| base + (i * stride * PAGE) as usize)
}

/// The bytes of `len` in memory, from `resident` of `looked` pages.
pub(crate) fn resident_of(len: u64, looked: u64, resident: u64) -> u64 {
    if looked == 0 {
        return 0;
    }
    (u128::from(len) * u128::from(resident.min(looked)) / u128::from(looked)) as u64
}

/// A class of named objects: alive now, their bytes, and made since the start.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) class: String,
    pub(crate) alive: u64,
    pub(crate) bytes: u64,
    pub(crate) made: u64,
}

/// `rows` alive, biggest first (by bytes, then by count), the first
/// [`NAMED`] as "class n (MB)" and the rest summed; and the count and bytes
/// of all.
pub(crate) fn listed(rows: &[Row]) -> (String, u64, u64) {
    let mut alive: Vec<&Row> = rows.iter().filter(|r| r.alive > 0).collect();
    alive.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(b.alive.cmp(&a.alive)).then(a.class.cmp(&b.class)));
    let (n, bytes) = alive.iter().fold((0, 0), |(n, b), r| (n + r.alive, b + r.bytes));
    let mut parts: Vec<String> = alive.iter().take(NAMED).map(|r| format!("{} {} ({} MB)", r.class, r.alive, r.bytes >> 20)).collect();
    if alive.len() > NAMED {
        let rest = &alive[NAMED..];
        let (rn, rb) = rest.iter().fold((0, 0), |(n, b), r| (n + r.alive, b + r.bytes));
        parts.push(format!("{} more classes {rn} ({} MB)", rest.len(), rb >> 20));
    }
    (if parts.is_empty() { "none".to_owned() } else { parts.join(", ") }, n, bytes)
}

/// The card's memory as the system counts it beside what the census can
/// name there: (in use, named) to (in use, named, the rest, the part of the
/// budget in use in tenths of a percent).
pub(crate) fn card_rest(budget: u64, used: u64, named: u64) -> (u64, u64) {
    (used.saturating_sub(named), used.saturating_mul(1000) / budget.max(1))
}

#[cfg(windows)]
mod live {
    use super::*;
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Mutex;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};

    /// The objects' rows, by (class, segment).
    #[derive(Default)]
    struct Objects {
        index: HashMap<(String, Segment), usize>,
        rows: Vec<(Segment, Row)>,
    }

    static OBJECTS: Mutex<Option<Objects>> = Mutex::new(None);
    /// The ranges told of: start, (bytes, owner, number).
    static OWNERS: Mutex<BTreeMap<usize, (usize, Owner, u64)>> = Mutex::new(BTreeMap::new());
    static NUMBER: AtomicU64 = AtomicU64::new(1);
    /// `VICTORY_MEMORY_CENSUS_HEAPS=1`: each pass also counts every process heap with
    /// `HeapSummary` (`crate::procmem::heap_sums`), which holds each heap's lock while it walks
    /// the heap's blocks; off, no pass takes a heap's lock.
    pub(crate) fn heaps_asked() -> bool {
        crate::asked_for!("VICTORY_MEMORY_CENSUS_HEAPS")
    }

    /// What other crates hold in the PC's memory, asked at each census ([`holder`]).
    static HOLDERS: Mutex<Vec<(&'static str, fn() -> u64)>> = Mutex::new(Vec::new());

    /// Tells the census of a holder of memory outside this crate (DirectStorage's spare buffers,
    /// the APU heap): `bytes` is asked on the census's thread at each census, so it may take the
    /// holder's lock. Nothing is kept without the census; a name told again is kept once.
    pub fn holder(name: &'static str, bytes: fn() -> u64) {
        if !recording() {
            return;
        }
        let mut holders = HOLDERS.lock().unwrap_or_else(|e| e.into_inner());
        if !holders.iter().any(|&(n, _)| n == name) {
            holders.push((name, bytes));
        }
    }

    fn add(class: String, segment: Segment, bytes: u64) -> usize {
        let mut objects = OBJECTS.lock().unwrap_or_else(|e| e.into_inner());
        let objects = objects.get_or_insert_with(Objects::default);
        let next = objects.rows.len();
        let at = *objects.index.entry((class.clone(), segment)).or_insert(next);
        if at == next {
            objects.rows.push((segment, Row { class, ..Row::default() }));
        }
        let row = &mut objects.rows[at].1;
        row.alive += 1;
        row.bytes += bytes;
        row.made += 1;
        at
    }

    fn own(at: usize, len: usize, owner: Owner) -> u64 {
        let number = NUMBER.fetch_add(1, Relaxed);
        OWNERS.lock().unwrap_or_else(|e| e.into_inner()).insert(at, (len, owner, number));
        number
    }

    /// The census's private data on an object; let go with it.
    #[repr(C)]
    struct Sentinel {
        vtable: *const IUnknown_Vtbl,
        refs: AtomicU32,
        row: usize,
        bytes: u64,
        /// The object's mapping told of (start and number), or 0.
        at: usize,
        number: u64,
    }

    const GUID_CENSUS: GUID = GUID::from_u128(0x5c3e_8a21_7d4f_4b6e_9a0c_1f2e_3d4c_5b6a);
    /// Set by [`placed`] on a resource placed in a pool's block.
    const GUID_PLACED: GUID = GUID::from_u128(0x5c3e_8a21_7d4f_4b6e_9a0c_1f2e_3d4c_5b6b);

    static VTABLE: IUnknown_Vtbl = IUnknown_Vtbl { QueryInterface: query, AddRef: add_ref, Release: release };

    unsafe extern "system" fn query(this: *mut std::ffi::c_void, iid: *const GUID, out: *mut *mut std::ffi::c_void) -> HRESULT {
        // SAFETY: the runtime's arguments, by the IUnknown contract.
        unsafe {
            if out.is_null() {
                return windows::Win32::Foundation::E_POINTER;
            }
            if !iid.is_null() && *iid == IUnknown::IID {
                add_ref(this);
                *out = this;
                return windows::Win32::Foundation::S_OK;
            }
            *out = std::ptr::null_mut();
        }
        windows::Win32::Foundation::E_NOINTERFACE
    }

    unsafe extern "system" fn add_ref(this: *mut std::ffi::c_void) -> u32 {
        // SAFETY: `this` is a live sentinel while a reference is held.
        unsafe { &*this.cast::<Sentinel>() }.refs.fetch_add(1, Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut std::ffi::c_void) -> u32 {
        // SAFETY: as in `add_ref`.
        let left = unsafe { &*this.cast::<Sentinel>() }.refs.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) - 1;
        if left == 0 {
            // SAFETY: the last reference: made by `Box::into_raw` in `track`.
            let s = unsafe { Box::from_raw(this.cast::<Sentinel>()) };
            if let Some(objects) = OBJECTS.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
                && let Some((_, row)) = objects.rows.get_mut(s.row)
            {
                row.alive = row.alive.saturating_sub(1);
                row.bytes = row.bytes.saturating_sub(s.bytes);
            }
            if s.at != 0 {
                let mut owners = OWNERS.lock().unwrap_or_else(|e| e.into_inner());
                if owners.get(&s.at).is_some_and(|&(_, _, n)| n == s.number) {
                    owners.remove(&s.at);
                }
            }
        }
        left
    }

    fn track(object: &ID3D12Object, class: String, segment: Segment, bytes: u64, at: usize) {
        let row = add(class, segment, bytes);
        let number = if at != 0 { own(at, bytes as usize, Owner::D3d12) } else { 0 };
        let sentinel = Box::new(Sentinel { vtable: &VTABLE, refs: AtomicU32::new(1), row, bytes, at, number });
        // SAFETY: a COM object of one reference, ours, with a vtable of IUnknown.
        let unknown = unsafe { IUnknown::from_raw(Box::into_raw(sentinel).cast()) };
        // SAFETY: a plain call on a live object; it takes a reference of its
        // own, let go when the object goes. One set before is let go now.
        let _ = unsafe { object.SetPrivateDataInterface(&GUID_CENSUS, &unknown) };
    }

    /// The bytes and segment of a resource, and the address of its mapping
    /// in the PC's memory (0: none).
    fn resource(r: &ID3D12Resource) -> (Segment, u64, usize) {
        // SAFETY: plain queries on a live resource.
        let desc = unsafe { r.GetDesc() };
        let mut heap = D3D12_HEAP_PROPERTIES::default();
        // (Placed and committed resources both answer this; a reserved one
        // does not. One placed in a pool's block is marked: `placed`.)
        let mut size = 1u32;
        let mut mark = 0u8;
        let pooled = unsafe { r.GetPrivateData(&GUID_PLACED, &mut size, Some((&mut mark as *mut u8).cast())) }.is_ok();
        let committed = !pooled && unsafe { r.GetHeapProperties(Some(&mut heap), None) }.is_ok();
        let bytes = crate::host::host()
            .map(|h| unsafe { h.device.GetResourceAllocationInfo(0, &[desc]) }.SizeInBytes)
            .filter(|&b| b != u64::MAX)
            .unwrap_or(desc.Width);
        if !committed {
            return (Segment::Placed, bytes, 0);
        }
        let segment = segment_of(heap.Type.0, heap.MemoryPoolPreference.0);
        let mut at = std::ptr::null_mut();
        let none = D3D12_RANGE { Begin: 0, End: 0 };
        // SAFETY: a mapping asked for and let go again, reading and writing
        // nothing; one the layer holds stays (mappings are counted).
        if segment == Segment::Pc && unsafe { r.Map(0, Some(&none), Some(&mut at)) }.is_ok() {
            unsafe { r.Unmap(0, Some(&none)) };
        }
        (segment, bytes, at as usize)
    }

    /// With the census on: `object`, named `text` (`crate::host::name`), is
    /// counted until it goes.
    pub(crate) fn named(object: &impl Interface, text: &str) {
        let Ok(object) = object.cast::<ID3D12Object>() else {
            return;
        };
        let counted = |class: &str| (class.to_owned(), Segment::Counted, 0, 0);
        let (class, segment, bytes, at) = if let Ok(r) = object.cast::<ID3D12Resource>() {
            let (segment, bytes, at) = resource(&r);
            (class_of(text), segment, bytes, at)
        } else if let Ok(heap) = object.cast::<ID3D12Heap>() {
            // SAFETY: a plain query on a live heap.
            let desc = unsafe { heap.GetDesc() };
            (class_of(text), segment_of(desc.Properties.Type.0, desc.Properties.MemoryPoolPreference.0), desc.SizeInBytes, 0)
        } else if object.cast::<ID3D12PipelineState>().is_ok() {
            counted("pipeline states")
        } else if object.cast::<ID3D12CommandAllocator>().is_ok() {
            counted("command allocators")
        } else if object.cast::<ID3D12GraphicsCommandList>().is_ok() {
            counted("command lists")
        } else {
            (class_of(text), Segment::Counted, 0, 0)
        };
        track(&object, class, segment, bytes, at);
    }

    /// The range told of at `at` by `owner` is gone.
    fn disown(at: usize, owner: Owner) {
        let mut owners = OWNERS.lock().unwrap_or_else(|e| e.into_inner());
        if owners.get(&at).is_some_and(|&(_, o, _)| o == owner) {
            owners.remove(&at);
        }
    }

    /// With the census on: the title reserved (`made`) `len` bytes at `at`
    /// for a heap, or released the reservation at `at`.
    pub fn title_range(at: usize, len: usize, made: bool) {
        match (recording() && at != 0, made) {
            (false, _) => {}
            (true, true) => {
                own(at, len, Owner::TitleHeap);
            }
            (true, false) => disown(at, Owner::TitleHeap),
        }
    }

    /// With the census on: a view of a section of the title's pages, `len`
    /// bytes at host address `at`, was mapped (`made`) or unmapped.
    pub fn title_view(at: usize, len: usize, made: bool) {
        match (recording() && at != 0, made) {
            (false, _) => {}
            (true, true) => {
                own(at, len, Owner::TitleView);
            }
            (true, false) => disown(at, Owner::TitleView),
        }
    }

    /// Marks a resource placed in a heap of our pools (`crate::pool`), whose
    /// bytes the pool's blocks hold: named, it counts as placed.
    pub(crate) fn placed(r: &ID3D12Resource) {
        if recording() {
            // SAFETY: one byte of ours, copied by the runtime.
            let _ = unsafe { r.SetPrivateData(&GUID_PLACED, 1, Some((&1u8 as *const u8).cast())) };
        }
    }

    /// The title's page sections alive, and their pages committed (bytes:
    /// each page once, whatever views show it).
    static SECTIONS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

    /// With the census on: a section of the title's physical pages was made
    /// (`made`), or went with `committed` bytes of it committed.
    pub fn title_section(made: bool, committed: u64) {
        if !recording() {
            return;
        }
        if made {
            SECTIONS[0].fetch_add(1, Relaxed);
        } else {
            let _ = SECTIONS[0].fetch_update(Relaxed, Relaxed, |n| Some(n.saturating_sub(1)));
            let _ = SECTIONS[1].fetch_update(Relaxed, Relaxed, |b| Some(b.saturating_sub(committed)));
        }
    }

    /// With the census on: `bytes` more of a section of the title's pages
    /// were committed.
    pub fn title_pages(bytes: u64) {
        if recording() && bytes > 0 {
            SECTIONS[1].fetch_add(bytes, Relaxed);
        }
    }

    /// Whether a census is due (on, and ten seconds since the last).
    pub(crate) fn due() -> bool {
        static LAST: AtomicU64 = AtomicU64::new(0);
        if !on() {
            return false;
        }
        let now = crate::host::now_ms();
        let last = LAST.load(Relaxed);
        (last == 0 || now >= last + EVERY_MS) && LAST.compare_exchange(last, now.max(1), Relaxed, Relaxed).is_ok()
    }

    /// The PC's memory (bytes): physical free, committed by all, the limit.
    fn system() -> (u64, u64, u64) {
        use windows_sys::Win32::System::ProcessStatus::{K32GetPerformanceInfo, PERFORMANCE_INFORMATION};
        let mut info = PERFORMANCE_INFORMATION { cb: size_of::<PERFORMANCE_INFORMATION>() as u32, ..Default::default() };
        // SAFETY: a sized structure of ours.
        if unsafe { K32GetPerformanceInfo(&mut info, info.cb) } == 0 {
            return (0, 0, 0);
        }
        let page = info.PageSize as u64;
        (info.PhysicalAvailable as u64 * page, info.CommitTotal as u64 * page, info.CommitLimit as u64 * page)
    }

    /// Whether each of `pages` is in the working set.
    fn in_memory(pages: &[usize]) -> Vec<bool> {
        use windows_sys::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut out = Vec::with_capacity(pages.len());
        for part in pages.chunks(1 << 16) {
            // SAFETY: plain data.
            let mut info: Vec<PSAPI_WORKING_SET_EX_INFORMATION> = part
                .iter()
                .map(|&at| PSAPI_WORKING_SET_EX_INFORMATION { VirtualAddress: at as *mut _, ..unsafe { std::mem::zeroed() } })
                .collect();
            // SAFETY: `info.len()` entries of the size given; our own process.
            let asked = unsafe {
                K32QueryWorkingSetEx(
                    GetCurrentProcess(),
                    info.as_mut_ptr().cast(),
                    (info.len() * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32,
                )
            } != 0;
            // Bit 0: the page is in the working set.
            // SAFETY: plain data the query filled in.
            out.extend(info.iter().map(|e| asked && unsafe { e.VirtualAttributes.Flags } & 1 != 0));
        }
        out
    }

    /// The `memory census, other private:` line, over the census's regions of the other private
    /// at host addresses (`others`); `heaps` have their summaries when `summed`.
    fn log_other(n: u64, others: Vec<crate::procmem::Region>, heaps: &[crate::procmem::HeapSum], summed: bool) {
        let mb = |b: u64| b >> 20;
        let handles: Vec<usize> = heaps.iter().map(|h| h.handle).collect();
        let o = other(others, &handles);
        let t = heap_totals(heaps);
        let [shaders, shader_bytes, translated, translated_bytes, ..] = crate::pipeline::kept();
        let [spilled, spilled_bytes, read_back] = crate::pipeline::container::spilled();
        let [pool, pool_bytes, kept_snapshots] = crate::shadow::snapshot_buffers();
        let holders: Vec<String> = HOLDERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .into_iter()
            .map(|(name, bytes)| format!(", {name} {} MB", mb(bytes())))
            .collect();
        let rest: u64 = o.rest.iter().map(|r| r.0).sum();
        let heap_part = if summed {
            format!(
                "the process heaps {} ({} not counted), by their own count, beside the walk: the default heap {} MB \
                 committed, {} MB allocated (Rust's allocator, the C runtime), the other {} {} MB committed, {} MB \
                 allocated (the driver's, the system's)",
                heaps.len(),
                t.failed,
                mb(t.default.1),
                mb(t.default.2),
                t.others.0,
                mb(t.others.1),
                mb(t.others.2)
            )
        } else {
            format!(
                "the process heaps {}, not counted (VICTORY_MEMORY_CENSUS_HEAPS=1 counts them, and holds each heap's \
                 lock while it does)",
                heaps.len()
            )
        };
        tracing::info!(
            n,
            "memory census, other private (VICTORY_MEMORY_CENSUS=1): at host addresses {} MB committed | thread stacks {} \
             ({} MB) | in the heaps' first reservations {} MB | the rest {} MB (neither, from the same walk: the driver's and \
             our own allocations from the system, the heaps' later segments and large blocks), by allocation: {} MB in \
             {} of 256 MB or more, {} MB in {} of 16 to 256 MB, {} MB in {} of 1 to 16 MB, {} MB in {} smaller | \
             {heap_part} | held by us, in the default heap: \
             shader containers {} ({} MB in memory), {} in their file ({} MB, {} read back), translated shaders {} ({} \
             MB), snapshot buffers kept for reuse {} ({} MB), snapshots kept with their copies {} MB{}",
            mb(o.bytes),
            o.stacks.0,
            mb(o.stacks.1),
            mb(o.at_heaps),
            mb(rest),
            mb(o.rest[0].0),
            o.rest[0].1,
            mb(o.rest[1].0),
            o.rest[1].1,
            mb(o.rest[2].0),
            o.rest[2].1,
            mb(o.rest[3].0),
            o.rest[3].1,
            shaders,
            mb(shader_bytes),
            spilled,
            mb(spilled_bytes),
            read_back,
            translated,
            mb(translated_bytes),
            pool,
            mb(pool_bytes),
            mb(kept_snapshots),
            holders.concat(),
        );
    }

    /// Makes and logs a census over the committed `regions` (`crate::procmem`'s walk).
    pub(crate) fn log(regions: &[crate::procmem::Region], heaps: &[crate::procmem::HeapSum], summed: bool) {
        static N: AtomicU64 = AtomicU64::new(0);
        let started = std::time::Instant::now();
        let mb = |b: u64| b >> 20;
        let owners = OWNERS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let total: u64 = regions.iter().map(|r| r.size).sum();
        let stride = stride(total);
        let mut files: HashMap<usize, File> = HashMap::new();
        let mut table = [(0u64, 0u64); PLACES.len()];
        let mut pages = Vec::new();
        let mut spans = Vec::new();
        let mut others = Vec::new();
        for r in regions {
            let title = r.base < crate::procmem::HOST;
            let file = if r.kind == crate::procmem::Kind::Mapped && !title {
                *files.entry(r.allocation).or_insert_with(|| {
                    let name = crate::procmem::mapped_file(r.allocation);
                    file_of(name.as_deref())
                })
            } else {
                File::Pagefile
            };
            let owner = owner_of(&owners, r.base, r.size);
            let at = place(r.kind, title, r.write_combined, owner, file);
            if at == Place::OtherPrivate {
                others.push(*r);
            }
            let i = PLACES.iter().position(|&(p, _)| p == at).unwrap_or(0);
            let first = pages.len();
            pages.extend(sampled_pages(r.base, r.size, stride));
            spans.push((i, r.size, first, pages.len()));
        }
        let resident = in_memory(&pages);
        for &(i, size, first, end) in &spans {
            let there = resident[first..end].iter().filter(|&&b| b).count() as u64;
            table[i].0 += size;
            table[i].1 += resident_of(size, (end - first) as u64, there);
        }
        let (working, private) = crate::procmem::process_memory();
        let (free, commit, limit) = system();
        let walked = started.elapsed().as_millis();
        let n = N.fetch_add(1, Relaxed) + 1;
        let by: Vec<String> = PLACES
            .iter()
            .zip(table)
            .filter(|(_, (c, _))| *c > 0)
            .map(|((_, name), (c, r))| format!("{name} {} / {}", mb(c), mb(r)))
            .collect();
        let [shaders, shader_bytes, translated, translated_bytes, ..] = crate::pipeline::kept();
        tracing::info!(
            n,
            "memory census, PC (VICTORY_MEMORY_CENSUS=1): the process {} MB committed (private), {} MB in memory; the PC \
             {} MB committed of a limit of {} MB, {} MB free | the title's page sections: {} alive, {} MB committed (each \
             page once; the views below count a page once per address) | by owner, MB committed / in memory: {} | of the other \
             private, by our counters: shader containers {} ({} MB), translated shaders {} ({} MB) | {} pages looked at, \
             one in {stride}, {} ms",
            mb(private),
            mb(working),
            mb(commit),
            mb(limit),
            mb(free),
            SECTIONS[0].load(Relaxed),
            mb(SECTIONS[1].load(Relaxed)),
            by.join(", "),
            shaders,
            mb(shader_bytes),
            translated,
            mb(translated_bytes),
            pages.len(),
            walked
        );
        log_other(n, others, heaps, summed);
        let rows: Vec<(Segment, Row)> = OBJECTS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or_else(Vec::new, |o| o.rows.clone());
        let of = |s: Segment| -> Vec<Row> { rows.iter().filter(|(x, _)| *x == s).map(|(_, r)| r.clone()).collect() };
        let (card_list, card_n, card_bytes) = listed(&of(Segment::Card));
        let (pc_list, pc_n, pc_bytes) = listed(&of(Segment::Pc));
        let (placed_list, placed_n, placed_bytes) = listed(&of(Segment::Placed));
        let counted: Vec<String> = of(Segment::Counted)
            .iter()
            .filter(|r| r.alive > 0)
            .map(|r| format!("{} {} (made {})", r.class, r.alive, r.made))
            .collect();
        tracing::info!(
            n,
            "memory census, objects (VICTORY_MEMORY_CENSUS=1), alive by name: on the card {card_n} ({} MB): {card_list} | \
             in the PC's memory {pc_n} ({} MB): {pc_list} | placed in our pools' blocks (their bytes are the blocks') {placed_n} ({} MB): \
             {placed_list} | counted only: {}",
            mb(card_bytes),
            mb(pc_bytes),
            mb(placed_bytes),
            if counted.is_empty() { "none".to_owned() } else { counted.join(", ") }
        );
        crate::shadow::log_census(n);
        let Some([own, shared]) = crate::host::host().and_then(|h| h.video_memory_groups()) else {
            return;
        };
        let [blocks, free_in, held] = crate::pool::texture_blocks();
        let [uploads, shared_blocks, _] = crate::pool::cpu_blocks();
        const BLOCK: u64 = 64 << 20;
        let on_card = card_bytes + blocks * BLOCK;
        let in_pc = pc_bytes + (uploads.0 + shared_blocks.0) * BLOCK;
        let (card_left, card_part) = card_rest(own[0], own[1], on_card);
        let (pc_rest, _) = card_rest(shared[0], shared[1], in_pc);
        tracing::info!(
            n,
            "memory census, card (VICTORY_MEMORY_CENSUS=1): the card's own {} MB in use of a budget of {} MB ({}.{}%): \
             named objects {} MB, texture blocks {} ({} MB, {} MB free, {} MB held by textures), the rest {} MB (the \
             driver's: pipelines, view heaps, command memory, the swap chain; and objects nobody names) | the PC's shared \
             with the card {} MB in use: named objects {} MB, blocks of upload buffers {} and of shared buffers {} ({} MB), \
             the rest {} MB",
            mb(own[1]),
            mb(own[0]),
            card_part / 10,
            card_part % 10,
            mb(card_bytes),
            blocks,
            mb(blocks * BLOCK),
            mb(free_in),
            mb(held),
            mb(card_left),
            mb(shared[1]),
            mb(pc_bytes),
            uploads.0,
            shared_blocks.0,
            mb((uploads.0 + shared_blocks.0) * BLOCK),
            mb(pc_rest)
        );
    }
}

#[cfg(windows)]
pub(crate) use live::{due, heaps_asked, log, named, placed};
#[cfg(windows)]
pub use live::{holder, title_pages, title_range, title_section, title_view};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procmem::Kind;
    use std::collections::BTreeMap;

    #[test]
    fn other_private_census_tells_stacks_and_heaps_from_the_rest() {
        let part = |base, allocation, size, guard| crate::procmem::Region {
            base,
            size,
            kind: Kind::Private,
            allocation,
            write_combined: false,
            guard,
        };
        let o = other(
            [
                // A stack: its guard page and its committed part, one allocation.
                part(0x10_0000, 0x10_0000, 4096, true),
                part(0x10_1000, 0x10_0000, 64 << 10, false),
                part(0x20_0000, 0x20_0000, 8 << 10, true),
                // A heap's first reservation, in two regions.
                part(0x40_0000, 0x40_0000, 1 << 20, false),
                part(0x50_0000, 0x40_0000, 3 << 20, false),
                // The rest: one of 32 MiB, one of 2 MiB.
                part(0x100_0000, 0x100_0000, 32 << 20, false),
                part(0x400_0000, 0x400_0000, 2 << 20, false),
            ],
            &[0x40_0000, 0x900_0000],
        );
        assert_eq!(o.stacks, (2, 4096 + (64 << 10) + (8 << 10)));
        assert_eq!(o.at_heaps, 4 << 20);
        assert_eq!(o.rest, [(0, 0), (32 << 20, 1), (2 << 20, 1), (0, 0)]);
        let rest: u64 = o.rest.iter().map(|r| r.0).sum();
        assert_eq!(o.bytes, o.stacks.1 + o.at_heaps + rest, "every byte of the bucket lands in one part");
        assert_eq!(rest, 34 << 20);
    }

    #[test]
    fn other_private_census_heaps_are_summed_by_their_own_count() {
        use crate::procmem::HeapSum;
        let heap = |handle, default, summary| HeapSum { handle, default, summary };
        let t = heap_totals(&[heap(1, true, Some((60, 100))), heap(2, false, Some((5, 10))), heap(3, false, Some((1, 20)))]);
        assert_eq!(t, HeapTotals { default: (1, 100, 60), others: (2, 30, 6), failed: 0 });
    }

    #[test]
    fn other_private_census_counts_a_failed_heap_as_failed_not_empty() {
        use crate::procmem::HeapSum;
        let heap = |handle, default, summary| HeapSum { handle, default, summary };
        let t = heap_totals(&[heap(1, true, Some((60, 100))), heap(2, false, None)]);
        assert_eq!(t, HeapTotals { default: (1, 100, 60), others: (0, 0, 0), failed: 1 });
    }

    #[test]
    fn other_private_census_of_nothing_is_empty() {
        assert_eq!(other([], &[1]), Other::default());
    }

    #[test]
    fn numbers_in_a_name_are_one_class() {
        assert_eq!(class_of("title buffer 0x2a0000+0x10000 on the card"), "title buffer #+# on the card");
        assert_eq!(class_of("title buffer 0x3b0000+0x200 on the card"), class_of("title buffer 0x10+0x20 on the card"));
        assert_eq!(class_of("victory host list 17"), "victory host list #");
        assert_eq!(class_of("staging of textures (a block)"), "staging of textures (a block)");
        assert_eq!(class_of("aliased RT physical chunk (64 MiB)"), "aliased RT physical chunk (# MiB)");
        assert_eq!(class_of(&"x".repeat(200)).chars().count(), CLASS_CHARS);
    }

    #[test]
    fn heaps_lie_by_their_type_and_pool() {
        assert_eq!(segment_of(1, 0), Segment::Card, "default");
        assert_eq!(segment_of(2, 0), Segment::Pc, "upload");
        assert_eq!(segment_of(3, 0), Segment::Pc, "read-back");
        assert_eq!(segment_of(4, 1), Segment::Pc, "custom in L0");
        assert_eq!(segment_of(4, 2), Segment::Card, "custom in L1");
        assert_eq!(segment_of(5, 0), Segment::Card, "GPU upload");
    }

    #[test]
    fn a_region_belongs_to_the_range_it_overlaps() {
        let owners: BTreeMap<usize, (usize, Owner, u64)> =
            [(0x1000_0000, (0x1000_0000, Owner::TitleHeap, 1)), (0x8000_0000, (0x400_0000, Owner::D3d12, 2))].into();
        assert_eq!(owner_of(&owners, 0x1800_0000, 0x1_0000), Some(Owner::TitleHeap), "inside");
        assert_eq!(owner_of(&owners, 0x7fff_0000, 0x2_0000), Some(Owner::D3d12), "starting before it");
        assert_eq!(owner_of(&owners, 0x2000_0000, 0x1_0000), None, "just after the heap");
        assert_eq!(owner_of(&owners, 0x0, 0x1000), None, "before all");
    }

    #[test]
    fn regions_go_to_their_owners() {
        assert_eq!(place(Kind::Private, true, false, Some(Owner::TitleHeap), File::Pagefile), Place::TitleHeaps);
        assert_eq!(place(Kind::Private, true, false, None, File::Pagefile), Place::ConsoleOther);
        assert_eq!(place(Kind::Mapped, true, false, None, File::Pagefile), Place::TitlePages);
        assert_eq!(place(Kind::Mapped, false, false, Some(Owner::TitleView), File::Pagefile), Place::TitleViews);
        assert_eq!(place(Kind::Mapped, false, false, None, file_of(Some("Fc52A9.NVPH"))), Place::DriverCache);
        assert_eq!(place(Kind::Mapped, false, false, None, file_of(Some("host-pipelines.bin"))), Place::Library);
        assert_eq!(place(Kind::Mapped, false, false, None, file_of(None)), Place::Sections);
        assert_eq!(place(Kind::Mapped, false, false, None, file_of(Some("a.rpf"))), Place::OtherFiles);
        assert_eq!(place(Kind::Private, false, true, Some(Owner::D3d12), File::Pagefile), Place::D3d12Wc);
        assert_eq!(place(Kind::Private, false, false, Some(Owner::D3d12), File::Pagefile), Place::D3d12Wb);
        assert_eq!(place(Kind::Private, false, true, None, File::Pagefile), Place::OtherWc);
        assert_eq!(place(Kind::Private, false, false, None, File::Pagefile), Place::OtherPrivate);
        assert_eq!(place(Kind::Image, true, false, None, File::Pagefile), Place::Images);
        assert!(PLACES.iter().all(|(p, _)| PLACES.iter().filter(|(q, _)| q == p).count() == 1));
    }

    #[test]
    fn pages_are_looked_at_by_one_stride() {
        assert_eq!(stride(0), 1);
        assert_eq!(stride(SAMPLES * PAGE), 1);
        assert_eq!(stride(SAMPLES * PAGE + PAGE), 2);
        assert_eq!(stride(24 << 30), (24u64 << 30) / PAGE / SAMPLES);
        let pages: Vec<usize> = sampled_pages(0x10000, 5 * PAGE, 2).collect();
        assert_eq!(pages, vec![0x10000, 0x12000, 0x14000]);
        assert_eq!(sampled_pages(0x10000, 100, 8).collect::<Vec<_>>(), vec![0x10000], "the first page in any case");
        let total: u64 = 24 << 30;
        let n: usize = sampled_pages(0, total, stride(total)).count();
        assert!((n as u64) <= SAMPLES && (n as u64) > SAMPLES / 2);
    }

    #[test]
    fn what_is_in_memory_is_the_share_of_pages_found() {
        assert_eq!(resident_of(64 << 20, 4, 1), 16 << 20);
        assert_eq!(resident_of(64 << 20, 4, 4), 64 << 20);
        assert_eq!(resident_of(64 << 20, 0, 0), 0);
        assert_eq!(resident_of(10, 3, 5), 10, "never more than all of it");
        assert_eq!(resident_of(u64::MAX, 2, 1), u64::MAX / 2);
    }

    #[test]
    fn the_biggest_classes_are_named_and_the_rest_summed() {
        let rows: Vec<Row> = (0..20u64)
            .map(|i| Row { class: format!("c{i}"), alive: 1 + i % 2, bytes: i << 20, made: 3 })
            .chain([Row { class: "gone".into(), alive: 0, bytes: 0, made: 5 }])
            .collect();
        let (text, n, bytes) = listed(&rows);
        assert!(text.starts_with("c19 2 (19 MB), c18 1 (18 MB)"));
        assert!(text.ends_with("6 more classes 9 (15 MB)"), "{text}");
        assert!(!text.contains("gone"));
        assert_eq!(n, 30);
        assert_eq!(bytes, (0..20u64).sum::<u64>() << 20);
        assert_eq!(listed(&[]).0, "none");
    }

    #[test]
    fn the_cards_rest_is_what_no_count_names() {
        assert_eq!(card_rest(9_283 << 20, 8_400 << 20, 6_000 << 20), (2_400 << 20, 904));
        assert_eq!(card_rest(1000, 500, 900), (0, 500), "named over the use: none");
        assert_eq!(card_rest(0, 10, 0), (10, 10_000), "no budget");
    }
}
