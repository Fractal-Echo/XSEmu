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
//! page stays committed until its section closes. The commits' sections (`title.graphics`) are
//! committed whole: the title committed those pages itself.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MEM_COMMIT, MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE, MEM_RESERVE_PLACEHOLDER,
    MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile3, MemoryRegionInfo, PAGE_EXECUTE_READWRITE, PAGE_NOACCESS,
    PAGE_PROTECTION_FLAGS, PAGE_READWRITE, QueryVirtualMemoryInformation, SEC_COMMIT, SEC_RESERVE, UnmapViewOfFile2, VIRTUAL_FREE_TYPE,
    VirtualAlloc, VirtualAlloc2, VirtualFree, VirtualQuery, WIN32_MEMORY_REGION_INFORMATION,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::PCWSTR;
use xsemu_memory::pages::{self, Remap, RemapError};
use xsemu_memory::sections::{self, Section};
use xsemu_memory::watch;
use xsemu_telemetry::{Charge, Owner, charge_section};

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
    /// Which of its pages are allocated, a bit each.
    used: Vec<u64>,
    /// Whose pages it holds: the title's (`title.heap`), or its graphics commits'
    /// (`title.graphics`); the two never share a section.
    owner: Owner,
    /// Which of its pages are committed, a bit each: all of a section committed whole, the ones
    /// used so far of one committed on use.
    backed: Vec<u64>,
    /// How many of its pages are committed, charged to `owner`.
    backed_pages: u64,
    charge: Charge,
}

impl Pool {
    fn is_used(&self, n: u64) -> bool {
        self.used[(n / 64) as usize] & (1 << (n % 64)) != 0
    }

    fn set(&mut self, n: u64, on: bool) {
        let (word, bit) = ((n / 64) as usize, 1u64 << (n % 64));
        if on { self.used[word] |= bit } else { self.used[word] &= !bit }
    }

    fn free_pages(&self) -> u64 {
        self.pages - self.used.iter().map(|w| u64::from(w.count_ones())).sum::<u64>()
    }

    fn is_backed(&self, n: u64) -> bool {
        self.backed[(n / 64) as usize] & (1 << (n % 64)) != 0
    }

    /// Counts page `n` committed.
    fn back(&mut self, n: u64) {
        self.backed[(n / 64) as usize] |= 1 << (n % 64);
        self.backed_pages += 1;
        self.charge.resize(self.backed_pages * PAGE);
    }
}

/// Whether the title's new sections are reserved and committed on use (`memory.commit_on_use`).
static ON_USE: AtomicBool = AtomicBool::new(true);

/// Sets `memory.commit_on_use` for sections made from now on.
pub fn set_commit_on_use(on: bool) {
    ON_USE.store(on, Ordering::Relaxed);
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

static RDIAG: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
fn thread_cpu_ms() -> u64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    let (mut a, mut b, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: this thread's own times.
    let _ = unsafe { GetThreadTimes(GetCurrentThread(), &mut a, &mut b, &mut k, &mut u) };
    let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime)) / 10_000;
    t(k) * 1_000_000 + t(u)
}
fn faults() -> u64 {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    let mut c = PROCESS_MEMORY_COUNTERS::default();
    // SAFETY: this process's counters into `c`, of the size given.
    let _ = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut c, size_of::<PROCESS_MEMORY_COUNTERS>() as u32) };
    u64::from(c.PageFaultCount)
}
fn rd<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    let t = std::time::Instant::now();
    let v = f();
    RDIAG[slot].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
    v
}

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
struct Locked(std::sync::MutexGuard<'static, Physical>, std::time::Instant, &'static std::panic::Location<'static>);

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
        let held = self.1.elapsed().as_millis();
        if held >= 50 {
            eprintln!("xsemu-core: physical diag: thread {:?} held {held} ms from line {}", std::thread::current().name().unwrap_or("?"), self.2.line());
        }
        HOLDING.set(false);
    }
}

