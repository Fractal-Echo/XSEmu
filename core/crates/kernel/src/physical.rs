//! The console's physical pages on the host: `XMemAllocatePhysicalPages` hands out page numbers
//! for 64 KiB of memory each, and the title maps them, once or many times, into reservations it
//! made mappable (docs/core/ARCHITECTURE.md, section 13; the ABI in the captain Drive's
//! handoffs/xmem-abi.md).
//!
//! The pages are pagefile-backed sections of 2 MiB, one per cluster of 32 page numbers, made when
//! a page in them is first needed and closed when all of them are freed. A mappable reservation is
//! a host placeholder; mapping a page splits a 64 KiB (or, for 2 MiB pages, a 2 MiB) piece off it
//! and replaces that piece with a view of the page's section, and unmapping puts the placeholder
//! back. A page mapped at several addresses is one copy, as on the console, and all its mappings
//! must have the same cache attribute. The pages are charged to `title.heap` while allocated.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::Mutex;

use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEMORY_BASIC_INFORMATION,
    MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile3, PAGE_EXECUTE_READWRITE, SEC_COMMIT, UnmapViewOfFile2, VIRTUAL_FREE_TYPE, VirtualFree,
    VirtualQuery,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::PCWSTR;
use xsemu_telemetry::{Charge, Domain, Owner, charge};

pub const PAGE: u64 = 0x1_0000;
/// Page numbers per 2 MiB cluster, and per section.
pub const CLUSTER: u64 = 32;
/// The first page number: 0 means "unmap" in `XMemMapPhysicalPagesScatter`'s page array.
const FIRST: u64 = 0x100;

pub const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
pub const ERROR_INVALID_PARAMETER: u32 = 87;

/// One section: 32 page numbers.
struct Chunk {
    section: usize,
    /// Which of its pages are allocated, a bit each.
    used: u32,
    _charge: Charge,
}

/// One view: the page (or the first of a 2 MiB cluster) at an address, and its size in pages.
#[derive(Clone, Copy)]
struct View {
    page: u64,
    pages: u64,
    /// The cache attribute it was mapped with (`PAGE_NOCACHE`, `PAGE_WRITECOMBINE` or neither).
    cache: u32,
}

#[derive(Default)]
struct Physical {
    chunks: BTreeMap<u64, Chunk>,
    views: BTreeMap<u64, View>,
}

static PHYSICAL: Mutex<Physical> = Mutex::new(Physical { chunks: BTreeMap::new(), views: BTreeMap::new() });

fn physical() -> std::sync::MutexGuard<'static, Physical> {
    PHYSICAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn chunk_of(page: u64) -> Option<(u64, u32)> {
    let n = page.checked_sub(FIRST)?;
    Some((n / CLUSTER, (n % CLUSTER) as u32))
}

