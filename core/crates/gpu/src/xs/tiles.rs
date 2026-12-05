//! Host memory for placed textures, a subresource at a time. A title streams a texture by placing it over an
//! address range and mapping pages under the mips it has, so most of a streamed texture's range has no memory
//! behind it on the console. A committed host texture would take VRAM for all of it; a placed texture the Core
//! fills from title memory is instead a reserved host texture, whose 64 KiB tiles come from shared heaps a
//! subresource at a time: when its fill finds a page of the subresource mapped, or a copy writes it. A subresource
//! whose pages are all unmapped since gives its tiles back. The packed mips at the end of each slice map and stay
//! mapped as one. Tiles are only mapped and unmapped on the fill queue, which every queue's submits wait for, so a
//! tile given back is another texture's only after the work before it on that queue. A heap is made when a
//! subresource finds no room and released once the fill queue is past its last tile's work.
//!
//! A title reuses a pool's memory by placing newer textures over older ones it keeps. A subresource whose title
//! bytes are all under textures used after it ([`Cover`]) holds bytes the title has given to them: when its pages
//! are written, it gives its tiles back instead of being filled with the newer textures' bytes. It takes tiles
//! again when it's filled once it isn't covered: when a texture over it goes, or it's used again.

use std::collections::BTreeMap;
use std::ops::Range as Bytes;

use super::small::Units;

/// Bytes of one tile, the host's unit of a reserved resource's memory.
pub const TILE: u64 = 0x1_0000;
/// Tiles of one shared heap, 16 MiB.
pub const HEAP_TILES: usize = 256;

/// Some of a subresource's tiles: tiles `[first, first + count)` of heap `heap`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub heap: usize,
    pub first: usize,
    pub count: usize,
}

struct Slot<H> {
    heap: H,
    units: Units,
    /// The fill queue's fence value after which nothing uses its tiles, once it has none taken.
    emptied: Option<u64>,
}

/// The shared heaps and which of their tiles are taken.
pub struct Book<H> {
    slots: Vec<Option<Slot<H>>>,
}

impl<H> Default for Book<H> {
    fn default() -> Self {
        Book { slots: Vec::new() }
    }
}

impl<H> Book<H> {
    /// `count` tiles, from the free runs of the heaps there are first, in order, and the rest from heaps `make`
    /// makes: a subresource's tiles needn't be in a row, so no free tile is left behind while a heap is made.
    /// Nothing is taken when a heap can't be made.
    pub fn take<E>(&mut self, count: usize, mut make: impl FnMut() -> Result<H, E>) -> Result<Vec<Range>, E> {
        let mut out = Vec::new();
        let mut before: Vec<(usize, Option<u64>)> = Vec::new();
        let mut left = count;
        while left > 0 {
            let found = self.slots.iter_mut().enumerate().find_map(|(i, s)| {
                let s = s.as_mut()?;
                let (first, n) = s.units.take_up_to(left)?;
                before.push((i, s.emptied.take()));
                Some((i, first, n))
            });
            let (heap, first, n) = match found {
                Some(at) => at,
                None => match make() {
                    Ok(heap) => {
                        let n = left.min(HEAP_TILES);
                        let mut units = Units::with(HEAP_TILES);
                        let first = units.take(n).expect("a fresh heap holds a heap's tiles");
                        let slot = Slot { heap, units, emptied: None };
                        let i = match self.slots.iter().position(Option::is_none) {
                            Some(i) => {
                                self.slots[i] = Some(slot);
                                i
                            }
                            None => {
                                self.slots.push(Some(slot));
                                self.slots.len() - 1
                            }
                        };
                        (i, first, n)
                    }
                    Err(e) => {
                        self.give(&out, 0);
                        for (i, emptied) in before.into_iter().rev() {
                            if let Some(Some(s)) = self.slots.get_mut(i)
                                && s.units.empty()
                                && emptied.is_some()
                            {
                                s.emptied = emptied;
                            }
                        }
                        return Err(e);
                    }
                },
            };
            out.push(Range { heap, first, count: n });
            left -= n;
        }
        Ok(out)
    }

