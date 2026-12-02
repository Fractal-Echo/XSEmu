//! What holds the process's memory, said in the log every five seconds, in
//! every build.
//!
//! `copystat`'s memory lines (diagnostics builds) sort the process's memory
//! by what the layer's own counters say. This looks at the address space
//! itself (a walk with `VirtualQuery`) and splits the committed pages by
//! what they are:
//!
//! - private pages and pages of sections at console addresses (below 1 TiB:
//!   the title's own heaps and its page views, as `copystat`'s memory map
//!   takes them);
//! - private and mapped pages at host addresses (the layer's heap, thread
//!   stacks, the card's driver, our mapped files, DirectStorage's views);
//! - images (the title's executable, its libraries, the system's).
//!
//! Beside them the counters of what the layer holds in its own memory that
//! need no lock to read (translated shaders, shader containers, the pipeline
//! library's file, host copies of title memory, texture staging, upload
//! buffers held by lists, `XMemAlloc` blocks), which only the code that makes
//! them can say.
//!
//! The line is `process memory:`. What the system counts as private and the
//! census does not find at console addresses or in our counters is "unnamed"
//! there; the process heaps' retained free blocks can be asked for with
//! `VICTORY_PROCESS_HEAPS=1` (it walks the process heaps, which takes their
//! locks: off by default). The walk runs on a thread of its own, so a slow
//! one holds up no frame; `VICTORY_PROCESS_MEMORY=0` leaves the line out.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Console addresses lie below this; everything the host allocates, above.
pub(crate) const HOST: usize = 1 << 40;
/// The regions at host addresses named in the line, largest first.
const BIGGEST: usize = 4;

/// Blocks of the title's general allocator that are alive (`XMemAlloc`
/// without a hook of the title's own: the layer's heap), and their bytes.
static HEAP_BLOCKS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Physical-memory sections made (`XMemAllocatePhysicalPages`), and the
/// bytes they reserve; their committed part is in the census.
static SECTIONS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// An `XMemAlloc` block of `size` bytes was made (`made`) or freed.
pub fn heap_block(size: usize, made: bool) {
    if made {
        HEAP_BLOCKS[0].fetch_add(1, Relaxed);
        HEAP_BLOCKS[1].fetch_add(size as u64, Relaxed);
    } else {
        HEAP_BLOCKS[0].fetch_sub(1, Relaxed);
        HEAP_BLOCKS[1].fetch_sub(size as u64, Relaxed);
    }
}

/// A section of physical pages of `bytes` bytes was made.
pub fn section_made(bytes: u64) {
    SECTIONS[0].fetch_add(1, Relaxed);
    SECTIONS[1].fetch_add(bytes, Relaxed);
}

/// What a committed region of the address space is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Private,
    Mapped,
    Image,
}

/// A committed region.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Region {
    pub(crate) base: usize,
    pub(crate) size: u64,
    pub(crate) kind: Kind,
    /// The allocation the region is part of (`AllocationBase`): one `VirtualAlloc` or one view.
    pub(crate) allocation: usize,
    /// Write-combined pages (`PAGE_WRITECOMBINE`): what the card's driver maps for upload heaps
    /// and the PC's memory it shares with the card, never the layer's own heap.
    pub(crate) write_combined: bool,
    /// A guard page (`PAGE_GUARD`): the page below a thread stack's committed part, which commits
    /// the next page down when the stack grows into it; the census takes an allocation with one
    /// for a stack.
    pub(crate) guard: bool,
}

/// The committed bytes of the address space by owner.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Census {
    pub(crate) regions: u64,
    /// Private pages at console addresses, and at host addresses.
    pub(crate) private: [u64; 2],
    /// Pages of sections (or files) at console addresses, and at host ones.
    pub(crate) mapped: [u64; 2],
    pub(crate) image: u64,
    /// The largest regions at host addresses: address, bytes, kind.
    pub(crate) biggest: Vec<(usize, u64, Kind)>,
    /// Private bytes at host addresses that are write-combined: the card driver's upload memory.
    pub(crate) write_combined: u64,
    /// Private bytes at host addresses by the size of the allocation they are part of: 256 MiB and
    /// more, 16 to 256 MiB, 1 to 16 MiB, under 1 MiB; and how many allocations of each.
    pub(crate) by_allocation: [(u64, u64); 4],
    /// The same of the write-combined bytes alone.
    pub(crate) write_combined_by_allocation: [(u64, u64); 4],
    /// Write-combined allocations of exactly one block of `crate::pool` (64 MiB), and their bytes.
    pub(crate) write_combined_blocks: (u64, u64),
}

