//! The APU heap: the title's audio memory, with the 32-bit APU addresses the audio hardware
//! takes. One heap per process, made by `ApuCreateHeap` or, when an APU or ACP function comes
//! first, with the console's default sizes. Its two parts, cached (wave data, the coprocessor's
//! queues) and non-cached (SHAPE contexts, notification words), are each reserved and committed
//! whole when the heap is made, charged to `Owner::Audio`, and given out first fit; an APU
//! address is its part's APU base plus the offset, so mapping either way is arithmetic.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::abi::{
    ALLOC_CACHED, ALLOC_NONCACHED, APU_E_HEAP_ALREADY_ALLOCATED, DEFAULT_CACHED, DEFAULT_NONCACHED, E_INVALIDARG, E_OUTOFMEMORY, HeapState,
    S_OK,
};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A block given out: the range it took (from `start`, including the bytes skipped to align it)
/// and the bytes asked for at `at`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Block {
    start: u32,
    size: u32,
    end: u32,
}

/// First-fit bookkeeping over offsets `0..len` of a range that starts at APU address `base`, so
/// alignment is the APU address's: free ranges merged with their neighbours, and the blocks by
/// the offset given out.
#[derive(Debug)]
pub struct Arena {
    base: u32,
    len: u32,
    free: BTreeMap<u32, u32>,
    blocks: BTreeMap<u32, Block>,
}

impl Arena {
    pub fn new(base: u32, len: u32) -> Arena {
        let mut free = BTreeMap::new();
        if len > 0 {
            free.insert(0, len);
        }
        Arena { base, len, free, blocks: BTreeMap::new() }
    }

    /// The offset of `size` bytes whose APU address is aligned to `align` (a power of two), sizes
    /// kept a multiple of 4.
    pub fn alloc(&mut self, size: u32, align: u32) -> Option<u32> {
        let taken = size.checked_next_multiple_of(4)?;
        let base = self.base;
        let (start, end, at) = self.free.iter().find_map(|(&start, &end)| {
            let at = base.checked_add(start)?.checked_next_multiple_of(align)? - base;
            (at.checked_add(taken)? <= end).then_some((start, end, at))
        })?;
        self.free.remove(&start);
        if at + taken < end {
            self.free.insert(at + taken, end);
        }
        self.blocks.insert(at, Block { start, size, end: at + taken });
        Some(at)
    }

    /// Gives back the block at `at`; false if none starts there.
    pub fn free(&mut self, at: u32) -> bool {
        let Some(block) = self.blocks.remove(&at) else {
            return false;
        };
        let (mut start, mut end) = (block.start, block.end);
        if let Some((&before, &before_end)) = self.free.range(..start).next_back()
            && before_end == start
        {
            self.free.remove(&before);
            start = before;
        }
        if let Some(after_end) = self.free.remove(&end) {
            end = after_end;
        }
        self.free.insert(start, end);
        true
    }

    /// The block holding `offset`: where it starts and its size.
    pub fn holding(&self, offset: u32) -> Option<(u32, u32)> {
        let (&at, block) = self.blocks.range(..=offset).next_back()?;
        (offset < at + block.size.max(1)).then_some((at, block.size))
    }

    pub fn state(&self) -> HeapState {
        let mut s = HeapState::default();
        for block in self.blocks.values() {
            s.allocations += 1;
            s.bytes_allocated += block.size;
            s.bytes_lost += block.end - block.start - block.size;
        }
        for (&start, &end) in &self.free {
            s.bytes_free += end - start;
            s.largest_free_block = s.largest_free_block.max(end - start);
        }
        debug_assert_eq!(s.bytes_free + s.bytes_allocated + s.bytes_lost, self.len);
        s
    }
}

/// Memory for one part, committed read-write and charged to `Owner::Audio`.
struct Backing {
    base: *mut u8,
    #[cfg(windows)]
    _region: xsemu_memory::Region,
    #[cfg(not(windows))]
    layout: std::alloc::Layout,
    #[cfg(not(windows))]
    _charge: xsemu_telemetry::ledger::Charge,
}

// SAFETY: the memory is shared with the title the way the console's is; the base never changes.
unsafe impl Send for Backing {}
// SAFETY: as above.
unsafe impl Sync for Backing {}

