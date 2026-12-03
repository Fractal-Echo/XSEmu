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

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEMORY_BASIC_INFORMATION,
    MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile3, PAGE_EXECUTE_READWRITE, SEC_COMMIT, UnmapViewOfFile2, VIRTUAL_FREE_TYPE, VirtualFree,
    VirtualQuery,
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
    _charge: Charge,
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
}

/// One view: the page (or the first of a 2 MiB cluster) at an address, and its size in pages.
#[derive(Clone, Copy)]
struct View {
    page: u64,
    pages: u64,
    /// The cache attribute it was mapped with (`PAGE_NOCACHE`, `PAGE_WRITECOMBINE` or neither).
    cache: u32,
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

fn physical() -> std::sync::MutexGuard<'static, Physical> {
    PHYSICAL.lock().unwrap_or_else(|e| e.into_inner())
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
        // SAFETY: a pagefile-backed section, committed at once, closed when its pages are all
        // freed (views keep it alive until they go). It allows every protection a view may ask,
        // executable ones too; each view has its own.
        let section = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_EXECUTE_READWRITE | SEC_COMMIT,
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
            _charge: charge_section(owner, bytes),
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
        let section = HANDLE(self.pools[&first].section as *mut c_void);
        self.unmap(at)?;
        let len = pages * PAGE;
        let mut m = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: queries this process's own address space into `m`.
        if unsafe { VirtualQuery(Some(at as *const c_void), &mut m, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
            return Err(last_error());
        }
        if m.BaseAddress as u64 != at || m.RegionSize as u64 != len {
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
        let view = View { page, pages, cache };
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
mod tests {
    use super::*;

    /// Short of budget for a new section, pages one already has free are still given, fewer than
    /// asked.
    #[test]
    fn free_pages_are_given_when_no_new_section_fits() {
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
}
