//! The console's physical pages on the host: `XMemAllocatePhysicalPages` hands out page numbers
//! for 64 KiB of memory each, and the title maps them, once or many times, into reservations it
//! made mappable (docs/core/ARCHITECTURE.md, section 13; the ABI in the captain Drive's
//! handoffs/xmem-abi.md).
//!
//! The pages are pagefile-backed sections, one per allocation that needed new pages, with page
//! numbers (here in 64 KiB units; `xmem.rs` hands the title 4 KiB frame numbers) that follow the
//! section's offsets, made whole clusters of 32 and closed when all their
//! pages are freed. Pages a title allocates together are one section, so the GPU can open them as
//! one heap however the title maps them. Each view is registered with `xsemu_memory::sections`
//! (its section and offset) while it is mapped, and a section stays open while any view of it is. A mappable reservation is
//! a host placeholder; mapping a page splits a 64 KiB (or, for 2 MiB pages, a 2 MiB) piece off it
//! and replaces that piece with a view of the page's section, and unmapping puts the placeholder
//! back. A page mapped at several addresses is one copy, as on the console, and all its mappings
//! must have the same cache attribute. The pages are charged to `title.heap` while allocated.
//!
//! The GPU's page pools remap pages in batches (`xsemu_memory::pages`): each destination page
//! becomes another view of the page mapped at its source address, with the source's cache
//! attribute, so the one-attribute rule holds. Views in a 64 KiB-page reservation are all one page,
//! so a placeholder piece is only ever split off, never joined again; releasing the reservation
//! frees each piece.
//!
//! A graphics reservation of 64 KiB pages with nothing committed is a placeholder too, so the page
//! pools can remap into it. The title's commits there are pages of the Core's own, allocated and
//! from sections of their own charged to `title.graphics`, mapped like the title's, so the
//! memory stays sections the GPU can open whatever the pieces;
//! each is freed once no view of it is left (decommitted, or remapped over). A page given again
//! after it was freed is zeroed when committed.
//!
//! The title's pages are committed on use (`memory.commit_on_use`, on by default): their sections
//! are only reserved, and a page is committed, and charged to `title.heap`, the first time anything
//! touches it. A touch through a view faults, and the handler commits the page through that view
//! and resumes the access. What reaches the pages without faulting commits them first through
//! [`xsemu_memory::commit`]: the OS writing from the kernel, write tracking arming them, the title's
//! `VirtualProtect`, and the GPU opening a section's bytes as a heap. A section can't decommit, so a
//! page stays committed until its section closes. With `memory.commit_at_map` (off by default), a
//! page is committed when the title maps it instead, through the Core's view of its section, so a
//! first touch through the mapping doesn't fault; one the host can't commit then is left to its
//! first touch. The commits' sections (`title.graphics`) are committed whole: the title committed
//! those pages itself.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MEM_COMMIT, MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEMORY_BASIC_INFORMATION,
    MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile3, MemoryRegionInfo, PAGE_EXECUTE_READWRITE, PAGE_READWRITE, QueryVirtualMemoryInformation,
    SEC_COMMIT, SEC_RESERVE, UnmapViewOfFile2, VIRTUAL_FREE_TYPE, VirtualAlloc, VirtualFree, VirtualQuery, WIN32_MEMORY_REGION_INFORMATION,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::PCWSTR;
use xsemu_memory::pages::{self, Remap, RemapError};
use xsemu_memory::sections::{self, Section};
use xsemu_memory::watch;
use xsemu_telemetry::{Charge, Owner, charge_section};

use crate::spans::{Spans, merged};

pub const PAGE: u64 = 0x1_0000;
/// Page numbers per 2 MiB cluster, and per section.
pub const CLUSTER: u64 = 32;
/// The first page number: 0 means "unmap" in `XMemMapPhysicalPagesScatter`'s page array.
const FIRST: u64 = 0x100;

pub const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
pub const ERROR_INVALID_PARAMETER: u32 = 87;

/// One section: `pages` page numbers from the one it is kept under, a whole number of clusters.
struct Pool {
    /// Its id in `xsemu_memory::sections`, where its views are registered for the GPU.
    id: u64,
    pages: u64,
    section: usize,
    /// How many views of it are mapped: its handle stays open while any is.
    mapped: u64,
    /// Whose pages it holds: the title's (`title.heap`), or its graphics commits'
    /// (`title.graphics`); the two never share a section.
    owner: Owner,
    /// Which of its pages are committed, shared with the fault handler ([`BITS`]).
    bits: Arc<Bits>,
}

/// Which of a section's pages are committed, a bit each: all of a section committed whole, the ones used so far of one
/// committed on use. The fault handler reads and sets them without [`PHYSICAL`]. It also holds the section mapped whole
/// at an address of the Core's own until the section is closed and no write through it is left.
struct Bits {
    /// The section's first page number.
    first: u64,
    pages: u64,
    /// Where the whole section is mapped for the Core: page `n` of it is at `core + n * PAGE`.
    core: u64,
    /// Which of its pages are allocated: changed under [`PHYSICAL`], read without it too.
    used: Box<[AtomicU64]>,
    backed: Box<[AtomicU64]>,
    /// How many of its pages are committed, charged to the section's owner.
    count: AtomicU64,
    charge: Mutex<Charge>,
}

impl Drop for Bits {
    fn drop(&mut self) {
        watch::unmapped(self.core, self.pages * PAGE);
        // SAFETY: the section's view of the Core's, mapped when it was made; nothing writes through it any more.
        let _ = unsafe {
            UnmapViewOfFile2(GetCurrentProcess(), MEMORY_MAPPED_VIEW_ADDRESS { Value: self.core as *mut c_void }, Default::default())
        };
    }
}

impl Bits {
    /// Commits page `n` through the Core's view if it isn't yet: whether this call counted it, or the host's error.
    fn commit(&self, n: u64) -> Result<bool, u32> {
        if self.is_backed(n) {
            return Ok(false);
        }
        // SAFETY: commits one page of the section through the Core's view of it, mapped read-write for the section's life.
        if unsafe { VirtualAlloc(Some((self.core + n * PAGE) as *const c_void), PAGE as usize, MEM_COMMIT, PAGE_READWRITE) }.is_null() {
            return Err(last_error());
        }
        Ok(self.back(n))
    }

    fn is_used(&self, n: u64) -> bool {
        self.used[(n / 64) as usize].load(Ordering::Acquire) & (1 << (n % 64)) != 0
    }

    fn is_backed(&self, n: u64) -> bool {
        self.backed[(n / 64) as usize].load(Ordering::Acquire) & (1 << (n % 64)) != 0
    }

    /// Counts page `n` committed; false if it already was.
    fn back(&self, n: u64) -> bool {
        let bit = 1 << (n % 64);
        if self.backed[(n / 64) as usize].fetch_or(bit, Ordering::AcqRel) & bit != 0 {
            return false;
        }
        self.count.fetch_add(1, Ordering::AcqRel);
        let mut charge = self.charge.lock().unwrap_or_else(|e| e.into_inner());
        charge.resize(self.count.load(Ordering::Acquire) * PAGE);
        true
    }
}