    /// Gives `ranges` back, unused by the fill queue's work after fence value `after`.
    pub fn give(&mut self, ranges: &[Range], after: u64) {
        for r in ranges {
            let Some(Some(s)) = self.slots.get_mut(r.heap) else { continue };
            s.units.give(r.first, r.count);
            if s.units.empty() {
                s.emptied = Some(after);
            }
        }
    }

    /// Releases each heap with no tiles taken that the fill queue, at fence value `completed`, is past.
    pub fn sweep(&mut self, completed: u64) {
        for s in &mut self.slots {
            if s.as_ref().is_some_and(|s| s.emptied.is_some_and(|e| e <= completed)) {
                *s = None;
            }
        }
    }

    pub fn heap(&self, i: usize) -> Option<&H> {
        self.slots.get(i)?.as_ref().map(|s| &s.heap)
    }

    /// How many heaps there are now.
    pub fn heaps(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }
}

/// Where tile `k` of a subresource `width` by `height` tiles is.
pub fn coordinate(k: u32, width: u32, height: u32) -> (u32, u32, u32) {
    let (w, h) = (width.max(1), height.max(1));
    (k % w, (k / w) % h, k / (w * h))
}

#[derive(Clone, Copy, Debug)]
struct Entry<T> {
    end: u64,
    /// When it was last used: placed, or used again.
    used: u64,
    /// Its layout: textures at one start with one layout hold the same bytes the same way.
    layout: u64,
    value: T,
}

/// Filled textures' title bytes and the order of their last use: being placed, or used again by a view or a copy.
/// Kept by length class, the class of lengths in `[2^k, 2^(k+1))`, so a lookup reads only the textures starting
/// close enough below it to reach it.
#[derive(Debug)]
pub struct Cover<T> {
    /// Per length class: (start, serial) -> the texture.
    classes: [BTreeMap<(u64, u64), Entry<T>>; 64],
    /// The classes that hold a texture, a bit each.
    held: u64,
    clock: u64,
}

impl<T> Default for Cover<T> {
    fn default() -> Self {
        Cover { classes: std::array::from_fn(|_| BTreeMap::new()), held: 0, clock: 0 }
    }
}

impl<T: Copy> Cover<T> {
    fn class(bytes: u64) -> usize {
        bytes.max(1).ilog2() as usize
    }

    fn get(&self, start: u64, bytes: u64, serial: u64) -> Option<&Entry<T>> {
        self.classes[Self::class(bytes)].get(&(start, serial))
    }