impl Backing {
    #[cfg(windows)]
    fn new(len: u32) -> Option<Backing> {
        use xsemu_memory::{Protect, Region};
        let mut region = Region::reserve(None, len as usize, xsemu_telemetry::Owner::Audio).ok()?;
        region.commit(0, len as usize, Protect::ReadWrite).ok()?;
        Some(Backing { base: region.base() as *mut u8, _region: region })
    }

    #[cfg(not(windows))]
    fn new(len: u32) -> Option<Backing> {
        use xsemu_telemetry::{Domain, Owner};
        let layout = std::alloc::Layout::from_size_align(len as usize, 1 << 16).ok()?;
        // SAFETY: `len` is not zero (each part is at least the default non-cached size).
        let base = unsafe { std::alloc::alloc_zeroed(layout) };
        (!base.is_null()).then(|| Backing { base, layout, _charge: xsemu_telemetry::ledger::charge(Owner::Audio, Domain::Ram, len as u64) })
    }
}

#[cfg(not(windows))]
impl Drop for Backing {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { std::alloc::dealloc(self.base, self.layout) };
    }
}

/// One of the heap's parts.
struct Part {
    apu: u32,
    len: u32,
    memory: Backing,
    arena: Mutex<Arena>,
}

impl Part {
    fn contains_apu(&self, apu: u32) -> bool {
        apu >= self.apu && apu - self.apu < self.len
    }

    fn offset_of(&self, ptr: usize) -> Option<u32> {
        let base = self.memory.base as usize;
        (ptr >= base && ptr - base < self.len as usize).then(|| (ptr - base) as u32)
    }
}

pub struct Heap {
    parts: [Part; 2],
}

/// Each part's APU base agrees with its address in the low 24 bits, so a block aligned in one is
/// aligned in the other, up to this; the Core refuses larger alignments. The first part starts
/// at or above it, so no APU address is 0, which means none to the hardware.
pub const MAX_ALIGN: u32 = 1 << 24;

/// A part's size is a whole number of these: the console backs the heap with its 64 KiB
/// physical pages, and a title may size a part to its own blocks and count on the rest of the
/// last page for its SHAPE contexts.
pub const PART_PAGE: u32 = 1 << 16;

impl Heap {
    fn new(cached: u32, non_cached: u32) -> Result<Heap, i32> {
        let part = |from: u32, len: u32| -> Result<Part, i32> {
            let len = len.checked_next_multiple_of(PART_PAGE).ok_or(E_OUTOFMEMORY)?;
            let start = from.checked_next_multiple_of(MAX_ALIGN).ok_or(E_OUTOFMEMORY)?;
            // The part's APU range fits for any phase before its memory is made.
            start.checked_add(MAX_ALIGN - 1).and_then(|a| a.checked_add(len)).ok_or(E_OUTOFMEMORY)?;
            let memory = Backing::new(len).ok_or(E_OUTOFMEMORY)?;
            let apu = start + (memory.base as usize % MAX_ALIGN as usize) as u32;
            Ok(Part { apu, len, memory, arena: Mutex::new(Arena::new(apu, len)) })
        };
        let cached = part(MAX_ALIGN, cached)?;
        let non_cached = part(cached.apu + cached.len, non_cached)?;
        Ok(Heap { parts: [cached, non_cached] })
    }

    fn part(&self, flags: u32) -> Option<&Part> {
        match flags {
            ALLOC_CACHED => Some(&self.parts[0]),
            ALLOC_NONCACHED => Some(&self.parts[1]),
            _ => None,
        }
    }

    /// Allocates from one part: the block's address and its APU address.
    pub fn alloc(&self, size: u32, align: u32, flags: u32) -> Result<(*mut u8, u32), i32> {
        let part = self.part(flags).ok_or(E_INVALIDARG)?;
        if align > MAX_ALIGN {
            return Err(E_INVALIDARG);
        }
        let _scope = owner_scope(Owner::Audio);
        let at = lock(&part.arena).alloc(size, align).ok_or(E_OUTOFMEMORY)?;
        // SAFETY: inside the part's committed memory.
        let ptr = unsafe { part.memory.base.add(at as usize) };
        // SAFETY: the block is the caller's now; the console gives it out zeroed only the first
        // time, the Core every time.
        unsafe { ptr.write_bytes(0, size as usize) };
        Ok((ptr, part.apu + at))
    }