/// Every section's [`Bits`], by its id in `xsemu_memory::sections`: what the fault handler reads instead of
/// [`PHYSICAL`].
static BITS: RwLock<BTreeMap<u64, Arc<Bits>>> = RwLock::new(BTreeMap::new());

/// The same, by the section's first page number: what DirectStorage finds a page's address of the Core's in.
static CORE: RwLock<BTreeMap<u64, Arc<Bits>>> = RwLock::new(BTreeMap::new());

/// The addresses whose views are being changed: the fault handler reads a view only outside them.
static CHANGING: Spans = Spans::new();

impl Pool {
    fn is_used(&self, n: u64) -> bool {
        self.bits.is_used(n)
    }

    fn set(&mut self, n: u64, on: bool) {
        let (word, bit) = ((n / 64) as usize, 1u64 << (n % 64));
        if on {
            self.bits.used[word].fetch_or(bit, Ordering::AcqRel)
        } else {
            self.bits.used[word].fetch_and(!bit, Ordering::AcqRel)
        };
    }

    fn free_pages(&self) -> u64 {
        self.pages - self.bits.used.iter().map(|w| u64::from(w.load(Ordering::Acquire).count_ones())).sum::<u64>()
    }

    fn is_backed(&self, n: u64) -> bool {
        self.bits.is_backed(n)
    }
}

/// Whether the title's new sections are reserved and committed on use (`memory.commit_on_use`).
static ON_USE: AtomicBool = AtomicBool::new(true);

/// Sets `memory.commit_on_use` for sections made from now on.
pub fn set_commit_on_use(on: bool) {
    ON_USE.store(on, Ordering::Relaxed);
}

/// Whether a page committed on use is committed when the title maps it, rather than at its first touch
/// (`memory.commit_at_map`).
static AT_MAP: AtomicBool = AtomicBool::new(false);

/// Sets `memory.commit_at_map` for views mapped from now on.
pub fn set_commit_at_map(on: bool) {
    AT_MAP.store(on, Ordering::Relaxed);
}

/// One view: the page (or the first of a 2 MiB cluster) at an address, and its size in pages.
#[derive(Clone, Copy)]
struct View {
    page: u64,
    pages: u64,
    /// The cache attribute it was mapped with (`PAGE_NOCACHE`, `PAGE_WRITECOMBINE` or neither).
    cache: u32,
    /// The host protection it was mapped with, which a page committed on use through it gets.
    protect: u32,
}

/// A view a remap replaced, with the protection the title saw on each host page of it.
type Held = (View, [u32; 16]);

#[derive(Default)]
struct Physical {
    /// By first page number.
    pools: BTreeMap<u64, Pool>,
    views: BTreeMap<u64, View>,
    /// How many views map each page with each cache attribute, by (page, attribute).
    aliases: BTreeMap<(u64, u32), u64>,
    /// The pages commits took, with how many views each has.
    committed: BTreeMap<u64, u64>,
    /// The pages commits took that no view is left of, for [`Physical::sweep`].
    unviewed: BTreeSet<u64>,
    /// Pages freed since they were last given, whose contents are someone's.
    dirty: BTreeSet<u64>,
}

static PHYSICAL: Mutex<Physical> = Mutex::new(Physical {
    pools: BTreeMap::new(),
    views: BTreeMap::new(),
    aliases: BTreeMap::new(),
    committed: BTreeMap::new(),
    unviewed: BTreeSet::new(),
    dirty: BTreeSet::new(),
});

const HOST_PAGE: u64 = 0x1000;

/// The protection the title sees on each host page of the 64 KiB page at `at`.
fn seen(at: u64) -> [u32; 16] {
    let mut seen = [0; 16];
    let mut i = 0;
    while i < seen.len() {
        let page = at + i as u64 * HOST_PAGE;
        let mut m = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: queries this process's own address space into `m`.
        let end = match unsafe { VirtualQuery(Some(page as *const c_void), &mut m, size_of::<MEMORY_BASIC_INFORMATION>()) } {
            0 => at + PAGE,
            _ => m.BaseAddress as u64 + m.RegionSize as u64,
        };
        while i < seen.len() && at + i as u64 * HOST_PAGE < end {
            seen[i] = watch::title_protection(at + i as u64 * HOST_PAGE).unwrap_or(m.Protect.0);
            i += 1;
        }
    }
    seen
}

fn last_error() -> u32 {
    // SAFETY: reads this thread's last error.
    unsafe { GetLastError() }.0
}

thread_local! {
    /// Whether this thread holds [`PHYSICAL`]: a fault it takes then is never answered by
    /// committing, which would wait on the lock it holds.
    static HOLDING: Cell<bool> = const { Cell::new(false) };
}