impl Physical {
    fn new_chunk(&mut self) -> Result<u64, u32> {
        let index = (0..).find(|i| !self.chunks.contains_key(i)).unwrap_or(0);
        // SAFETY: a pagefile-backed section of one cluster, committed at once, closed when its
        // pages are all freed (views keep it alive until they go). It allows every protection a
        // view may ask, executable ones too; each view has its own.
        let section = unsafe {
            CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_EXECUTE_READWRITE | SEC_COMMIT, 0, (CLUSTER * PAGE) as u32, PCWSTR::null())
        }
        .map_err(|_| ERROR_NOT_ENOUGH_MEMORY)?;
        let chunk = Chunk { section: section.0 as usize, used: 0, _charge: charge(Owner::TitleHeap, Domain::Ram, CLUSTER * PAGE) };
        self.chunks.insert(index, chunk);
        Ok(index)
    }

    /// Up to `count` pages (whole clusters with `clusters`), from partly used sections first.
    /// Fewer than asked when memory runs out, and an error if none could be had.
    fn allocate(&mut self, count: u64, clusters: bool, budget: u64) -> Result<Vec<u64>, u32> {
        if count == 0 || (clusters && !count.is_multiple_of(CLUSTER)) {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let mut pages = Vec::new();
        if !clusters {
            for (index, chunk) in self.chunks.iter_mut().filter(|(_, c)| c.used != 0) {
                while chunk.used != u32::MAX && (pages.len() as u64) < count {
                    let free = chunk.used.trailing_ones();
                    chunk.used |= 1 << free;
                    pages.push(FIRST + index * CLUSTER + u64::from(free));
                }
            }
        }
        let mut room = budget / (CLUSTER * PAGE);
        while (pages.len() as u64) < count && room > 0 {
            let Ok(index) = self.new_chunk() else { break };
            room -= 1;
            let take = (count - pages.len() as u64).min(CLUSTER);
            let chunk = self.chunks.get_mut(&index).expect("just made");
            chunk.used = if take == CLUSTER { u32::MAX } else { (1 << take) - 1 };
            pages.extend((0..take).map(|i| FIRST + index * CLUSTER + i));
        }
        if pages.is_empty() { Err(ERROR_NOT_ENOUGH_MEMORY) } else { Ok(pages) }
    }

    /// Frees each allocated page in `pages`; returns how many were.
    fn free(&mut self, pages: &[u64]) -> usize {
        let mut freed = 0;
        for &page in pages {
            let Some((index, bit)) = chunk_of(page) else { continue };
            let Some(chunk) = self.chunks.get_mut(&index) else { continue };
            if chunk.used & (1 << bit) == 0 {
                continue;
            }
            chunk.used &= !(1 << bit);
            freed += 1;
            if chunk.used == 0 {
                let chunk = self.chunks.remove(&index).expect("present");
                // SAFETY: the section's handle, closed once; its views keep it alive.
                let _ = unsafe { CloseHandle(HANDLE(chunk.section as *mut c_void)) };
            }
        }
        freed
    }

    /// Takes the view at `at` away, putting the placeholder back.
    fn unmap(&mut self, at: u64) -> Result<(), u32> {
        if self.views.remove(&at).is_none() {
            return Ok(());
        }
        // SAFETY: a view this module mapped over a placeholder at `at`.
        unsafe { UnmapViewOfFile2(GetCurrentProcess(), MEMORY_MAPPED_VIEW_ADDRESS { Value: at as *mut c_void }, MEM_PRESERVE_PLACEHOLDER) }
            .map_err(|_| ERROR_INVALID_PARAMETER)
    }

    /// Maps `page` (with `pages` 32, the cluster it starts) at `at`, over a placeholder, with
    /// the host protection `protect`; an existing view there goes first.
    fn map(&mut self, at: u64, page: u64, pages: u64, protect: u32, cache: u32) -> Result<(), u32> {
        let (index, bit) = chunk_of(page).ok_or(ERROR_INVALID_PARAMETER)?;
        let chunk = self.chunks.get(&index).ok_or(ERROR_INVALID_PARAMETER)?;
        let whole = if pages == CLUSTER { u32::MAX } else { 1 << bit };
        if (pages == CLUSTER && bit != 0) || chunk.used & whole != whole {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let section = HANDLE(chunk.section as *mut c_void);
        let clash = self.views.iter().any(|(&a, v)| {
            a != at
                && v.cache != cache
                && chunk_of(v.page).is_some_and(|(i, b)| i == index && (v.pages == CLUSTER || pages == CLUSTER || b == bit))
        });
        if clash {
            return Err(ERROR_INVALID_PARAMETER);
        }
        self.unmap(at)?;
        let len = pages * PAGE;
        let mut m = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: queries this process's own address space into `m`.
        if unsafe { VirtualQuery(Some(at as *const c_void), &mut m, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        if m.BaseAddress as u64 != at || m.RegionSize as u64 != len {
            // SAFETY: splits [at, at + len) off the placeholder holding it.
            unsafe { VirtualFree(at as *mut c_void, len as usize, VIRTUAL_FREE_TYPE(MEM_RELEASE.0 | 0x2)) }
                .map_err(|_| ERROR_INVALID_PARAMETER)?;
        }
        // SAFETY: replaces the placeholder at `at`, exactly `len` bytes, with a view of the page.
        let view = unsafe {
            MapViewOfFile3(
                section,
                Some(GetCurrentProcess()),
                Some(at as *const c_void),
                u64::from(bit) * PAGE,
                len as usize,
                MEM_REPLACE_PLACEHOLDER,
                protect,
                None,
            )
        };
        if view.Value.is_null() {
            return Err(ERROR_INVALID_PARAMETER);
        }
        self.views.insert(at, View { page, pages, cache });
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

/// `XMemAllocatePhysicalPages` for at most `budget` bytes more.
pub fn allocate(count: u64, clusters: bool, budget: u64) -> Result<Vec<u64>, u32> {
    physical().allocate(count, clusters, budget)
}

pub fn free(pages: &[u64]) -> usize {
    physical().free(pages)
}

pub fn map(at: u64, page: Option<u64>, pages: u64, protect: u32, cache: u32) -> Result<(), u32> {
    let mut p = physical();
    match page {
        Some(page) => p.map(at, page, pages, protect, cache),
        None => p.unmap(at),
    }
}

/// Unmaps every view in a mappable reservation, then releases its placeholders, every piece.
pub fn release(base: u64, len: u64) -> bool {
    let _ = physical().unmap_range(base, len);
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

/// Unmaps the views in [base, base + len), as a decommit of mapped memory does; none if a view
/// is only partly in it.
pub fn unmap_range(base: u64, len: u64) -> Result<(), u32> {
    physical().unmap_range(base, len)
}