#[track_caller]
fn physical() -> Locked {
    let started = std::time::Instant::now();
    let guard = PHYSICAL.lock().unwrap_or_else(|e| e.into_inner());
    let waited = started.elapsed().as_millis();
    let at = std::panic::Location::caller();
    if waited >= 50 {
        eprintln!("xsemu-core: physical diag: thread {:?} waited {waited} ms at line {}", std::thread::current().name().unwrap_or("?"), at.line());
    }
    let held = Locked(guard, std::time::Instant::now(), at);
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
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let pool = Pool {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            pages,
            section: section.0 as usize,
            mapped: 0,
            used: vec![0; pages.div_ceil(64) as usize],
            owner,
            backed: vec![if on_use { 0 } else { u64::MAX }; pages.div_ceil(64) as usize],
            backed_pages: if on_use { 0 } else { pages },
            charge: charge_section(owner, if on_use { 0 } else { bytes }),
        };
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
            let gone: Vec<u64> = self.dirty.range(first..first + pool.pages).copied().collect();
            gone.iter().for_each(|page| _ = self.dirty.remove(page));
            // SAFETY: the section's handle, closed once, with no view of it left.
            let _ = unsafe { CloseHandle(HANDLE(pool.section as *mut c_void)) };
        }
    }

    /// Takes the view at `at` away, putting the placeholder back.
    fn unmap(&mut self, at: u64) -> Result<(), u32> {
        let Some(view) = self.views.remove(&at) else { return Ok(()) };
        self.alias(&view, false);
        if let Some(views) = self.committed.get_mut(&view.page) {
            *views -= 1;
            if *views == 0 {
                self.unviewed.insert(view.page);
            }
        }
        rd(5, || sections::remove(at, view.pages * PAGE));
        // SAFETY: a view this module mapped over a placeholder at `at`.
        let unmapped = rd(1, || unsafe {
            UnmapViewOfFile2(GetCurrentProcess(), MEMORY_MAPPED_VIEW_ADDRESS { Value: at as *mut c_void }, MEM_PRESERVE_PLACEHOLDER)
        });
        rd(4, || {
            watch::replaced(at, view.pages * PAGE);
            watch::unmapped(at, view.pages * PAGE);
        });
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
        let section = HANDLE(self.pools[&first].section as *mut c_void);
        self.unmap(at)?;
        let len = pages * PAGE;
        if rd(2, || placeholder_at(at))? != (at, len) {
            // SAFETY: splits [at, at + len) off the placeholder holding it.
            rd(2, || unsafe { VirtualFree(at as *mut c_void, len as usize, VIRTUAL_FREE_TYPE(MEM_RELEASE.0 | 0x2)) }).map_err(|_| last_error())?;
        }
        let t3 = std::time::Instant::now();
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
        RDIAG[3].fetch_add(t3.elapsed().as_nanos() as u64, Ordering::Relaxed);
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
        rd(5, || sections::insert(at, len, section, n * PAGE));
        rd(4, || {
            watch::replaced(at, len);
            watch::mapped(at, len, page * PAGE);
        });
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
            RDIAG[7].fetch_add(1, Ordering::Relaxed);
            changed.push((at, view.map(|v| (v, rd(0, || seen(at))))));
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

    /// Commits the page mapped at `va`, through its view there, if it isn't yet: `None` where no
    /// view is, else whether this call committed it, or the host's error.
    fn back_at(&mut self, va: u64) -> Option<Result<bool, u32>> {
        let (&at, view) = self.views.range(..=va).next_back()?;
        if va >= at + view.pages * PAGE {
            return None;
        }
        let i = (va - at) / PAGE;
        let (first, n) = self.pool_of(view.page + i)?;
        let (protect, page) = (view.protect, view.page + i);
        let pool = self.pools.get_mut(&first).expect("found");
        if pool.is_backed(n) {
            return Some(Ok(false));
        }
        // SAFETY: commits one page of a view this module mapped of a section reserved for commit
        // on use, with the view's own protection.
        if unsafe { VirtualAlloc(Some((at + i * PAGE) as *const c_void), PAGE as usize, MEM_COMMIT, PAGE_PROTECTION_FLAGS(protect)) }
            .is_null()
        {
            return Some(Err(last_error()));
        }
        pool.back(n);
        watch::backed(page * PAGE, PAGE);
        Some(Ok(true))
    }

    /// Commits every page mapped in `[address, address + len)` that isn't yet.
    fn back_range(&mut self, address: u64, len: u64) {
        let (start, end) = (address / PAGE * PAGE, address.saturating_add(len));
        let views: Vec<(u64, u64)> =
            self.views.range(..end).rev().map(|(&a, v)| (a, a + v.pages * PAGE)).take_while(|&(_, view_end)| view_end > start).collect();
        for (a, view_end) in views {
            for va in (a.max(start)..view_end.min(end)).step_by(PAGE as usize) {
                let _ = self.back_at(va);
            }
        }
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
    p.pools.values().map(|pool| pool.used.iter().zip(&pool.backed).map(|(u, b)| u64::from((u & !b).count_ones())).sum::<u64>()).sum::<u64>()
        * PAGE
}

/// Commits every page mapped in `[address, address + len)` that isn't yet, as the title's
/// `VirtualProtect` needs before it changes them.
pub fn back(address: u64, len: u64) {
    physical().back_range(address, len);
}

/// The end of the view mapped at `address` and the host protection it was mapped with, for
/// telling the title its pages are committed before they are.
pub fn view_at(address: u64) -> Option<(u64, u32)> {
    let p = physical();
    let (&at, view) = p.views.range(..=address).next_back()?;
    (address < at + view.pages * PAGE).then_some((at + view.pages * PAGE, view.protect))
}

/// Commits bytes `[offset, offset + len)` of the section `id`, mapped at `via`, that aren't yet. The pages to commit
/// are found under [`PHYSICAL`] and counted under it again, but committed outside it, one call a run: a heap opening
/// many pages doesn't hold up the title's and the other threads' memory work while the host commits them.
fn back_section(id: u64, offset: u64, len: u64, via: u64) -> Result<(), u32> {
    let first = offset / PAGE;
    let runs: Vec<std::ops::Range<u64>> = {
        let p = physical();
        let Some(pool) = p.pools.values().find(|p| p.id == id) else { return Ok(()) };
        let mut runs: Vec<std::ops::Range<u64>> = Vec::new();
        for n in (first..(offset + len).div_ceil(PAGE).min(pool.pages)).filter(|&n| !pool.is_backed(n)) {
            match runs.last_mut() {
                Some(r) if r.end == n => r.end = n + 1,
                _ => runs.push(n..n + 1),
            }
        }
        runs
    };
    let mut committed = Vec::with_capacity(runs.len());
    let mut result = Ok(());
    for r in runs {
        let at = via - (offset - first * PAGE) + (r.start - first) * PAGE;
        // SAFETY: commits pages of the section through a view of it at `via`, which the caller
        // mapped read-write and holds.
        if unsafe { VirtualAlloc(Some(at as *const c_void), ((r.end - r.start) * PAGE) as usize, MEM_COMMIT, PAGE_READWRITE) }.is_null() {
            result = Err(last_error());
            break;
        }
        committed.extend(r);
    }
    counted(id, &committed);
    result
}

/// Counts the pages `committed` (page numbers in the section `id`) as committed, each once.
fn counted(id: u64, committed: &[u64]) {
    if committed.is_empty() {
        return;
    }
    let mut p = physical();
    let Some((&base, pool)) = p.pools.iter_mut().find(|(_, p)| p.id == id) else { return };
    for &n in committed {
        if !pool.is_backed(n) {
            pool.back(n);
            watch::backed((base + n) * PAGE, PAGE);
        }
    }
}

/// A page of the title's a core view maps: its page number, where it is in which section, and whether it was committed
/// when it was looked up.
struct Found {
    page: u64,
    first: u64,
    n: u64,
    section: usize,
    backed: bool,
}

/// Maps the title's `pages` (64 KiB page numbers), in order, at a placeholder of the Core's own, each page committed:
/// the address, or the host's error. Write tracking learns each page as an address of its memory. Under [`PHYSICAL`]
/// the pages are only looked up, their sections held open, and the ones committed here counted after; the host maps and
/// commits them outside it, so a read of many pages doesn't hold up the title's and the other threads' memory work.
fn core_view(pages: &[u64]) -> Result<u64, u32> {
    let found: Vec<Found> = {
        let mut p = physical();
        let found = pages
            .iter()
            .map(|&page| {
                let (first, n) = p.pool_of(page)?;
                let pool = &p.pools[&first];
                pool.is_used(n).then_some(Found { page, first, n, section: pool.section, backed: pool.is_backed(n) })
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(ERROR_INVALID_PARAMETER)?;
        found.iter().for_each(|f| p.pools.get_mut(&f.first).expect("found").mapped += 1);
        found
    };
    let mut committed = Vec::new();
    let mapped = map_core_view(&found, &mut committed);
    let mut p = physical();
    for f in committed {
        let pool = p.pools.get_mut(&f.first).expect("held");
        if !pool.is_backed(f.n) {
            pool.back(f.n);
            watch::backed(f.page * PAGE, PAGE);
        }
    }
    for f in &found {
        p.pools.get_mut(&f.first).expect("held").mapped -= 1;
        p.retire(f.first);
    }
    mapped
}

/// Maps `found` at a placeholder of the Core's own, as [`core_view`], adding each page it commits to `committed`.
fn map_core_view<'a>(found: &'a [Found], committed: &mut Vec<&'a Found>) -> Result<u64, u32> {
    let len = found.len() as u64 * PAGE;
    // SAFETY: reserves a placeholder of the Core's own, as long as the pages.
    let base = unsafe { VirtualAlloc2(None, None, len as usize, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS.0, None) } as u64;
    if base == 0 {
        return Err(last_error());
    }
    for (i, f) in found.iter().enumerate() {
        let at = base + i as u64 * PAGE;
        if let Err((code, reached)) = core_view_page(at, f, i + 1 < found.len(), committed) {
            let total = found.len() as u64;
            match reached {
                Reached::Nothing => release_core_view(base, i as u64, total),
                Reached::Split => {
                    release_core_view(base, i as u64, i as u64 + 1);
                    release_core_view(at + PAGE, 0, total - i as u64 - 1);
                }
                Reached::Mapped => release_core_view(base, i as u64 + 1, total),
            }
            return Err(code);
        }
    }
    Ok(base)
}

/// Maps the page `f` at `at`, the start of the placeholder left of a core view, splitting the rest off first when
/// `more` follow, and commits it if it wasn't, adding it to `committed`. On failure, the host's error and how far it
/// got.
fn core_view_page<'a>(at: u64, f: &'a Found, more: bool, committed: &mut Vec<&'a Found>) -> Result<(), (u32, Reached)> {
    if more {
        // SAFETY: splits the page at `at` off the placeholder the view is being mapped into.
        unsafe { VirtualFree(at as *mut c_void, PAGE as usize, VIRTUAL_FREE_TYPE(MEM_RELEASE.0 | MEM_PRESERVE_PLACEHOLDER.0)) }
            .map_err(|_| (last_error(), Reached::Nothing))?;
    }
    let split = if more { Reached::Split } else { Reached::Nothing };
    // SAFETY: replaces the placeholder at `at`, one page, with a view of the section's page; the
    // section's handle is held open by the caller.
    let view = unsafe {
        MapViewOfFile3(
            HANDLE(f.section as *mut c_void),
            Some(GetCurrentProcess()),
            Some(at as *const c_void),
            f.n * PAGE,
            PAGE as usize,
            MEM_REPLACE_PLACEHOLDER,
            PAGE_READWRITE.0,
            None,
        )
    };
    if view.Value.is_null() {
        return Err((last_error(), split));
    }
    // SAFETY: commits the page through the view just mapped at `at`, read-write.
    let backed = f.backed || !unsafe { VirtualAlloc(Some(at as *const c_void), PAGE as usize, MEM_COMMIT, PAGE_READWRITE) }.is_null();
    let code = (!backed).then(last_error);
    if !f.backed && backed {
        committed.push(f);
    }
    watch::mapped(at, PAGE, f.page * PAGE);
    code.map_or(Ok(()), |code| Err((code, Reached::Mapped)))
}

/// How far [`core_view_page`] got before it failed: nothing to undo but the placeholder
/// it was given, that placeholder split into the page and the rest, or the page mapped (and
/// known to write tracking) in its own.
#[derive(Clone, Copy)]
enum Reached {
    Nothing,
    Split,
    Mapped,
}

/// Unmaps the first `mapped` pages of the core view at `base`, `pages` long, and frees the rest of
/// its placeholder.
fn release_core_view(base: u64, mapped: u64, pages: u64) {
    for i in 0..mapped {
        let at = base + i * PAGE;
        watch::unmapped(at, PAGE);
        // SAFETY: a view `core_view` mapped at `at`.
        let _ =
            unsafe { UnmapViewOfFile2(GetCurrentProcess(), MEMORY_MAPPED_VIEW_ADDRESS { Value: at as *mut c_void }, Default::default()) };
    }
    if mapped < pages {
        // SAFETY: the rest of the placeholder `core_view` reserved, never mapped.
        let _ = unsafe { VirtualFree((base + mapped * PAGE) as *mut c_void, 0, MEM_RELEASE) };
    }
}

/// Sets the hooks [`xsemu_memory::core_view`] calls, once.
fn install_core_views() {
    static SET: std::sync::Once = std::sync::Once::new();
    SET.call_once(|| {
        xsemu_memory::core_view::set(xsemu_memory::core_view::Hooks {
            map: |frames| {
                let pages: Option<Vec<u64>> = frames.iter().map(|&f| f.is_multiple_of(FRAMES).then_some(f / FRAMES)).collect();
                core_view(&pages.ok_or(ERROR_INVALID_PARAMETER)?)
            },
            unmap: |base, pages| release_core_view(base, pages, pages),
        });
    });
}

/// The console's 4 KiB frames in one of these pages.
const FRAMES: u64 = PAGE / 0x1000;

/// Committing on use: the hooks [`xsemu_memory::commit`] calls, and the fault handler.
mod on_use {
    use std::sync::Once;

    use windows::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
    use windows::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_POINTERS};

    use super::{Cell, HOLDING, back_section, physical};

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
                range: |address, len| physical().back_range(address, len),
                section: back_section,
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
        let backed = physical().back_at(va);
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
    RDIAG.iter().for_each(|c| c.store(0, Ordering::Relaxed));
    let t = std::time::Instant::now();
    let (cpu0, f0) = (thread_cpu_ms(), faults());
    let done = p.remap(batch, protect);
    rd(6, || p.sweep());
    let total = t.elapsed().as_millis();
    if total >= 50 {
        let ms = |i: usize| RDIAG[i].load(Ordering::Relaxed) / 1_000_000;
        let (cpu, f) = (thread_cpu_ms(), faults());
        eprintln!(
            "xsemu-core: remap diag: {total} ms (kernel {} ms, user {} ms, {} process faults), {} pages asked, {} changed; ms seen {}, unmap os {}, placeholder {}, map os {}, watch {}, sections {}, sweep {}",
            cpu / 1_000_000 - cpu0 / 1_000_000,
            cpu % 1_000_000 - cpu0 % 1_000_000,
            f - f0,
            batch.iter().map(|r| r.pages).sum::<u64>(),
            RDIAG[7].load(Ordering::Relaxed),
            ms(0), ms(1), ms(2), ms(3), ms(4), ms(5), ms(6)
        );
    }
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
            p.pools[&first].backed_pages
        };
        let pages = allocate(CLUSTER, false, CLUSTER * PAGE).expect("a section");
        let page = pages[0];
        assert_eq!(backed(page), 0, "none committed while unused");
        let owed = |page: u64| {
            let p = physical();
            let (first, _) = p.pool_of(page).expect("allocated");
            p.pools[&first].used.iter().zip(&p.pools[&first].backed).map(|(u, b)| u64::from((u & !b).count_ones())).sum::<u64>()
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
        assert_eq!(back_section(id, (n + 3) * PAGE, PAGE, at + 3 * PAGE), Ok(()));
        assert_eq!(backed(page), 4, "the bytes a heap opens");
        // SAFETY: as above, committed through the section.
        assert_eq!(unsafe { ((at + 3 * PAGE) as *const u64).read_volatile() }, 0);
        assert_eq!(backed(page), 4, "nothing more once committed");
        // SAFETY: the first page again, as written.
        assert_eq!(unsafe { ((at + 0x10) as *const u64).read_volatile() }, 0x1234);

        assert!(release(at, 4 * PAGE));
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

    /// A core view maps the title's pages in order and commits the ones not committed yet, each counted once, and a
    /// heap's range commits the pages around the ones already committed; neither leaves its section held open.
    #[test]
    fn a_core_view_and_a_heaps_range_commit_and_count_each_page_once() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        use windows::Win32::System::Memory::{MEM_RESERVE, MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, VirtualAlloc2};

        let pages = allocate(CLUSTER, false, CLUSTER * PAGE).expect("a section");
        let (first, n) = physical().pool_of(pages[0]).expect("allocated");
        let id = physical().pools[&first].id;
        let backed = || physical().pools[&first].backed_pages;
        let view = core_view(&[pages[2], pages[0]]).expect("mapped");
        assert_eq!(backed(), 2);
        // SAFETY: the view's second page is the title's first, read-write.
        unsafe { ((view + PAGE) as *mut u64).write_volatile(7) };
        let again = core_view(&[pages[0]]).expect("mapped again");
        // SAFETY: a core view of the same page.
        assert_eq!(unsafe { (again as *const u64).read_volatile() }, 7, "the same memory");
        assert_eq!(backed(), 2, "nothing more");
        assert_eq!(core_view(&[pages[0], CLUSTER * 1000]), Err(ERROR_INVALID_PARAMETER), "a page that isn't the title's");

        // SAFETY: a placeholder of four pages, ours.
        let at =
            unsafe { VirtualAlloc2(None, None, (4 * PAGE) as usize, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS.0, None) } as u64;
        assert_ne!(at, 0);
        for i in 0..4 {
            map(at + i * PAGE, Some(pages[i as usize]), 1, PAGE_READWRITE.0, 0).expect("mapped");
        }
        assert_eq!(back_section(id, n * PAGE, 4 * PAGE, at), Ok(()));
        assert_eq!(backed(), 4, "the two between and after the committed ones");
        // SAFETY: the title's view of its first page, committed.
        assert_eq!(unsafe { (at as *const u64).read_volatile() }, 7);

        release_core_view(view, 2, 2);
        release_core_view(again, 1, 1);
        assert!(release(at, 4 * PAGE));
        assert_eq!(free(&pages), CLUSTER as usize);
        assert!(physical().pool_of(pages[0]).is_none(), "closed once all are free");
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