/// [`PHYSICAL`], held.
struct Locked(std::sync::MutexGuard<'static, Physical>);

impl std::ops::Deref for Locked {
    type Target = Physical;
    fn deref(&self) -> &Physical {
        &self.0
    }
}

impl std::ops::DerefMut for Locked {
    fn deref_mut(&mut self) -> &mut Physical {
        &mut self.0
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        HOLDING.set(false);
    }
}

fn physical() -> Locked {
    let held = Locked(PHYSICAL.lock().unwrap_or_else(|e| e.into_inner()));
    HOLDING.set(true);
    held
}

/// Gives the committed page at `at` the title's protection `protect`, as its `VirtualProtect`.
fn title_protect(at: u64, protect: u32) -> Result<(), u32> {
    watch::virtual_protect(at, PAGE, protect).map(|_| ()).map_err(|e| e.code().0 as u32 & 0xffff)
}

impl Physical {
    /// The pool holding `page`, and the page's index in it.
    fn pool_of(&self, page: u64) -> Option<(u64, u64)> {
        let (&first, pool) = self.pools.range(..=page).next_back()?;
        (page < first + pool.pages).then_some((first, page - first))
    }

    /// A section of `pages` page numbers, at the lowest free page numbers that fit.
    fn new_pool(&mut self, pages: u64, owner: Owner) -> Result<u64, u32> {
        let mut first = FIRST;
        for (&start, pool) in &self.pools {
            if start - first >= pages {
                break;
            }
            first = start + pool.pages;
        }
        let bytes = pages * PAGE;
        install_core_views();
        let on_use = owner == Owner::TitleHeap && ON_USE.load(Ordering::Relaxed);
        if on_use {
            on_use::install();
        }
        // SAFETY: a pagefile-backed section, committed at once or reserved and committed on use,
        // closed when its pages are all freed (views keep it alive until they go). It allows every
        // protection a view may ask, executable ones too; each view has its own.
        let section = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_EXECUTE_READWRITE | if on_use { SEC_RESERVE } else { SEC_COMMIT },
                (bytes >> 32) as u32,
                bytes as u32,
                PCWSTR::null(),
            )
        }
        .map_err(|_| ERROR_NOT_ENOUGH_MEMORY)?;
        // SAFETY: the whole section, read-write, at an address the OS picks; reserved only where the section is.
        let core = unsafe {
            MapViewOfFile3(section, Some(GetCurrentProcess()), None, 0, bytes as usize, Default::default(), PAGE_READWRITE.0, None)
        }
        .Value as u64;
        if core == 0 {
            let code = last_error();
            // SAFETY: the section just made, with no view.
            let _ = unsafe { CloseHandle(section) };
            return Err(code);
        }
        watch::core_mapped(core, bytes, first * PAGE);
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let bits = Arc::new(Bits {
            first,
            pages,
            core,
            used: (0..pages.div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            backed: (0..pages.div_ceil(64)).map(|_| AtomicU64::new(if on_use { 0 } else { u64::MAX })).collect(),
            count: AtomicU64::new(if on_use { 0 } else { pages }),
            charge: Mutex::new(charge_section(owner, if on_use { 0 } else { bytes })),
        });
        let pool =
            Pool { id: NEXT.fetch_add(1, Ordering::Relaxed), pages, section: section.0 as usize, mapped: 0, owner, bits: bits.clone() };
        BITS.write().unwrap_or_else(|e| e.into_inner()).insert(pool.id, bits.clone());
        CORE.write().unwrap_or_else(|e| e.into_inner()).insert(first, bits);
        self.pools.insert(first, pool);
        Ok(first)
    }

    /// Up to `count` pages (whole clusters with `clusters`), all from one section: one with room
    /// for all of them, else a new one. When the budget leaves no room for a new section that
    /// big, the bigger of what one has free and what the budget allows; fewer than asked then,
    /// and an error if none could be had.
    fn allocate(&mut self, count: u64, clusters: bool, budget: u64) -> Result<Vec<u64>, u32> {
        self.take(Owner::TitleHeap, count, clusters, budget)
    }

    /// [`Physical::allocate`] from `owner`'s sections.
    fn take(&mut self, owner: Owner, count: u64, clusters: bool, budget: u64) -> Result<Vec<u64>, u32> {
        if count == 0 || (clusters && !count.is_multiple_of(CLUSTER)) {
            return Err(ERROR_INVALID_PARAMETER);
        }
        // The section with the most free pages, unless asked for whole clusters.
        let roomiest = self
            .pools
            .iter()
            .filter(|(_, p)| !clusters && p.owner == owner)
            .map(|(&first, p)| (p.free_pages(), first))
            .filter(|&(free, _)| free > 0)
            .max_by_key(|&(free, first)| (free, std::cmp::Reverse(first)));
        let fresh = count.next_multiple_of(CLUSTER).min(budget / PAGE / CLUSTER * CLUSTER);
        let free = roomiest.map_or(0, |(free, _)| free);
        let first = match roomiest {
            // All of them from one, or, short of budget, more than a new section could give.
            Some((_, first)) if free >= count || free >= fresh => first,
            _ if fresh == 0 => return Err(ERROR_NOT_ENOUGH_MEMORY),
            _ => match self.new_pool(fresh, owner) {
                Ok(first) => first,
                Err(code) => roomiest.map(|(_, first)| first).ok_or(code)?,
            },
        };
        let pool = self.pools.get_mut(&first).expect("found or made");
        let mut given = Vec::new();
        for n in 0..pool.pages {
            if given.len() as u64 == count {
                break;
            }
            if !pool.is_used(n) {
                pool.set(n, true);
                given.push(first + n);
            }
        }
        if clusters {
            given.truncate(given.len() / CLUSTER as usize * CLUSTER as usize);
        }
        Ok(given)
    }

    /// Frees each allocated page in `pages`; returns how many were.
    fn free(&mut self, pages: &[u64]) -> usize {
        let mut freed = 0;
        for &page in pages {
            let Some((first, n)) = self.pool_of(page) else { continue };
            let pool = self.pools.get_mut(&first).expect("found");
            if !pool.is_used(n) {
                continue;
            }
            pool.set(n, false);
            self.dirty.insert(page);
            freed += 1;
            self.retire(first);
        }
        freed
    }

    /// Closes the section at `first` once none of its pages is allocated or mapped.
    fn retire(&mut self, first: u64) {
        if self.pools.get(&first).is_some_and(|p| p.mapped == 0 && p.free_pages() == p.pages) {
            let pool = self.pools.remove(&first).expect("present");
            BITS.write().unwrap_or_else(|e| e.into_inner()).remove(&pool.id);
            CORE.write().unwrap_or_else(|e| e.into_inner()).remove(&first);
            let gone: Vec<u64> = self.dirty.range(first..first + pool.pages).copied().collect();
            gone.iter().for_each(|page| _ = self.dirty.remove(page));
            // SAFETY: the section's handle, closed once, with no view of the title's left; the Core's goes with its `Bits`.
            let _ = unsafe { CloseHandle(HANDLE(pool.section as *mut c_void)) };
        }
    }

    /// Takes the view at `at` away, putting the placeholder back.
    fn unmap(&mut self, at: u64) -> Result<(), u32> {
        let Some(&View { pages, .. }) = self.views.get(&at) else { return Ok(()) };
        let _changing = CHANGING.hold(vec![(at, at + pages * PAGE)]);
        let Some(view) = self.views.remove(&at) else { return Ok(()) };
        self.alias(&view, false);
        if let Some(views) = self.committed.get_mut(&view.page) {
            *views -= 1;
            if *views == 0 {
                self.unviewed.insert(view.page);
            }
        }
        sections::remove(at, view.pages * PAGE);
        // SAFETY: a view this module mapped over a placeholder at `at`.
        let unmapped = unsafe {
            UnmapViewOfFile2(GetCurrentProcess(), MEMORY_MAPPED_VIEW_ADDRESS { Value: at as *mut c_void }, MEM_PRESERVE_PLACEHOLDER)
        };
        watch::replaced(at, view.pages * PAGE);
        watch::unmapped(at, view.pages * PAGE);
        if let Some((first, _)) = self.pool_of(view.page) {
            self.pools.get_mut(&first).expect("found").mapped -= 1;
            self.retire(first);
        }
        unmapped.map_err(|_| ERROR_INVALID_PARAMETER)
    }

    /// Maps `page` (with `pages` 32, the cluster it starts) at `at`, over a placeholder, with
    /// the host protection `protect`; an existing view there goes first.
    fn map(&mut self, at: u64, page: u64, pages: u64, protect: u32, cache: u32) -> Result<(), u32> {
        let (first, n) = self.pool_of(page).ok_or(ERROR_INVALID_PARAMETER)?;
        let pool = &self.pools[&first];
        if (pages == CLUSTER && !n.is_multiple_of(CLUSTER)) || !(n..n + pages).all(|i| i < pool.pages && pool.is_used(i)) {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let own = self.views.get(&at).copied();
        let clash = (page..page + pages).any(|p| {
            self.aliases.range((p, 0)..=(p, u32::MAX)).any(|(&(_, c), &n)| {
                let replaced = own.is_some_and(|v| v.cache == c && v.page <= p && p < v.page + v.pages);
                c != cache && n > u64::from(replaced)
            })
        });
        if clash {
            return Err(ERROR_INVALID_PARAMETER);
        }
        self.place(at, page, pages, protect, cache).map_err(|_| ERROR_INVALID_PARAMETER)
    }

    /// Maps `page` and the `pages - 1` after it at `at`, replacing what is there; the host's
    /// error code if it refuses.
    fn place(&mut self, at: u64, page: u64, pages: u64, protect: u32, cache: u32) -> Result<(), u32> {
        let (first, n) = self.pool_of(page).ok_or(ERROR_INVALID_PARAMETER)?;
        let _changing = CHANGING.hold(vec![(at, at + pages * PAGE)]);
        let section = HANDLE(self.pools[&first].section as *mut c_void);
        self.unmap(at)?;
        let len = pages * PAGE;
        if placeholder_at(at)? != (at, len) {
            // SAFETY: splits [at, at + len) off the placeholder holding it.
            unsafe { VirtualFree(at as *mut c_void, len as usize, VIRTUAL_FREE_TYPE(MEM_RELEASE.0 | 0x2)) }.map_err(|_| last_error())?;
        }
        // SAFETY: replaces the placeholder at `at`, exactly `len` bytes, with a view of the page.
        let view = unsafe {
            MapViewOfFile3(
                section,
                Some(GetCurrentProcess()),
                Some(at as *const c_void),
                n * PAGE,
                len as usize,
                MEM_REPLACE_PLACEHOLDER,
                protect,
                None,
            )
        };
        if view.Value.is_null() {
            return Err(last_error());
        }
        let view = View { page, pages, cache, protect };
        self.views.insert(at, view);
        self.alias(&view, true);
        if let Some(views) = self.committed.get_mut(&page) {
            *views += 1;
            self.unviewed.remove(&page);
        }
        let pool = self.pools.get_mut(&first).expect("found");
        pool.mapped += 1;
        let section = Section { id: pool.id, handle: pool.section as isize, size: pool.pages * PAGE };
        sections::insert(at, len, section, n * PAGE);
        watch::replaced(at, len);
        watch::mapped(at, len, page * PAGE);
        if AT_MAP.load(Ordering::Relaxed) {
            let bits = pool.bits.clone();
            for i in 0..pages {
                if let Ok(true) = bits.commit(n + i) {
                    watch::backed((page + i) * PAGE, PAGE);
                }
            }
        }
        Ok(())
    }

    /// Counts `view` in (or, with `add` false, out of) [`Physical::aliases`].
    fn alias(&mut self, view: &View, add: bool) {
        for p in view.page..view.page + view.pages {
            let n = self.aliases.entry((p, view.cache)).or_default();
            if add {
                *n += 1;
            } else {
                *n -= 1;
                if *n == 0 {
                    self.aliases.remove(&(p, view.cache));
                }
            }
        }
    }

    /// The physical page mapped at `va`, a page boundary, with its view's cache attribute.
    fn page_at(&self, va: u64) -> Option<(u64, u32)> {
        let (&a, v) = self.views.range(..=va).next_back()?;
        (va < a + v.pages * PAGE).then(|| (v.page + (va - a) / PAGE, v.cache))
    }

    /// Applies `batch`, each remap's destination pages given the host protection in `protect`,
    /// all of it or none: every source is found first, as the batch's earlier remaps leave it,
    /// and if the host refuses a page, the ones changed before it get what they had back, with
    /// the protections the title saw.
    fn remap(&mut self, batch: &[Remap], protect: &[u32]) -> Result<(u64, u64), RemapError> {
        let mut plan: BTreeMap<u64, (Option<(u64, u32)>, u32)> = BTreeMap::new();
        for (r, &host) in batch.iter().zip(protect) {
            let mut staged = Vec::new();
            for i in 0..r.pages {
                let page = match r.source(i) {
                    None => None,
                    Some(va) if !va.is_multiple_of(PAGE) => return Err(RemapError::Misaligned { at: va }),
                    Some(va) => {
                        let now = plan.get(&va).map_or_else(|| self.page_at(va), |&(page, _)| page);
                        Some(now.ok_or(RemapError::SourceUnmapped { va })?)
                    }
                };
                staged.push((r.at + i * PAGE, (page, host)));
            }
            plan.extend(staged);
        }
        // A fault in a destination waits for the whole batch, as it would see a page between its views otherwise.
        let _changing = CHANGING.hold(merged(plan.keys().map(|&at| (at, at + PAGE)).collect()));
        // Every section the batch maps from, or a destination page leaves, stays open until the
        // batch is done, so a page mapped later or put back still has its section.
        let leaving = plan.keys().filter_map(|at| self.views.get(at).map(|v| v.page));
        let coming = plan.values().filter_map(|(page, _)| page.map(|(page, _)| page));
        let held: Vec<u64> = leaving.chain(coming).filter_map(|page| self.pool_of(page)).map(|(first, _)| first).collect();
        held.iter().for_each(|first| self.pools.get_mut(first).expect("found").mapped += 1);
        let mut changed: Vec<(u64, Option<Held>)> = Vec::new();
        let mut failed = None;
        let (mut mapped, mut unmapped) = (0, 0);
        for (&at, &(page, host)) in &plan {
            let view = self.views.get(&at).copied();
            if view.map(|v| (v.page, v.cache)) == page {
                continue;
            }
            changed.push((at, view.map(|v| (v, seen(at)))));
            let result = match page {
                None => self.unmap(at).inspect(|_| unmapped += 1),
                Some((page, cache)) => self.place(at, page, 1, host, cache).inspect(|_| mapped += 1),
            };
            if let Err(code) = result {
                failed = Some(RemapError::Host { at, code });
                break;
            }
        }
        if failed.is_some() {
            for (at, before) in changed.into_iter().rev() {
                let Some((view, seen)) = before else {
                    let _ = self.unmap(at);
                    continue;
                };
                // A view can't be made more permissive than it was mapped, so it goes back with
                // the reservation's protection and then each host page gets what the title saw.
                let host = plan[&at].1;
                if self.place(at, view.page, view.pages, host, view.cache).is_err() {
                    continue;
                }
                for (i, &protection) in seen.iter().enumerate().filter(|&(_, &p)| p != host) {
                    let _ = watch::virtual_protect(at + i as u64 * HOST_PAGE, HOST_PAGE, protection);
                }
            }
        }
        for first in held {
            self.pools.get_mut(&first).expect("held").mapped -= 1;
            self.retire(first);
        }
        failed.map_or(Ok((mapped, unmapped)), Err)
    }

    /// Frees the pages commits took that no view is left of.
    fn sweep(&mut self) {
        let unviewed = std::mem::take(&mut self.unviewed);
        for page in unviewed {
            if self.committed.get(&page) == Some(&0) {
                self.committed.remove(&page);
                self.free(&[page]);
            }
        }
    }

    /// Commits [at, at + len), whole pages of a graphics reservation, with the host protection
    /// `protect`: pages already committed there get it, every placeholder piece a page of its own
    /// from the commits' sections, zeroed, from at most `budget` bytes more. Refused where a page
    /// pool's page is remapped. Each is mapped with every access and then given `protect`, so the
    /// title can raise it again later, and pages armed for write tracking stay armed.
    fn commit(&mut self, at: u64, len: u64, protect: u32, cache: u32, budget: u64) -> Result<(), u32> {
        let mut again = Vec::new();
        let mut fresh = Vec::new();
        for va in (at..at + len).step_by(PAGE as usize) {
            match self.page_at(va) {
                Some((page, _)) if self.committed.contains_key(&page) => again.push(va),
                Some(_) => return Err(ERROR_INVALID_PARAMETER),
                None => fresh.push(va),
            }
        }
        if !fresh.is_empty() {
            let given = self.take(Owner::TitleGraphics, fresh.len() as u64, false, budget)?;
            for &page in &given {
                self.committed.insert(page, 0);
                self.unviewed.insert(page);
            }
            if given.len() < fresh.len() {
                self.sweep();
                return Err(ERROR_NOT_ENOUGH_MEMORY);
            }
            for (&va, &page) in fresh.iter().zip(&given) {
                let dirty = self.dirty.remove(&page);
                let placed = self.place(va, page, 1, PAGE_EXECUTE_READWRITE.0, cache).and_then(|()| {
                    if dirty {
                        // SAFETY: the page just mapped with every access at `va`, all of it.
                        unsafe { std::ptr::write_bytes(va as *mut u8, 0, PAGE as usize) };
                    }
                    title_protect(va, protect)
                });
                if let Err(code) = placed {
                    fresh.iter().take_while(|&&a| a != va).chain([&va]).for_each(|&a| _ = self.unmap(a));
                    self.sweep();
                    return Err(code);
                }
            }
        }
        again.into_iter().try_for_each(|va| title_protect(va, protect))
    }

    /// Commits bytes `[offset, offset + len)` of the section `id`, mapped at `via`, that aren't yet.
    fn back_section(&mut self, id: u64, offset: u64, len: u64, via: u64) -> Result<(), u32> {
        let Some((&base, pool)) = self.pools.iter().find(|(_, p)| p.id == id) else { return Ok(()) };
        let first = offset / PAGE;
        for n in first..(offset + len).div_ceil(PAGE).min(pool.pages) {
            if pool.is_backed(n) {
                continue;
            }
            let at = via - (offset - first * PAGE) + (n - first) * PAGE;
            // SAFETY: commits one page of the section through a view of it at `via`, which the
            // caller mapped read-write and holds.
            if unsafe { VirtualAlloc(Some(at as *const c_void), PAGE as usize, MEM_COMMIT, PAGE_READWRITE) }.is_null() {
                return Err(last_error());
            }
            if pool.bits.back(n) {
                watch::backed((base + n) * PAGE, PAGE);
            }
        }
        Ok(())
    }

    /// Unmaps every view in [base, base + len), or none if one only partly is: a view is one
    /// page, unmapped whole.
    fn unmap_range(&mut self, base: u64, len: u64) -> Result<(), u32> {
        let end = base.checked_add(len).ok_or(ERROR_INVALID_PARAMETER)?;
        let touched: Vec<(u64, u64)> =
            self.views.range(..end).map(|(&a, v)| (a, a + v.pages * PAGE)).filter(|&(_, view_end)| view_end > base).collect();
        if touched.iter().any(|&(a, view_end)| a < base || view_end > end) {
            return Err(ERROR_INVALID_PARAMETER);
        }
        for (at, _) in touched {
            let _ = self.unmap(at);
        }
        Ok(())
    }
}

/// The bytes of the title's allocated pages not committed yet: the title's own, against its
/// budget, though nothing is charged for them until they're used.
pub fn unbacked() -> u64 {
    let p = physical();
    p.pools
        .values()
        .map(|pool| {
            let bits = &pool.bits;
            bits.used
                .iter()
                .zip(&bits.backed)
                .map(|(u, b)| u64::from((u.load(Ordering::Acquire) & !b.load(Ordering::Acquire)).count_ones()))
                .sum::<u64>()
        })
        .sum::<u64>()
        * PAGE
}

/// Commits every page mapped in `[address, address + len)` that isn't yet, as the title's
/// `VirtualProtect` needs before it changes them.
pub fn back(address: u64, len: u64) {
    let (start, end) = (address / PAGE * PAGE, address.saturating_add(len));
    let pages = sections::within(start, end - start).into_iter().flat_map(|v| (v.address..v.address + v.len).step_by(PAGE as usize));
    for va in pages {
        let committed = if HOLDING.get() { commit_at(va) } else { CHANGING.outside(va, || commit_at(va)) };
        if let Some(Ok(Some(page))) = committed {
            watch::backed(page * PAGE, PAGE);
        }
    }
}

/// The end of the view mapped at `address` and the host protection it was mapped with, for
/// telling the title its pages are committed before they are.
pub fn view_at(address: u64) -> Option<(u64, u32)> {
    let p = physical();
    let (&at, view) = p.views.range(..=address).next_back()?;
    (address < at + view.pages * PAGE).then_some((at + view.pages * PAGE, view.protect))
}

/// Commits the page of a section reserved for commit on use that a view at `va` shows, if it isn't yet, without
/// [`PHYSICAL`]: the fault handler's path, which runs only outside every change in flight ([`CHANGING`]). `None` where
/// no view of one of these sections is, else the page number this call committed (none if it already was), or the
/// host's error. A page committed through any view of its section is committed in every view of it.
fn commit_at(va: u64) -> Option<Result<Option<u64>, u32>> {
    use windows::Win32::System::Memory::{MEM_MAPPED, MEM_RESERVE as RESERVED};
    let at = va / PAGE * PAGE;
    let mut m = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: queries this process's own address space into `m`.
    if unsafe { VirtualQuery(Some(at as *const c_void), &mut m, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 || m.Type != MEM_MAPPED {
        return None;
    }
    let (section, offset) = sections::backing(at, PAGE)?;
    let bits = BITS.read().unwrap_or_else(|e| e.into_inner()).get(&section.id).cloned()?;
    let n = offset / PAGE;
    if m.State == MEM_COMMIT {
        return Some(Ok(bits.back(n).then_some(bits.first + n)));
    }
    if m.State != RESERVED {
        return None;
    }
    // SAFETY: commits one page of a view of a section of this module's, reserved for commit on use, with the
    // protection the view was mapped with.
    if unsafe { VirtualAlloc(Some(at as *const c_void), PAGE as usize, MEM_COMMIT, m.AllocationProtect) }.is_null() {
        return Some(Err(last_error()));
    }
    Some(Ok(bits.back(n).then_some(bits.first + n)))
}

/// Sets the hook [`xsemu_memory::core_view`] calls, once.
fn install_core_views() {
    static SET: std::sync::Once = std::sync::Once::new();
    SET.call_once(|| xsemu_memory::core_view::set(xsemu_memory::core_view::Hooks { page: core_page }));
}

/// The page the title numbers `frame` at the Core's view of its section, committed: found by arithmetic, without
/// [`PHYSICAL`]. Refused where the page isn't allocated.
fn core_page(frame: u64) -> Result<(u64, xsemu_memory::core_view::Hold), u32> {
    if !frame.is_multiple_of(FRAMES) {
        return Err(ERROR_INVALID_PARAMETER);
    }
    let page = frame / FRAMES;
    let bits = CORE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .range(..=page)
        .next_back()
        .filter(|(first, bits)| page < *first + bits.pages)
        .map(|(_, bits)| bits.clone())
        .ok_or(ERROR_INVALID_PARAMETER)?;
    let n = page - bits.first;
    if !bits.is_used(n) {
        return Err(ERROR_INVALID_PARAMETER);
    }
    if bits.commit(n)? {
        watch::backed(page * PAGE, PAGE);
    }
    Ok((bits.core + n * PAGE, bits))
}

/// The console's 4 KiB frames in one of these pages.
const FRAMES: u64 = PAGE / 0x1000;

/// Committing on use: the hooks [`xsemu_memory::commit`] calls, and the fault handler.
mod on_use {
    use std::sync::Once;

    use windows::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
    use windows::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_POINTERS};

    use super::{CHANGING, Cell, HOLDING, physical};

    const CONTINUE_EXECUTION: i32 = -1;
    const CONTINUE_SEARCH: i32 = 0;

    /// Resumes after finding the page already committed and allowing the access, before the fault goes on.
    const RETRIES: u32 = 64;

    thread_local! {
        /// The address this thread last resumed at finding its page already committed, and how many times in a row:
        /// another thread may have committed or remapped it between the fault and the handler.
        static RESUMED: Cell<(u64, u32)> = const { Cell::new((0, 0)) };
    }

    pub fn install() {
        static ADDED: Once = Once::new();
        // SAFETY: the handler has the signature Windows calls and lives for the process. It goes
        // last, after write tracking's, so a write to an armed page never reaches it.
        ADDED.call_once(|| unsafe {
            xsemu_memory::commit::set(xsemu_memory::commit::Hooks {
                range: super::back,
                section: |id, offset, len, via| physical().back_section(id, offset, len, via),
            });
            AddVectoredExceptionHandler(0, Some(on_fault));
        });
    }

    /// Commits the page a fault was on, if it is one of a view's not committed yet, and resumes.
    pub(super) unsafe extern "system" fn on_fault(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: Windows hands the handler a valid record for the exception being dispatched.
        let record = unsafe { &*(*info).ExceptionRecord };
        if record.ExceptionCode != EXCEPTION_ACCESS_VIOLATION || record.NumberParameters < 2 || HOLDING.get() {
            return CONTINUE_SEARCH;
        }
        let va = record.ExceptionInformation[1] as u64;
        let backed = CHANGING.outside(va, || super::commit_at(va));
        if let Some(Ok(Some(page))) = backed {
            xsemu_memory::watch::backed(page * super::PAGE, super::PAGE);
        }
        let backed = backed.map(|b| b.map(|page| page.is_some()));
        let (last, times) = RESUMED.get();
        match backed {
            Some(Ok(true)) => {
                RESUMED.set((0, 0));
                CONTINUE_EXECUTION
            }
            // A first fault here since another address, or one the page now allows: a thread remapping the
            // address or changing its protection was in the middle of it. A repeat on a page that still
            // refuses the access is the access's own.
            Some(Ok(false)) if last != va || (times < RETRIES && allows(va, record.ExceptionInformation[0])) => {
                RESUMED.set((va, if last == va { times + 1 } else { 1 }));
                CONTINUE_EXECUTION
            }
            _ => {
                RESUMED.set((0, 0));
                CONTINUE_SEARCH
            }
        }
    }

    /// Whether the page holding `va` is committed with a protection allowing `access`, an access violation's
    /// first parameter: 0 a read, 1 a write, 8 an execute.
    pub(super) fn allows(va: u64, access: usize) -> bool {
        use windows::Win32::System::Memory::{
            MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
            PAGE_GUARD, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
        };
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: a plain query into a local.
        if unsafe { VirtualQuery(Some(va as *const core::ffi::c_void), &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
            return false;
        }
        if info.State != MEM_COMMIT || info.Protect.0 & PAGE_GUARD.0 != 0 {
            return false;
        }
        let protect = info.Protect.0 & 0xff;
        let write = PAGE_READWRITE.0 | PAGE_WRITECOPY.0 | PAGE_EXECUTE_READWRITE.0 | PAGE_EXECUTE_WRITECOPY.0;
        let execute = PAGE_EXECUTE.0 | PAGE_EXECUTE_READ.0 | PAGE_EXECUTE_READWRITE.0 | PAGE_EXECUTE_WRITECOPY.0;
        let read = write | PAGE_READONLY.0 | PAGE_EXECUTE_READ.0;
        match access {
            0 => protect & read != 0,
            1 => protect & write != 0,
            8 => protect & execute != 0,
            _ => false,
        }
    }
}

/// `XMemAllocatePhysicalPages` for at most `budget` bytes more.
pub fn allocate(count: u64, clusters: bool, budget: u64) -> Result<Vec<u64>, u32> {
    let mut p = physical();
    let given = p.allocate(count, clusters, budget)?;
    given.iter().for_each(|page| _ = p.dirty.remove(page));
    Ok(given)
}

/// Frees the title's pages in `pages`; never the ones its commits took.
pub fn free(pages: &[u64]) -> usize {
    let mut p = physical();
    let title: Vec<u64> = pages.iter().copied().filter(|page| !p.committed.contains_key(page)).collect();
    p.free(&title)
}

pub fn map(at: u64, page: Option<u64>, pages: u64, protect: u32, cache: u32) -> Result<(), u32> {
    let mut p = physical();
    let done = match page {
        Some(page) => p.map(at, page, pages, protect, cache),
        None => p.unmap(at),
    };
    p.sweep();
    done
}

/// Commits [at, at + len) of a graphics reservation: see [`Physical::commit`].
pub fn commit(at: u64, len: u64, protect: u32, cache: u32, budget: u64) -> Result<(), u32> {
    physical().commit(at, len, protect, cache, budget)
}

/// Decommits [at, at + len) of a remappable reservation: its views are unmapped, and the pages
/// commits took freed with their last view.
pub fn decommit(at: u64, len: u64) -> Result<(), u32> {
    let mut p = physical();
    let done = p.unmap_range(at, len);
    p.sweep();
    done
}

/// The placeholder holding `at`, by its base and length. `VirtualQuery` can't say: it describes
/// reserved pages from the page asked about to the end of the placeholder holding it.
fn placeholder_at(at: u64) -> Result<(u64, u64), u32> {
    let mut info = WIN32_MEMORY_REGION_INFORMATION::default();
    // SAFETY: queries this process's own address space into `info`, of the size given.
    unsafe {
        QueryVirtualMemoryInformation(
            GetCurrentProcess(),
            at as *const c_void,
            MemoryRegionInfo,
            (&raw mut info).cast(),
            size_of::<WIN32_MEMORY_REGION_INFORMATION>(),
            None,
        )
    }
    .map_err(|_| last_error())?;
    Ok((info.AllocationBase as u64, info.RegionSize as u64))
}

/// Unmaps every view in a remappable reservation, then releases its placeholders, every piece.
pub fn release(base: u64, len: u64) -> bool {
    let _ = decommit(base, len);
    let mut at = base;
    let mut all = true;
    while at < base + len {
        let mut m = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: queries this process's own address space into `m`.
        if unsafe { VirtualQuery(Some(at as *const c_void), &mut m, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
            return false;
        }
        // SAFETY: releases one placeholder piece of the reservation.
        all &= unsafe { VirtualFree(at as *mut c_void, 0, MEM_RELEASE) }.is_ok();
        at = m.BaseAddress as u64 + m.RegionSize as u64;
    }
    all
}

/// Applies a batch of remaps for the GPU's page pools (`xsemu_memory::pages`), all or none, each
/// remap's pages given the host protection in `protect`, under one lock.
pub fn remap(batch: &[Remap], protect: &[u32]) -> Result<(), RemapError> {
    let mut p = physical();
    let done = p.remap(batch, protect);
    p.sweep();
    drop(p);
    let (mapped, unmapped) = done?;
    pages::STATS.mapped.fetch_add(mapped, Ordering::Relaxed);
    pages::STATS.unmapped.fetch_add(unmapped, Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Held by every test that changes the title's memory charges, so each can measure its own.
    pub(crate) static SERIAL: Mutex<()> = Mutex::new(());

    /// Short of budget for a new section, pages one already has free are still given, fewer than
    /// asked.
    #[test]
    fn free_pages_are_given_when_no_new_section_fits() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut p = Physical::default();
        let pages = p.allocate(64, false, 64 * PAGE).expect("a section of 64");
        assert!(pages.windows(2).all(|w| w[1] == w[0] + 1));
        let odd: Vec<u64> = pages.iter().copied().skip(1).step_by(2).collect();
        assert_eq!(p.free(&odd), 32);
        let again = p.allocate(64, false, 0).expect("the 32 free ones");
        assert_eq!(again, odd);
        assert_eq!(p.allocate(1, false, 0), Err(ERROR_NOT_ENOUGH_MEMORY), "none free, no budget");
        assert_eq!(p.free(&pages), 64);
        assert!(p.pools.is_empty(), "closed once all are free");
    }

    /// The title's pages are committed one at a time as they are first used: a write through a view
    /// faults and commits that page alone, a read of another sees zeros and commits it, a range
    /// asked for is committed whole, and the GPU's view of the section commits the bytes it opens.
    #[test]
    fn pages_are_committed_on_first_use() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        use windows::Win32::System::Memory::{MEM_RESERVE, MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, VirtualAlloc2};

        let backed = |page: u64| {
            let p = physical();
            let (first, _) = p.pool_of(page).expect("allocated");
            p.pools[&first].bits.count.load(Ordering::Acquire)
        };
        let pages = allocate(CLUSTER, false, CLUSTER * PAGE).expect("a section");
        let page = pages[0];
        assert_eq!(backed(page), 0, "none committed while unused");
        let owed = |page: u64| {
            let p = physical();
            let (first, _) = p.pool_of(page).expect("allocated");
            let bits = &p.pools[&first].bits;
            bits.used
                .iter()
                .zip(&bits.backed)
                .map(|(u, b)| u64::from((u.load(Ordering::Acquire) & !b.load(Ordering::Acquire)).count_ones()))
                .sum::<u64>()
        };
        assert_eq!(owed(page), CLUSTER, "all of them the title's, against its budget");
        // SAFETY: a placeholder of four pages, ours.
        let at =
            unsafe { VirtualAlloc2(None, None, (4 * PAGE) as usize, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS.0, None) } as u64;
        assert_ne!(at, 0);
        for i in 0..4 {
            map(at + i * PAGE, Some(page + i), 1, PAGE_READWRITE.0, 0).expect("mapped");
        }
        assert_eq!(view_at(at + 0x10), Some((at + PAGE, PAGE_READWRITE.0)));

        // SAFETY: a mapped view of the page, read-write.
        unsafe { ((at + 0x10) as *mut u64).write_volatile(0x1234) };
        assert_eq!(backed(page), 1, "the written page alone");
        assert_eq!(owed(page), CLUSTER - 1, "and no longer owed apart from its charge");
        // SAFETY: as above, the next page.
        assert_eq!(unsafe { ((at + PAGE + 8) as *const u64).read_volatile() }, 0);
        assert_eq!(backed(page), 2, "and the one read");

        back(at + 2 * PAGE + 0x100, 0x10);
        assert_eq!(backed(page), 3, "a range asked for before it's reached without faulting");

        let id = {
            let p = physical();
            let (first, _) = p.pool_of(page).expect("allocated");
            p.pools[&first].id
        };
        let n = page - physical().pool_of(page).expect("allocated").0;
        // The GPU's own view is stood in for by the title's mapping of the same bytes.
        assert_eq!(physical().back_section(id, (n + 3) * PAGE, PAGE, at + 3 * PAGE), Ok(()));
        assert_eq!(backed(page), 4, "the bytes a heap opens");
        // SAFETY: as above, committed through the section.
        assert_eq!(unsafe { ((at + 3 * PAGE) as *const u64).read_volatile() }, 0);
        assert_eq!(backed(page), 4, "nothing more once committed");
        // SAFETY: the first page again, as written.
        assert_eq!(unsafe { ((at + 0x10) as *const u64).read_volatile() }, 0x1234);

        assert!(release(at, 4 * PAGE));
        assert_eq!(free(&pages), CLUSTER as usize);
    }

    /// With `memory.commit_at_map`, mapping a page commits it through the Core's view of its section, before
    /// anything touches it, and counts it once; without it, a page waits for its first touch.
    #[test]
    fn a_page_is_committed_when_mapped_with_commit_at_map() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        use windows::Win32::System::Memory::{MEM_RESERVE, MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, VirtualAlloc2};

        let backed = |page: u64| {
            let p = physical();
            let (first, _) = p.pool_of(page).expect("allocated");
            p.pools[&first].bits.count.load(Ordering::Acquire)
        };
        let pages = allocate(CLUSTER, false, CLUSTER * PAGE).expect("a section");
        // SAFETY: a placeholder of three pages, ours.
        let at =
            unsafe { VirtualAlloc2(None, None, (3 * PAGE) as usize, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS.0, None) } as u64;
        assert_ne!(at, 0);
        map(at, Some(pages[0]), 1, PAGE_NOACCESS.0, 0).expect("mapped");
        assert_eq!(backed(pages[0]), 0, "off: not until it is touched");
        set_commit_at_map(true);
        map(at + PAGE, Some(pages[1]), 1, PAGE_NOACCESS.0, 0).expect("mapped");
        map(at + 2 * PAGE, Some(pages[1]), 1, PAGE_READWRITE.0, 0).expect("mapped again");
        set_commit_at_map(false);
        assert_eq!(backed(pages[0]), 1, "on: committed as it is mapped, with no access to touch it through, once");
        // SAFETY: the second mapping of the page, read-write and committed.
        assert_eq!(unsafe { ((at + 2 * PAGE) as *const u64).read_volatile() }, 0);
        assert_eq!(backed(pages[0]), 1, "a touch commits nothing more");

        assert!(release(at, 3 * PAGE));
        assert_eq!(free(&pages), CLUSTER as usize);
    }

    /// A fault commits its page while another thread holds the mapping lock, as a remap batch does, and waits only
    /// while a change covers its own address.
    #[test]
    fn a_fault_commits_while_the_mapping_lock_is_held_and_waits_only_for_a_change_to_its_address() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        use std::sync::mpsc;
        use std::time::Duration;
        use windows::Win32::System::Memory::{MEM_RESERVE, MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, VirtualAlloc2};

        let pages = allocate(CLUSTER, false, CLUSTER * PAGE).expect("a section");
        // SAFETY: a placeholder of two pages, ours.
        let at =
            unsafe { VirtualAlloc2(None, None, (2 * PAGE) as usize, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS.0, None) } as u64;
        assert_ne!(at, 0);
        for i in 0..2 {
            map(at + i * PAGE, Some(pages[i as usize]), 1, PAGE_READWRITE.0, 0).expect("mapped");
        }
        let touch = |va: u64| {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                // SAFETY: a mapped view of a page of ours, read-write.
                unsafe { (va as *mut u64).write_volatile(0x5a) };
                let _ = tx.send(());
            });
            rx
        };
        let lock = physical();
        touch(at + 0x10).recv_timeout(Duration::from_secs(10)).expect("the fault commits without the mapping lock");
        let changing = CHANGING.hold(vec![(at + PAGE, at + 2 * PAGE)]);
        let waiting = touch(at + PAGE + 8);
        assert!(waiting.recv_timeout(Duration::from_millis(300)).is_err(), "a fault inside a change waits for it");
        drop(changing);
        waiting.recv_timeout(Duration::from_secs(10)).expect("and goes on once it ends");
        drop(lock);
        let p = physical();
        let (first, _) = p.pool_of(pages[0]).expect("allocated");
        assert_eq!(p.pools[&first].bits.count.load(Ordering::Acquire), 2, "each page counted once");
        drop(p);
        assert!(release(at, 2 * PAGE));
        assert_eq!(free(&pages), CLUSTER as usize);
    }

    /// A fault on a page already committed resumes for as long as the page allows the access, however often in a
    /// row at one address (another thread remapped it or changed its protection between the fault and the handler,
    /// or this thread resumed there long before), and goes on once the page refuses it.
    #[test]
    fn a_fault_on_a_committed_page_resumes_while_the_page_allows_the_access() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        use windows::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
        use windows::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_POINTERS, EXCEPTION_RECORD};
        use windows::Win32::System::Memory::{
            MEM_RESERVE, MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, PAGE_PROTECTION_FLAGS, PAGE_READONLY, VirtualAlloc2, VirtualProtect,
        };

        let pages = allocate(CLUSTER, false, CLUSTER * PAGE).expect("a section");
        // SAFETY: a placeholder of one page, ours.
        let at = unsafe { VirtualAlloc2(None, None, PAGE as usize, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS.0, None) } as u64;
        assert_ne!(at, 0);
        map(at, Some(pages[0]), 1, PAGE_READWRITE.0, 0).expect("mapped");
        back(at, PAGE);
        let ask = |access: usize| {
            let mut record = EXCEPTION_RECORD { ExceptionCode: EXCEPTION_ACCESS_VIOLATION, NumberParameters: 2, ..Default::default() };
            record.ExceptionInformation[0] = access;
            record.ExceptionInformation[1] = (at + 0x20) as usize;
            let mut context = CONTEXT::default();
            let mut pointers = EXCEPTION_POINTERS { ExceptionRecord: &mut record, ContextRecord: &mut context };
            // SAFETY: a well-formed record and context that outlive the call.
            unsafe { on_use::on_fault(&mut pointers) }
        };
        assert_eq!(ask(1), -1, "a first write fault on the committed page resumes");
        assert_eq!(ask(1), -1, "and a repeat, since the page allows writes");
        let mut old = PAGE_PROTECTION_FLAGS::default();
        // SAFETY: our own mapped page.
        unsafe { VirtualProtect(at as *const c_void, PAGE as usize, PAGE_READONLY, &mut old) }.expect("protected");
        assert_eq!(ask(1), 0, "a repeat the page refuses goes on");
        assert!(on_use::allows(at, 0) && !on_use::allows(at, 1) && !on_use::allows(at, 8));

        assert!(release(at, PAGE));
        assert_eq!(free(&pages), CLUSTER as usize);
    }

    /// A page is mapped at the end of a placeholder, or in its middle, as well as at its start: the
    /// piece it replaces is split off whichever end it is at.
    #[test]
    fn a_page_maps_anywhere_in_a_placeholder() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        use windows::Win32::System::Memory::{MEM_RESERVE, MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, VirtualAlloc2};

        let pages = allocate(CLUSTER, false, CLUSTER * PAGE).expect("a section");
        // SAFETY: a placeholder of four pages, ours.
        let at =
            unsafe { VirtualAlloc2(None, None, (4 * PAGE) as usize, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS.0, None) } as u64;
        assert_ne!(at, 0);
        assert_eq!(placeholder_at(at + 3 * PAGE), Ok((at, 4 * PAGE)));
        for i in [3, 1, 2, 0] {
            map(at + i * PAGE, Some(pages[i as usize]), 1, PAGE_READWRITE.0, 0).expect("mapped");
        }
        for i in 0..4u64 {
            // SAFETY: each page is a mapped view now, read-write.
            unsafe { ((at + i * PAGE) as *mut u64).write_volatile(i + 1) };
        }
        // SAFETY: as above.
        assert_eq!(unsafe { ((at + 3 * PAGE) as *const u64).read_volatile() }, 4);
        assert!(release(at, 4 * PAGE));
        assert_eq!(free(&pages), CLUSTER as usize);
    }
}