/// The size of a block of `crate::pool`.
const POOL_BLOCK: u64 = 64 << 20;

/// Which of [`Census::by_allocation`]'s sizes `bytes` is.
pub(crate) fn size_class(bytes: u64) -> usize {
    match bytes {
        b if b >= 256 << 20 => 0,
        b if b >= 16 << 20 => 1,
        b if b >= 1 << 20 => 2,
        _ => 3,
    }
}

/// Sorts committed `regions` by owner; `in_title` says whether an address
/// is the title's (a console address).
pub(crate) fn tally(regions: impl IntoIterator<Item = Region>, in_title: impl Fn(usize) -> bool) -> Census {
    let mut c = Census::default();
    let mut allocations: std::collections::HashMap<usize, (u64, u64)> = std::collections::HashMap::new();
    for r in regions {
        c.regions += 1;
        if r.kind == Kind::Private && !in_title(r.base) {
            let a = allocations.entry(r.allocation).or_default();
            a.0 += r.size;
            if r.write_combined {
                a.1 += r.size;
                c.write_combined += r.size;
            }
        }
        let title = r.kind != Kind::Image && in_title(r.base);
        match (r.kind, title) {
            (Kind::Private, true) => c.private[0] += r.size,
            (Kind::Private, false) => c.private[1] += r.size,
            (Kind::Mapped, true) => c.mapped[0] += r.size,
            (Kind::Mapped, false) => c.mapped[1] += r.size,
            (Kind::Image, _) => c.image += r.size,
        }
        if !title && r.kind != Kind::Image {
            let at = c.biggest.partition_point(|&(_, b, _)| b >= r.size);
            if at < BIGGEST {
                c.biggest.insert(at, (r.base, r.size, r.kind));
                c.biggest.truncate(BIGGEST);
            }
        }
    }
    for (bytes, combined) in allocations.into_values() {
        let class = &mut c.by_allocation[size_class(bytes)];
        class.0 += bytes;
        class.1 += 1;
        if combined != 0 {
            let class = &mut c.write_combined_by_allocation[size_class(bytes)];
            class.0 += combined;
            class.1 += 1;
            if bytes == POOL_BLOCK {
                c.write_combined_blocks.0 += 1;
                c.write_combined_blocks.1 += combined;
            }
        }
    }
    c
}

/// What a region at `at` maps: the file's name (its last part), or "a section of the pagefile"
/// when it maps no file (memory shared between processes, or with the card's driver).
fn mapped_name(at: usize) -> String {
    mapped_file(at).unwrap_or_else(|| "a section of the pagefile".to_owned())
}

/// The name (its last part) of the file a region at `at` maps; `None` when it maps no file.
pub(crate) fn mapped_file(at: usize) -> Option<String> {
    use windows_sys::Win32::System::ProcessStatus::K32GetMappedFileNameW;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut name = [0u16; 512];
    // SAFETY: our own process, an address in it, and a buffer of ours.
    let n = unsafe { K32GetMappedFileNameW(GetCurrentProcess(), at as *const _, name.as_mut_ptr(), name.len() as u32) } as usize;
    if n == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&name[..n]);
    Some(full.rsplit('\\').next().unwrap_or(&full).to_owned())
}

/// The committed regions of this process, by a walk over the address space.
fn committed_regions() -> Vec<Region> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_IMAGE, MEM_MAPPED, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, VirtualQuery,
    };
    let mut out = Vec::new();
    let mut at = 0usize;
    loop {
        // SAFETY: plain data the call fills in; it reads the address space's
        // bookkeeping, not the memory at `at`.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let read = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        if read == 0 || info.RegionSize == 0 {
            break;
        }
        if info.State == MEM_COMMIT {
            let kind = match info.Type {
                MEM_PRIVATE => Some(Kind::Private),
                MEM_MAPPED => Some(Kind::Mapped),
                MEM_IMAGE => Some(Kind::Image),
                _ => None,
            };
            if let Some(kind) = kind {
                const PAGE_WRITECOMBINE: u32 = 0x400;
                const PAGE_GUARD: u32 = 0x100;
                out.push(Region {
                    base: info.BaseAddress as usize,
                    size: info.RegionSize as u64,
                    kind,
                    allocation: info.AllocationBase as usize,
                    write_combined: info.Protect & PAGE_WRITECOMBINE != 0,
                    guard: info.Protect & PAGE_GUARD != 0,
                });
            }
        }
        match (info.BaseAddress as usize).checked_add(info.RegionSize) {
            Some(next) if next > at => at = next,
            _ => break,
        }
    }
    out
}