    pub fn free(&self, ptr: *const u8) -> bool {
        let _scope = owner_scope(Owner::Audio);
        self.parts.iter().any(|part| part.offset_of(ptr as usize).is_some_and(|at| lock(&part.arena).free(at)))
    }

    /// The APU address of a byte of a block given out, 0 elsewhere.
    pub fn apu_of(&self, ptr: *const u8) -> u32 {
        self.parts
            .iter()
            .find_map(|part| {
                let offset = part.offset_of(ptr as usize)?;
                lock(&part.arena).holding(offset)?;
                Some(part.apu + offset)
            })
            .unwrap_or(0)
    }

    /// The address of a byte of a block given out, by its APU address.
    pub fn ptr_of(&self, apu: u32) -> Option<*mut u8> {
        let part = self.parts.iter().find(|p| p.contains_apu(apu))?;
        let offset = apu - part.apu;
        lock(&part.arena).holding(offset)?;
        // SAFETY: inside the part's memory.
        Some(unsafe { part.memory.base.add(offset as usize) })
    }

    /// `len` bytes at an APU address, if one part holds them all. For the hardware's reads and
    /// writes of what the title points it at; the title writes the same memory at the same time.
    pub fn bytes(&self, apu: u32, len: usize) -> Option<*mut u8> {
        let part = self.parts.iter().find(|p| p.contains_apu(apu))?;
        let offset = (apu - part.apu) as usize;
        (offset.checked_add(len)? <= part.len as usize).then(|| {
            // SAFETY: inside the part's memory.
            unsafe { part.memory.base.add(offset) }
        })
    }

    pub fn state(&self, flags: u32) -> Option<HeapState> {
        self.part(flags).map(|part| lock(&part.arena).state())
    }

    /// The parts' sizes and what is given out of each, for the overlay and the log.
    pub fn usage(&self) -> [(u32, u32); 2] {
        self.parts.each_ref().map(|part| {
            let s = lock(&part.arena).state();
            (part.len, s.bytes_allocated + s.bytes_lost)
        })
    }
}

static HEAP: OnceLock<Heap> = OnceLock::new();
static MAKING: Mutex<()> = Mutex::new(());

/// The heap, made with the console's default sizes if nothing made it yet.
pub fn heap() -> Result<&'static Heap, i32> {
    if let Some(heap) = HEAP.get() {
        return Ok(heap);
    }
    match make(DEFAULT_CACHED, DEFAULT_NONCACHED) {
        Ok(()) | Err(APU_E_HEAP_ALREADY_ALLOCATED) => HEAP.get().ok_or(E_OUTOFMEMORY),
        Err(e) => Err(e),
    }
}

/// The heap if one exists, without making it.
pub fn existing() -> Option<&'static Heap> {
    HEAP.get()
}

fn make(cached: u32, non_cached: u32) -> Result<(), i32> {
    let _scope = owner_scope(Owner::Audio);
    let _making = lock(&MAKING);
    if HEAP.get().is_some() {
        return Err(APU_E_HEAP_ALREADY_ALLOCATED);
    }
    let heap = Heap::new(cached, non_cached)?;
    let _ = HEAP.set(heap);
    Ok(())
}

/// `ApuCreateHeap(cached, non_cached)`: once per process, before any other APU or ACP call.
pub(crate) extern "system" fn create_heap(cached: u32, non_cached: u32) -> i32 {
    if cached == 0 {
        return E_INVALIDARG;
    }
    match make(cached, if non_cached == 0 { DEFAULT_NONCACHED } else { non_cached }) {
        Ok(()) => S_OK,
        Err(e) => e,
    }
}