    /// Each texture reaching any of `[start, end)`: its start and entry.
    fn reaching(&self, start: u64, end: u64) -> impl Iterator<Item = (u64, &Entry<T>)> + '_ {
        let mut held = self.held;
        std::iter::from_fn(move || {
            (held != 0).then(|| {
                let k = held.trailing_zeros() as usize;
                held &= held - 1;
                k
            })
        })
        .flat_map(move |k| {
            let lowest = start.saturating_sub((2u64 << k.min(62)) - 1);
            self.classes[k].range((lowest, 0)..(end, 0)).filter(move |(_, e)| start < e.end).map(|(&(s, _), e)| (s, e))
        })
    }

    /// Notes a texture placed over `[start, start + bytes)` with layout `layout`, used after every one noted before it.
    pub fn insert(&mut self, start: u64, bytes: u64, serial: u64, layout: u64, value: T) {
        if bytes == 0 {
            return;
        }
        let k = Self::class(bytes);
        self.clock += 1;
        self.classes[k].insert((start, serial), Entry { end: start.saturating_add(bytes), used: self.clock, layout, value });
        self.held |= 1 << k;
    }

    /// Takes a texture out: the textures it was over that were used before it, with the bytes of theirs it was
    /// over.
    pub fn remove(&mut self, start: u64, bytes: u64, serial: u64) -> Vec<(T, Bytes<u64>)> {
        let k = Self::class(bytes);
        let Some(gone) = self.classes[k].remove(&(start, serial)) else { return Vec::new() };
        if self.classes[k].is_empty() {
            self.held &= !(1 << k);
        }
        self.reaching(start, gone.end)
            .filter(|(_, e)| e.used < gone.used)
            .map(|(s, e)| (e.value, s.max(start)..e.end.min(gone.end)))
            .collect()
    }

    /// A texture is used again, after every other: what it holds for it when one used after it was over it till now.
    pub fn touch(&mut self, start: u64, bytes: u64, serial: u64) -> Option<T> {
        let e = self.get(start, bytes, serial)?;
        let (end, used) = (e.end, e.used);
        if !self.reaching(start, end).any(|(_, e)| e.used > used) {
            return None;
        }
        self.clock += 1;
        let clock = self.clock;
        let e = self.classes[Self::class(bytes)].get_mut(&(start, serial))?;
        e.used = clock;
        Some(e.value)
    }

    /// Whether every byte of `bytes` is under textures used after the one at `[start, start + len)`, other than ones
    /// at its start with its layout, which hold its bytes as it does.
    pub fn covered(&self, start: u64, len: u64, serial: u64, bytes: Bytes<u64>) -> bool {
        let Some((used, layout)) = self.get(start, len, serial).map(|e| (e.used, e.layout)) else { return false };
        let mut over: Vec<(u64, u64)> = self
            .reaching(bytes.start, bytes.end)
            .filter(|&(s, e)| e.used > used && !(s == start && e.layout == layout))
            .map(|(s, e)| (s, e.end))
            .collect();
        over.sort_unstable();
        let mut at = bytes.start;
        for (s, e) in over {
            if s > at {
                return false;
            }
            at = at.max(e);
            if at >= bytes.end {
                return true;
            }
        }
        false
    }

    /// Every texture, with its bytes.
    pub fn each(&self) -> impl Iterator<Item = (Bytes<u64>, T)> + '_ {
        self.classes.iter().flat_map(|c| c.iter().map(|(&(s, _), e)| (s..e.end, e.value)))
    }
}

#[cfg(windows)]
pub use self::win::{Reserved, Tiles};

#[cfg(windows)]
mod win {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

    use windows::Win32::Graphics::Direct3D12::*;
    use xsemu_telemetry::alloc::owner_scope;
    use xsemu_telemetry::{Charge, Domain, Owner, charge};

    use super::{Book, HEAP_TILES, Range, TILE, coordinate};

    struct Heap {
        heap: ID3D12Heap,
        _vram: Charge,
    }

    // SAFETY: D3D12 heaps are free-threaded.
    unsafe impl Send for Heap {}

    /// A device's shared tile heaps.
    #[derive(Default)]
    pub struct Tiles {
        book: Mutex<Book<Heap>>,
        tier: OnceLock<i32>,
        /// The fill queue's last fence value signalled.
        value: AtomicU64,
        /// Whether tiles were mapped or unmapped since that signal.
        pending: AtomicBool,
    }

    fn lock<H>(book: &Mutex<Book<H>>) -> MutexGuard<'_, Book<H>> {
        book.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One mapping unit of a reserved texture: a subresource, or a slice's packed mips.
    struct Unit {
        subresource: u32,
        packed: bool,
        width: u32,
        height: u32,
        tiles: u32,
    }

    /// A reserved host texture's units and the tiles mapped to each.
    pub struct Reserved {
        tiles: Arc<Tiles>,
        units: Vec<Unit>,
        /// Each subresource's unit.
        of: Vec<usize>,
        mapped: Mutex<Vec<Option<Vec<Range>>>>,
    }

    impl Tiles {
        /// The fill queue signalled `value`.
        pub fn signalled(&self, value: u64) {
            self.value.store(value, Ordering::Release);
            self.pending.store(false, Ordering::Release);
        }

        /// Whether tiles were mapped or unmapped on the fill queue since its last signal, which submits must wait for.
        pub fn pending(&self) -> bool {
            self.pending.load(Ordering::Acquire)
        }

        /// The fill queue's next fence value: the first that follows every tile mapping recorded so far.
        fn next(&self) -> u64 {
            self.value.load(Ordering::Acquire) + 1
        }

        /// Releases the heaps the fill queue, at fence value `completed`, is past using.
        pub fn sweep(&self, completed: u64) {
            lock(&self.book).sweep(completed);
        }