/// The process's memory in bytes: in physical memory, and committed
/// (private bytes).
pub(crate) fn process_memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (c.WorkingSetSize as u64, c.PagefileUsage as u64)
}

/// The PC's memory in bytes: physical memory free, and what is left to
/// commit.
pub(crate) fn system_memory() -> (u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    unsafe { GlobalMemoryStatusEx(&mut m) };
    (m.ullAvailPhys, m.ullAvailPageFile)
}

/// One process heap by `HeapSummary`: its handle (the address of its first reservation), whether
/// it is the process's default heap (`GetProcessHeap`: Rust's allocator, `System`, and the C
/// runtime's take from it), and its bytes allocated and committed (`None`: `HeapSummary` failed).
pub(crate) struct HeapSum {
    pub(crate) handle: usize,
    pub(crate) default: bool,
    pub(crate) summary: Option<(u64, u64)>,
}

/// Every process heap, with its `HeapSummary` when `summed` (else `None`). `HeapSummary` walks
/// the heap's blocks under its lock, which every allocation of the heap waits for: with a default
/// heap of 2.2 GB committed, each census pass that asked held up a frame for 440 to 560 ms (lane
/// run of ZOR-753, 2026-12-02, against about 70 ms without). The handles alone take no heap's
/// lock.
pub(crate) fn heap_sums(summed: bool) -> Vec<HeapSum> {
    use windows_sys::Win32::System::Memory::{GetProcessHeap, GetProcessHeaps, HEAP_SUMMARY, HeapSummary};
    // SAFETY: plain queries; the handle array is sized by the first call
    // (and some room for heaps made since).
    unsafe {
        let default = GetProcessHeap() as usize;
        let n = GetProcessHeaps(0, std::ptr::null_mut()) as usize;
        let mut handles = vec![std::ptr::null_mut(); n + 8];
        let n = (GetProcessHeaps(handles.len() as u32, handles.as_mut_ptr()) as usize).min(handles.len());
        handles[..n]
            .iter()
            .map(|&h| {
                let mut s: HEAP_SUMMARY = std::mem::zeroed();
                s.cb = size_of::<HEAP_SUMMARY>() as u32;
                let ok = summed && HeapSummary(h, 0, &mut s) != 0;
                HeapSum {
                    handle: h as usize,
                    default: h as usize == default,
                    summary: ok.then_some((s.cbAllocated as u64, s.cbCommitted as u64)),
                }
            })
            .collect()
    }
}

/// Whether the line is made (`VICTORY_PROCESS_MEMORY=0`: not).
fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PROCESS_MEMORY").is_none_or(|v| v != "0"))
}

/// Starts the line on a thread of its own; called with the frame-rate
/// line's five-second part. A walk still running when the next is due is
/// not doubled.
pub(crate) fn line() {
    static WALKING: AtomicBool = AtomicBool::new(false);
    if !(on() || crate::census::recording()) || WALKING.swap(true, Relaxed) {
        return;
    }
    let started = std::thread::Builder::new().name("victory-process-memory".into()).spawn(|| {
        log();
        WALKING.store(false, Relaxed);
    });
    if started.is_err() {
        WALKING.store(false, Relaxed);
    }
}