/// `ApuAlloc(virtual out, APU address out (optional), size, alignment, flags)`.
pub(crate) extern "system" fn alloc(out: *mut *mut u8, apu: *mut u32, size: u32, align: u32, flags: u32) -> i32 {
    if out.is_null() || size == 0 || align < 4 || !align.is_power_of_two() || !matches!(flags, ALLOC_CACHED | ALLOC_NONCACHED) {
        return E_INVALIDARG;
    }
    let result = heap().and_then(|heap| heap.alloc(size, align, flags));
    let (ptr, address) = match result {
        Ok(block) => block,
        Err(e) => {
            // SAFETY: checked non-null; the console nulls the outputs on failure.
            unsafe {
                out.write(std::ptr::null_mut());
                if !apu.is_null() {
                    apu.write(0);
                }
            }
            return e;
        }
    };
    // SAFETY: checked non-null; the APU address is optional.
    unsafe {
        out.write(ptr);
        if !apu.is_null() {
            apu.write(address);
        }
    }
    S_OK
}

/// `ApuFree(virtual address)`.
pub(crate) extern "system" fn free(ptr: *mut u8) {
    if let Some(heap) = existing() {
        heap.free(ptr);
    }
}

/// `ApuMapVirtualAddress(virtual address)`: 0 for one no block holds.
pub(crate) extern "system" fn map_virtual(ptr: *const u8) -> u32 {
    heap().map_or(0, |heap| heap.apu_of(ptr))
}

/// `ApuMapApuAddress(APU address)`: null for one no block holds.
pub(crate) extern "system" fn map_apu(apu: u32) -> *mut u8 {
    heap().ok().and_then(|heap| heap.ptr_of(apu)).unwrap_or(std::ptr::null_mut())
}

/// `ApuIsVirtualAddressValid(virtual address, alignment of its APU address)`.
pub(crate) extern "system" fn is_valid(ptr: *const u8, align: u32) -> bool {
    let apu = map_virtual(ptr);
    apu != 0 && (align == 0 || apu.is_multiple_of(align))
}