        /// How many shared tile heaps there are now.
        pub fn heaps(&self) -> usize {
            lock(&self.book).heaps()
        }

        fn tier(&self, device: &ID3D12Device) -> i32 {
            *self.tier.get_or_init(|| {
                let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
                // SAFETY: the feature's own structure and size.
                let asked = unsafe {
                    device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS, (&raw mut options).cast(), size_of_val(&options) as u32)
                };
                if asked.is_ok() { options.TiledResourcesTier.0 } else { 0 }
            })
        }

        /// A reserved host texture for `desc` in `state` with no tiles mapped, and its units; `None` when the host's
        /// tiled resources can't hold it (reads of unmapped tiles must return zeros, tier 2; a volume needs tier 3)
        /// or the host refused it.
        pub fn reserve(
            self: &Arc<Self>,
            device: &ID3D12Device,
            desc: &D3D12_RESOURCE_DESC,
            state: D3D12_RESOURCE_STATES,
        ) -> Option<(ID3D12Resource, Reserved)> {
            let volume = desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
            let need = if volume { D3D12_TILED_RESOURCES_TIER_3 } else { D3D12_TILED_RESOURCES_TIER_2 };
            if self.tier(device) < need.0 || desc.SampleDesc.Count > 1 {
                return None;
            }
            let reserved = D3D12_RESOURCE_DESC { Layout: D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE, Alignment: 0, ..*desc };
            let mut r: Option<ID3D12Resource> = None;
            // SAFETY: a valid device and description.
            unsafe { device.CreateReservedResource(&reserved, state, None, &mut r) }.ok()?;
            let host = r?;
            // SAFETY: a valid resource.
            let made = unsafe { host.GetDesc() };
            let mips = u32::from(made.MipLevels);
            let slices = if volume { 1 } else { u32::from(made.DepthOrArraySize) };
            let count = mips * slices;
            let mut tilings = vec![D3D12_SUBRESOURCE_TILING::default(); count as usize];
            let (mut total, mut packed, mut shape, mut n) = (0u32, D3D12_PACKED_MIP_INFO::default(), D3D12_TILE_SHAPE::default(), count);
            // SAFETY: an array as long as the count given.
            unsafe {
                device.GetResourceTiling(
                    &host,
                    Some(&mut total),
                    Some(&mut packed),
                    Some(&mut shape),
                    Some(&mut n),
                    0,
                    tilings.as_mut_ptr(),
                )
            };
            let standard = u32::from(packed.NumStandardMips).min(mips);
            let mut units = Vec::new();
            let mut of = vec![0usize; count as usize];
            for slice in 0..slices {
                for mip in 0..standard {
                    let sub = mip + slice * mips;
                    let t = tilings[sub as usize];
                    of[sub as usize] = units.len();
                    let tiles = t.WidthInTiles * u32::from(t.HeightInTiles) * u32::from(t.DepthInTiles);
                    units.push(Unit { subresource: sub, packed: false, width: t.WidthInTiles, height: t.HeightInTiles.into(), tiles });
                }
                if standard < mips {
                    for mip in standard..mips {
                        of[(mip + slice * mips) as usize] = units.len();
                    }
                    let first = standard + slice * mips;
                    units.push(Unit { subresource: first, packed: true, width: 0, height: 0, tiles: packed.NumTilesForPackedMips });
                }
            }
            let mapped = Mutex::new(units.iter().map(|_| None).collect());
            Some((host, Reserved { tiles: self.clone(), units, of, mapped }))
        }
    }

    impl Reserved {
        /// Whether subresource `sub` has its tiles.
        pub fn mapped(&self, sub: u32) -> bool {
            let Some(&unit) = self.of.get(sub as usize) else { return false };
            self.mapped.lock().unwrap_or_else(|e| e.into_inner())[unit].is_some()
        }

        /// Gives subresource `sub` of `host` its tiles on `queue`, the fill queue, if it has none: whether it took
        /// any now.
        pub fn map(
            &self,
            device: &ID3D12Device,
            queue: &ID3D12CommandQueue,
            host: &ID3D12Resource,
            sub: u32,
        ) -> windows::core::Result<bool> {
            let Some(&unit) = self.of.get(sub as usize) else { return Ok(false) };
            let mut mapped = self.mapped.lock().unwrap_or_else(|e| e.into_inner());
            if mapped[unit].is_some() {
                return Ok(false);
            }
            let u = &self.units[unit];
            let mut book = lock(&self.tiles.book);
            let ranges = book.take(u.tiles as usize, || {
                let _scope = owner_scope(Owner::GpuTextures);
                let desc = D3D12_HEAP_DESC {
                    SizeInBytes: HEAP_TILES as u64 * TILE,
                    Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    Alignment: 0,
                    Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
                };
                let mut heap: Option<ID3D12Heap> = None;
                let drv0 = crate::xs::resource::diag_drv_before();
                // SAFETY: a valid device and heap description.
                unsafe { device.CreateHeap(&desc, &mut heap)? };
                crate::xs::resource::diag_drv_after(3, drv0, HEAP_TILES as u64 * TILE);
                let heap = heap.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
                Ok::<_, windows::core::Error>(Heap { heap, _vram: charge(Owner::GpuTextures, Domain::Vram, HEAP_TILES as u64 * TILE) })
            })?;
            let mut k = 0u32;
            for r in &ranges {
                let (x, y, z) = if u.packed { (k, 0, 0) } else { coordinate(k, u.width, u.height) };
                let at = D3D12_TILED_RESOURCE_COORDINATE { X: x, Y: y, Z: z, Subresource: u.subresource };
                let size = D3D12_TILE_REGION_SIZE { NumTiles: r.count as u32, ..Default::default() };
                let heap = book.heap(r.heap).map(|h| h.heap.clone());
                let (flags, first, count) = ([D3D12_TILE_RANGE_FLAG_NONE], [r.first as u32], [r.count as u32]);
                // SAFETY: a reserved resource, a region inside its unit and a run of tiles inside the heap.
                unsafe {
                    queue.UpdateTileMappings(
                        host,
                        1,
                        Some(&at),
                        Some(&size),
                        heap.as_ref(),
                        1,
                        Some(flags.as_ptr()),
                        Some(first.as_ptr()),
                        Some(count.as_ptr()),
                        D3D12_TILE_MAPPING_FLAG_NONE,
                    )
                };
                k += r.count as u32;
            }
            mapped[unit] = Some(ranges);
            self.tiles.pending.store(true, Ordering::Release);
            Ok(true)
        }

        /// Takes subresource `sub`'s tiles back on `queue`, the fill queue, unless it's in the packed mips: whether
        /// it had any.
        pub fn unmap(&self, queue: &ID3D12CommandQueue, host: &ID3D12Resource, sub: u32) -> bool {
            let Some(&unit) = self.of.get(sub as usize) else { return false };
            let u = &self.units[unit];
            if u.packed {
                return false;
            }
            let Some(ranges) = self.mapped.lock().unwrap_or_else(|e| e.into_inner())[unit].take() else { return false };
            let at = D3D12_TILED_RESOURCE_COORDINATE { Subresource: u.subresource, ..Default::default() };
            let size = D3D12_TILE_REGION_SIZE { NumTiles: u.tiles, ..Default::default() };
            let (flags, count) = ([D3D12_TILE_RANGE_FLAG_NULL], [u.tiles]);
            // SAFETY: a reserved resource and its unit's whole region, left with no memory.
            unsafe {
                queue.UpdateTileMappings(
                    host,
                    1,
                    Some(&at),
                    Some(&size),
                    None,
                    1,
                    Some(flags.as_ptr()),
                    None,
                    Some(count.as_ptr()),
                    D3D12_TILE_MAPPING_FLAG_NONE,
                )
            };
            lock(&self.tiles.book).give(&ranges, self.tiles.next());
            self.tiles.pending.store(true, Ordering::Release);
            true
        }

        /// Whether subresource `sub` is in a slice's packed mips, which map as one and stay mapped.
        pub fn packed(&self, sub: u32) -> bool {
            self.of.get(sub as usize).is_some_and(|&u| self.units[u].packed)
        }

        /// How many subresources it has.
        pub fn subresources(&self) -> u32 {
            self.of.len() as u32
        }

        /// Bytes of tiles mapped now.
        pub fn bytes(&self) -> u64 {
            let mapped = self.mapped.lock().unwrap_or_else(|e| e.into_inner());
            mapped.iter().flatten().flatten().map(|r| r.count as u64 * TILE).sum()
        }
    }

    impl Drop for Reserved {
        fn drop(&mut self) {
            let mapped = std::mem::take(&mut *self.mapped.lock().unwrap_or_else(|e| e.into_inner()));
            let after = self.tiles.next();
            let mut book = lock(&self.tiles.book);
            for ranges in mapped.iter().flatten() {
                book.give(ranges, after);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_tiles_are_taken_before_a_heap_is_made() {
        let mut book: Book<u32> = Book::default();
        let mut made = 0;
        let mut make = || -> Result<u32, ()> {
            made += 1;
            Ok(made)
        };
        assert_eq!(book.take(3, &mut make).unwrap(), [Range { heap: 0, first: 0, count: 3 }]);
        assert_eq!(
            book.take(HEAP_TILES + 2, &mut make).unwrap(),
            [Range { heap: 0, first: 3, count: HEAP_TILES - 3 }, Range { heap: 1, first: 0, count: 5 }]
        );
        assert_eq!(book.heaps(), 2);
        assert_eq!(book.heap(1), Some(&2));
        book.give(&[Range { heap: 0, first: 10, count: 4 }], 0);
        assert_eq!(
            book.take(6, &mut make).unwrap(),
            [Range { heap: 0, first: 10, count: 4 }, Range { heap: 1, first: 5, count: 2 }],
            "a gap left in one heap, then the next heap's free tiles"
        );
        assert_eq!(book.heaps(), 2);
    }

    #[test]
    fn a_heap_goes_only_once_empty_and_the_fill_queue_is_past_it() {
        let mut book: Book<u32> = Book::default();
        let a = book.take(4, || Ok::<_, ()>(7)).unwrap();
        let b = book.take(4, || Ok::<_, ()>(8)).unwrap();
        book.give(&a, 10);
        book.sweep(100);
        assert_eq!(book.heaps(), 1, "tiles still taken keep it");
        book.give(&b, 12);
        book.sweep(11);
        assert_eq!(book.heaps(), 1, "the fill queue isn't past its last work yet");
        let c = book.take(2, || Ok::<_, ()>(9)).unwrap();
        assert_eq!(c[0].heap, 0, "an empty heap still here takes tiles again");
        book.give(&c, 13);
        book.sweep(13);
        assert_eq!(book.heaps(), 0);
    }

    #[test]
    fn a_failed_take_leaves_a_retiring_heap_retiring_after_the_same_work() {
        let mut book: Book<u32> = Book::default();
        let a = book.take(4, || Ok::<_, ()>(1)).unwrap();
        book.give(&a, 50);
        let r = book.take(HEAP_TILES + 1, || Err("refused"));
        assert_eq!(r, Err("refused"));
        book.sweep(49);
        assert_eq!(book.heaps(), 1, "the fill queue isn't past the heap's last work");
        book.sweep(50);
        assert_eq!(book.heaps(), 0);
    }

    #[test]
    fn nothing_is_taken_when_a_heap_cant_be_made() {
        let mut book: Book<u32> = Book::default();
        let mut tries = 0;
        let r = book.take(HEAP_TILES + 1, || {
            tries += 1;
            if tries == 1 { Ok(1) } else { Err("refused") }
        });
        assert_eq!(r, Err("refused"));
        book.sweep(0);
        assert_eq!(book.heaps(), 0, "the heap made for the first run went back");
    }

    #[test]
    fn bytes_are_covered_only_when_all_are_under_textures_used_later() {
        let mut c: Cover<u32> = Cover::default();
        c.insert(0x10000, 0x40000, 1, 1, 1);
        c.insert(0x10000, 0x10000, 2, 2, 2);
        c.insert(0x30000, 0x10000, 3, 3, 3);
        assert!(c.covered(0x10000, 0x40000, 1, 0x10000..0x20000));
        assert!(!c.covered(0x10000, 0x40000, 1, 0x10000..0x40000), "a gap at 0x20000");
        c.insert(0x18000, 0x20000, 4, 4, 4);
        assert!(c.covered(0x10000, 0x40000, 1, 0x10000..0x40000));
        assert!(!c.covered(0x10000, 0x40000, 1, 0x10000..0x50000));
        assert!(!c.covered(0x10000, 0x10000, 2, 0x10000..0x18000), "only texture 4, used later, is over half of it");
        assert!(!c.covered(0x30000, 0x10000, 3, 0x30000..0x40000), "texture 4 ends at 0x38000");
        assert!(!c.covered(0x90000, 0x10000, 9, 0x90000..0x91000), "a texture it doesn't hold");
    }

    #[test]
    fn a_texture_at_the_same_start_with_the_same_layout_doesnt_cover_it() {
        let mut c: Cover<u32> = Cover::default();
        c.insert(0, 0x20000, 1, 7, 1);
        c.insert(0, 0x20000, 2, 7, 2);
        assert!(!c.covered(0, 0x20000, 1, 0..0x20000), "the same bytes, laid out the same way");
        c.insert(0, 0x20000, 3, 8, 3);
        assert!(c.covered(0, 0x20000, 1, 0..0x20000), "another layout");
    }

    #[test]
    fn a_long_texture_far_below_is_found_over_its_whole_length() {
        let mut c: Cover<u32> = Cover::default();
        c.insert(0x100_0000, 0x1000, 1, 1, 1);
        c.insert(0, 0x1000_0000, 2, 2, 2);
        assert!(c.covered(0x100_0000, 0x1000, 1, 0x100_0000..0x100_1000));
    }

    #[test]
    fn a_texture_used_again_is_over_the_ones_that_covered_it() {
        let mut c: Cover<u32> = Cover::default();
        c.insert(0, 0x20000, 1, 1, 1);
        c.insert(0, 0x20000, 2, 2, 2);
        assert!(c.covered(0, 0x20000, 1, 0..0x20000));
        assert_eq!(c.touch(0, 0x20000, 2), None, "nothing used after the newest");
        assert_eq!(c.touch(0, 0x20000, 1), Some(1));
        assert!(!c.covered(0, 0x20000, 1, 0..0x20000));
        assert!(c.covered(0, 0x20000, 2, 0..0x20000));
        assert_eq!(c.touch(0, 0x20000, 7), None, "a texture it doesn't hold");
    }

    #[test]
    fn a_texture_taken_out_names_the_older_ones_it_was_over() {
        let mut c: Cover<u32> = Cover::default();
        c.insert(0, 0x40000, 1, 1, 1);
        c.insert(0x30000, 0x20000, 2, 2, 2);
        c.insert(0x10000, 0x30000, 3, 3, 3);
        c.insert(0x60000, 0x10000, 4, 4, 4);
        let mut under = c.remove(0x10000, 0x30000, 3);
        under.sort_by_key(|(v, _)| *v);
        assert_eq!(under, [(1, 0x10000..0x40000), (2, 0x30000..0x40000)], "not texture 4: past its end");
        assert_eq!(c.each().count(), 3);
        assert!(!c.covered(0, 0x40000, 1, 0x10000..0x30000));
        assert!(c.covered(0, 0x40000, 1, 0x30000..0x40000));
        assert_eq!(c.remove(0x10000, 0x30000, 3), [], "already out");
        let mut under = c.remove(0x30000, 0x20000, 2);
        under.sort_by_key(|(v, _)| *v);
        assert_eq!(under, [(1, 0x30000..0x40000)]);
    }

    #[test]
    fn tile_coordinates_run_row_by_row_then_slice_by_slice() {
        assert_eq!(coordinate(0, 4, 2), (0, 0, 0));
        assert_eq!(coordinate(5, 4, 2), (1, 1, 0));
        assert_eq!(coordinate(9, 4, 2), (1, 0, 1));
    }
}