fn log() {
    // With `VICTORY_MEMORY_CENSUS=1`, every ten seconds (every other walk).
    let census = crate::census::due();
    if !on() && !census {
        return;
    }
    let started = std::time::Instant::now();
    let regions = committed_regions();
    let walked = started.elapsed();
    // One `HeapSummary` of each heap at most a pass, for both lines, and only when asked.
    let process_heaps = on() && std::env::var_os("VICTORY_PROCESS_HEAPS").is_some_and(|v| v != "0");
    let census_heaps = census && crate::census::heaps_asked();
    let heaps = if process_heaps || census { heap_sums(process_heaps || census_heaps) } else { Vec::new() };
    if on() {
        log_process(&regions, walked, process_heaps.then_some(heaps.as_slice()));
    }
    if census {
        crate::census::log(&regions, &heaps, process_heaps || census_heaps);
    }
}

/// The `process memory:` and `upload memory:` lines from the committed
/// `regions`, walked in `walked`; `heaps` with their summaries when `VICTORY_PROCESS_HEAPS` asks.
fn log_process(regions: &[Region], walked: std::time::Duration, heaps: Option<&[HeapSum]>) {
    static N: AtomicU64 = AtomicU64::new(0);
    let (working, private) = process_memory();
    let census = tally(regions.iter().copied(), |at| at < HOST);
    let mb = |b: u64| b >> 20;
    let (free, _) = system_memory();
    let [shaders, shader_bytes, translated, translated_bytes, library, saved, trimmed] = crate::pipeline::kept();
    let copies = crate::shadow::live_copies();
    let staging = crate::texture::live_staging_bytes();
    let [lists_held, lists_held_bytes] = [crate::host::ALIVE[6].load(Relaxed), crate::host::ALIVE[7].load(Relaxed)];
    let heap = [HEAP_BLOCKS[0].load(Relaxed), HEAP_BLOCKS[1].load(Relaxed)];
    let sections = [SECTIONS[0].load(Relaxed), SECTIONS[1].load(Relaxed)];
    // The pipeline library's file is mapped: file pages, not commit.
    let mapped_other = census.mapped[1].saturating_sub(library);
    // Ours, in the process's own commit. The texture staging and the upload
    // buffers are the card driver's (system memory it shares with the card).
    let ours = shader_bytes + translated_bytes + copies[1] + heap[1];
    let found = census.private[0] + census.mapped[0] + ours;
    let seen = census.private[0] + census.private[1] + census.mapped[0] + mapped_other;
    let heaps = if let Some(heaps) = heaps {
        let counted = || heaps.iter().filter_map(|h| h.summary);
        let (allocated, committed, n) = (counted().map(|(a, _)| a).sum::<u64>(), counted().map(|(_, c)| c).sum::<u64>(), heaps.len());
        format!(
            "; the process's {n} heaps hold {} MB in blocks and {} MB committed ({} MB free but kept)",
            mb(allocated),
            mb(committed),
            mb(committed.saturating_sub(allocated))
        )
    } else {
        String::new()
    };
    let biggest: Vec<String> = census
        .biggest
        .iter()
        .map(|&(at, b, k)| match k {
            Kind::Private => format!("{at:#x} {} MB private", mb(b)),
            _ => format!("{at:#x} {} MB mapped ({})", mb(b), mapped_name(at)),
        })
        .collect();
    tracing::info!(
        n = N.fetch_add(1, Relaxed) + 1,
        "process memory: {} MB private by the system ({} MB in memory), {} MB committed found by address in {} regions \
         ({} ms): at console addresses (the title's own) {} MB private and {} MB mapped ({} sections made, {} MB \
         reserved), at host addresses {} MB private (the layer's heap, stacks, the driver) and {} MB mapped (without the \
         pipeline library's file, {} MB), images {} MB; the PC has {} MB free | held by us, in the process: shader \
         containers {} ({} MB), translated shaders {} ({} MB host code), host copies of title memory {} ({} MB), XMem \
         heap blocks {} ({} MB); the pipeline library file {} MB, last save {} MB, {} MB let go from memory | in the \
         PC's memory shared with the card: staging of textures {} MB, upload buffers held by lists {} ({} MB) | named \
         {} MB, unnamed {} MB of the private bytes; largest at host addresses: {} | private at host addresses by \
         allocation: {} MB in {} of 256 MB or more, {} MB in {} of 16 to 256 MB, {} MB in {} of 1 to 16 MB, {} MB in \
         {} smaller; {} MB of it write-combined (the card driver's upload memory){heaps}",
        mb(private),
        mb(working),
        mb(seen),
        census.regions,
        walked.as_millis(),
        mb(census.private[0]),
        mb(census.mapped[0]),
        sections[0],
        mb(sections[1]),
        mb(census.private[1]),
        mb(mapped_other),
        mb(library),
        mb(census.image),
        mb(free),
        shaders,
        mb(shader_bytes),
        translated,
        mb(translated_bytes),
        copies[0],
        mb(copies[1]),
        heap[0],
        mb(heap[1]),
        mb(library),
        mb(saved),
        mb(trimmed),
        mb(staging),
        lists_held,
        mb(lists_held_bytes),
        mb(found),
        mb(private.saturating_sub(found)),
        if biggest.is_empty() { "none".to_owned() } else { biggest.join(", ") },
        mb(census.by_allocation[0].0),
        census.by_allocation[0].1,
        mb(census.by_allocation[1].0),
        census.by_allocation[1].1,
        mb(census.by_allocation[2].0),
        census.by_allocation[2].1,
        mb(census.by_allocation[3].0),
        census.by_allocation[3].1,
        mb(census.write_combined),
    );
    upload_line(&census);
}