/// `ApuHeapGetState(state out, flags)`.
pub(crate) extern "system" fn get_state(state: *mut HeapState, flags: u32) -> i32 {
    if state.is_null() {
        return E_INVALIDARG;
    }
    let s = match heap() {
        Ok(heap) => match heap.state(flags) {
            Some(s) => s,
            None => return E_INVALIDARG,
        },
        Err(e) => return e,
    };
    // SAFETY: checked non-null.
    unsafe { state.write(s) };
    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arena_gives_out_first_fit_and_merges_what_comes_back() {
        let mut a = Arena::new(0x10000, 0x1000);
        let x = a.alloc(0x100, 4).unwrap();
        let y = a.alloc(0x10, 0x100).unwrap();
        let z = a.alloc(6, 4).unwrap();
        assert_eq!((x, y, z), (0, 0x100, 0x110));
        let s = a.state();
        assert_eq!((s.allocations, s.bytes_allocated, s.bytes_lost), (3, 0x116, 2));
        assert_eq!(a.holding(0x105), Some((0x100, 0x10)));
        assert_eq!(a.holding(0x10f), Some((0x100, 0x10)));
        assert_eq!(a.holding(0x118), None);
        assert!(a.free(y) && !a.free(y));
        assert!(a.free(x) && a.free(z));
        let s = a.state();
        assert_eq!((s.bytes_free, s.largest_free_block, s.allocations), (0x1000, 0x1000, 0));
        assert_eq!(a.alloc(0x1000, 4), Some(0));
        assert_eq!(a.alloc(4, 4), None);
    }

    #[test]
    fn alignment_padding_counts_as_lost_and_returns_with_the_block() {
        let mut a = Arena::new(0x10000, 0x1000);
        a.alloc(4, 4).unwrap();
        let b = a.alloc(0x40, 0x800).unwrap();
        assert_eq!(b, 0x800);
        assert_eq!(a.state().bytes_lost, 0x800 - 4);
        a.free(b);
        assert_eq!(a.state().bytes_lost, 0);
        assert_eq!(a.state().largest_free_block, 0x1000 - 4);
    }

    #[test]
    fn a_heap_rounds_its_parts_to_whole_physical_pages() {
        let heap = Heap::new((4 << 20) + 0x6e00, 0x22_6e00).unwrap();
        assert_eq!(heap.state(ALLOC_NONCACHED).unwrap().bytes_free, 0x23_0000);
        assert_eq!(heap.state(ALLOC_CACHED).unwrap().bytes_free, 0x41_0000);
        // 350 XMA contexts, then the block the part was sized for, at its alignment.
        assert!(heap.alloc(350 * 64, 256, ALLOC_NONCACHED).is_ok());
        assert!(heap.alloc(0x22_2e00, 0x800, ALLOC_NONCACHED).is_ok());
        assert!(heap.alloc((4 << 20) + 0x6e00, 4, ALLOC_CACHED).is_ok());
        assert_eq!(Heap::new(0xff00_0000, PART_PAGE).err(), Some(E_OUTOFMEMORY), "refused before any memory is made");
    }

    #[test]
    fn the_heap_maps_both_ways_and_refuses_what_the_console_refuses() {
        let heap = Heap::new(4 << 20, 1 << 16).unwrap();
        let (p, apu) = heap.alloc(100, 64, ALLOC_CACHED).unwrap();
        assert_eq!(apu % 64, 0);
        assert_eq!(heap.apu_of(p), apu);
        // SAFETY: inside the block.
        assert_eq!(heap.apu_of(unsafe { p.add(99) }), apu + 99);
        assert_eq!(heap.ptr_of(apu + 50), Some(p.wrapping_add(50)));
        let (q, napu) = heap.alloc(16, 16, ALLOC_NONCACHED).unwrap();
        assert!(napu >= MAX_ALIGN + (4 << 20));
        // Alignment holds for the APU address and the address alike, past the parts' own.
        let (big, big_apu) = heap.alloc(4, 1 << 20, ALLOC_CACHED).unwrap();
        assert_eq!((big as usize % (1 << 20), big_apu % (1 << 20)), (0, 0));
        assert_eq!(heap.alloc(4, MAX_ALIGN * 2, ALLOC_CACHED), Err(E_INVALIDARG));
        assert_eq!(heap.ptr_of(napu), Some(q));
        assert!(heap.free(p));
        assert_eq!(heap.apu_of(p), 0);
        assert_eq!(heap.ptr_of(apu), None);
        assert_eq!(heap.alloc(5 << 20, 4, ALLOC_CACHED), Err(E_OUTOFMEMORY));
        assert_eq!(heap.alloc(4, 4, 3), Err(E_INVALIDARG));
        assert_eq!(heap.state(ALLOC_NONCACHED).unwrap().allocations, 1);
        assert!(heap.bytes(napu, 16).is_some());
        assert!(heap.bytes(napu, 1 << 17).is_none());
    }

    #[test]
    fn the_exports_check_their_arguments() {
        let mut p = std::ptr::null_mut();
        let mut apu = 0;
        assert_eq!(alloc(&mut p, &mut apu, 0, 4, ALLOC_CACHED), E_INVALIDARG);
        assert_eq!(alloc(&mut p, &mut apu, 16, 2, ALLOC_CACHED), E_INVALIDARG);
        assert_eq!(alloc(&mut p, &mut apu, 16, 12, ALLOC_CACHED), E_INVALIDARG);
        assert_eq!(alloc(&mut p, &mut apu, 16, 4, 0), E_INVALIDARG);
        assert_eq!(alloc(std::ptr::null_mut(), &mut apu, 16, 4, ALLOC_CACHED), E_INVALIDARG);
        assert_eq!(create_heap(0, 0), E_INVALIDARG);
        // The first call made the default heap, so creating one now is too late.
        assert_eq!(alloc(&mut p, &mut apu, 16, 16, ALLOC_CACHED), S_OK);
        assert_eq!(create_heap(1 << 20, 0), APU_E_HEAP_ALREADY_ALLOCATED);
        assert!(is_valid(p, 16));
        assert_eq!(map_apu(apu), p);
        assert_eq!(map_virtual(p), apu);
        let mut s = HeapState::default();
        assert_eq!(get_state(&mut s, ALLOC_CACHED), S_OK);
        assert!(s.allocations >= 1 && s.bytes_free < DEFAULT_CACHED);
        free(p);
        assert_eq!(get_state(&mut s, 7), E_INVALIDARG);
    }
}