/// The `upload memory:` line: the write-combined memory of the census beside what the layer's
/// own pools and spares say they hold, so the part no counter names stands out.
fn upload_line(census: &Census) {
    let mb = |b: u64| b >> 20;
    let [uploads, shared, staging] = crate::pool::cpu_blocks();
    let [scratch_upload, scratch_shared, sources_upload, sources_shared] = crate::host::spare_bytes();
    let alive = |i: usize| crate::host::ALIVE[i].load(Relaxed);
    let made = |i: usize| crate::host::MADE[i].load(Relaxed);
    let cut = |i: usize| crate::pool::CUT_BUFFERS[i].load(Relaxed);
    let wc = &census.write_combined_by_allocation;
    let in_blocks = (uploads.0 + staging.0) * POOL_BLOCK;
    let textures = crate::pool::texture_blocks();
    let host_textures = [0, 1].map(|i| crate::resource::HOST_TEXTURES[i].load(Relaxed));
    let card = crate::host::host().and_then(|h| h.video_memory()).unwrap_or_default();
    tracing::info!(
        write_combined_mb = mb(census.write_combined),
        outside_pool_blocks_mb = mb(census.write_combined.saturating_sub(in_blocks)),
        "upload memory: {} MB write-combined, by allocation {} MB in {} of 256 MB or more, {} MB in {} of 16 to 256 MB \
         ({} MB in {} of exactly a pool block), {} MB in {} of 1 to 16 MB, {} MB in {} smaller | the pools' blocks: upload \
         {} ({} MB, {} MB free in them), shared {} ({} MB, {} MB free), texture staging {} ({} MB, {} MB free) | kept with \
         no list holding them: scratch chunks {} MB upload and {} MB shared, copy sources {} MB upload and {} MB shared; \
         scratch chunks alive {} ({} MB), other upload buffers held by lists {} ({} MB), texture staging {} MB | made \
         since the start: upload buffers {} ({} MB) and shared buffers {} ({} MB) of their own, {} and {} cut from \
         blocks | write-combined outside the upload and staging blocks: {} MB | texture blocks {} ({} MB, {} MB free, {} \
         MB held by textures), host textures alive {} ({} MB); the card's own {} MB in use of {} MB, the PC's shared \
         with the card {} MB in use",
        mb(census.write_combined),
        mb(wc[0].0),
        wc[0].1,
        mb(wc[1].0),
        wc[1].1,
        mb(census.write_combined_blocks.1),
        census.write_combined_blocks.0,
        mb(wc[2].0),
        wc[2].1,
        mb(wc[3].0),
        wc[3].1,
        uploads.0,
        mb(uploads.0 * POOL_BLOCK),
        mb(uploads.1),
        shared.0,
        mb(shared.0 * POOL_BLOCK),
        mb(shared.1),
        staging.0,
        mb(staging.0 * POOL_BLOCK),
        mb(staging.1),
        mb(scratch_upload),
        mb(scratch_shared),
        mb(sources_upload),
        mb(sources_shared),
        alive(1),
        mb(alive(2)),
        alive(6),
        mb(alive(7)),
        mb(crate::texture::live_staging_bytes()),
        made(0),
        mb(made(1)),
        made(2),
        mb(made(3)),
        cut(0),
        cut(1),
        mb(census.write_combined.saturating_sub(in_blocks)),
        textures[0],
        mb(textures[0] * POOL_BLOCK),
        mb(textures[1]),
        mb(textures[2]),
        host_textures[0],
        mb(host_textures[1]),
        mb(card[1]),
        mb(card[0]),
        mb(card[3]),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(base: usize, size: u64, kind: Kind) -> Region {
        Region { base, size, kind, allocation: base, write_combined: false, guard: false }
    }

    #[test]
    fn host_private_is_sorted_by_the_allocation_it_is_part_of() {
        let part = |base, allocation, size, write_combined| Region { base, size, kind: Kind::Private, allocation, write_combined, guard: false };
        let c = tally(
            [
                part(0x10_0000, 0x10_0000, 200 << 20, false),
                part(0x20_0000, 0x10_0000, 100 << 20, true),
                part(0x30_0000, 0x30_0000, 20 << 20, false),
                part(0x40_0000, 0x40_0000, 2 << 20, false),
                part(0x50_0000, 0x50_0000, 4096, false),
                part(0x10, 0x10, 1 << 30, false),
            ],
            |at| at < 0x1000,
        );
        assert_eq!(c.by_allocation, [(300 << 20, 1), (20 << 20, 1), (2 << 20, 1), (4096, 1)]);
        assert_eq!(c.write_combined, 100 << 20);
    }

    #[test]
    fn write_combined_is_sorted_by_allocation_and_pool_blocks_are_told_apart() {
        let part = |base, allocation, size, write_combined| Region { base, size, kind: Kind::Private, allocation, write_combined, guard: false };
        let c = tally(
            [
                part(0x1000_0000, 0x1000_0000, POOL_BLOCK, true),
                part(0x2000_0000, 0x2000_0000, POOL_BLOCK, true),
                part(0x3000_0000, 0x3000_0000, 32 << 20, true),
                part(0x4000_0000, 0x4000_0000, 2 << 20, true),
                part(0x5000_0000, 0x5000_0000, 2 << 20, false),
            ],
            |_| false,
        );
        assert_eq!(c.write_combined, (2 * POOL_BLOCK) + (34 << 20));
        assert_eq!(c.write_combined_by_allocation, [(0, 0), (2 * POOL_BLOCK + (32 << 20), 3), (2 << 20, 1), (0, 0)]);
        assert_eq!(c.write_combined_blocks, (2, 2 * POOL_BLOCK));
    }

    #[test]
    fn regions_are_sorted_by_owner() {
        let title = |at: usize| (0x1000..0x9000).contains(&at);
        let c = tally(
            [
                region(0x1000, 10, Kind::Private),
                region(0x2000, 20, Kind::Mapped),
                region(0x10000, 30, Kind::Private),
                region(0x20000, 40, Kind::Mapped),
                region(0x30000, 50, Kind::Image),
                region(0x4000, 60, Kind::Image),
            ],
            title,
        );
        assert_eq!(c.private, [10, 30]);
        assert_eq!(c.mapped, [20, 40]);
        assert_eq!(c.image, 110, "an image is an image wherever it lies");
        assert_eq!(c.regions, 6);
    }

    #[test]
    fn the_largest_regions_at_host_addresses_are_named_in_order() {
        let c = tally((0..10).map(|i| region(0x10_0000 + i * 0x1000, (i as u64 % 5) * 7 + 1, Kind::Private)), |_| false);
        let sizes: Vec<u64> = c.biggest.iter().map(|b| b.1).collect();
        assert_eq!(sizes.len(), BIGGEST);
        assert!(sizes.windows(2).all(|w| w[0] >= w[1]), "{sizes:?}");
        assert_eq!(sizes[0], 29);
        let inside = tally([region(0x10, 1 << 30, Kind::Private)], |_| true);
        assert!(inside.biggest.is_empty(), "the title's own are not asked about");
    }

    #[test]
    fn a_walk_of_this_process_finds_what_it_holds() {
        let big = vec![1u8; 64 << 20];
        let c = tally(committed_regions(), |_| false);
        assert!(c.private[1] >= 64 << 20, "{} MB private", c.private[1] >> 20);
        assert!(c.image > 0);
        assert!(c.regions > 10);
        drop(big);
    }
}