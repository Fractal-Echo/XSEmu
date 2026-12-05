//! The host side of the binding contract (`xsemu_shader::binding`), as logic with no D3D12 in it:
//! where each shader-visible console heap sits in the one large host heap, how a descriptor-table
//! address resolves to a host index, and the two-level directory that maps title GPU addresses to
//! the raw views covering them. The Windows side (`heaps.rs`) owns the host objects these index.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;

use super::rootsig::TableSpan;

pub use xsemu_shader::binding::UNRESOLVED;
pub use xsemu_shader::binding::directory::{Entry, NONE, PAGE_SHIFT, TOP_SHIFT};

/// The contract's top-level entries and pages per block, as indices.
pub const TOP_ENTRIES: usize = xsemu_shader::binding::directory::TOP_ENTRIES as usize;
pub const BLOCK_PAGES: usize = xsemu_shader::binding::directory::BLOCK_PAGES as usize;

/// First-fit ranges of a fixed-size index space (the host heap, the sampler remap).
#[derive(Debug)]
pub struct Ranges {
    /// Free spans by start: start -> length.
    free: BTreeMap<u32, u32>,
}

impl Ranges {
    pub fn new(capacity: u32) -> Ranges {
        Ranges { free: BTreeMap::from([(0, capacity)]) }
    }

    pub fn alloc(&mut self, len: u32) -> Option<u32> {
        let (&start, &have) = self.free.iter().find(|(_, l)| **l >= len)?;
        self.free.remove(&start);
        if have > len {
            self.free.insert(start + len, have - len);
        }
        Some(start)
    }

    pub fn free(&mut self, start: u32, len: u32) {
        let (mut start, mut len) = (start, len);
        if let Some((&s, &l)) = self.free.range(..start).next_back()
            && s + l == start
        {
            self.free.remove(&s);
            start = s;
            len += l;
        }
        if let Some(&l) = self.free.get(&(start + len)) {
            self.free.remove(&(start + len));
            len += l;
        }
        self.free.insert(start, len);
    }
}

/// A console heap's place among the host indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Table {
    pub bytes: u64,
    pub stride: u32,
    pub base: u32,
}

/// The registered shader-visible console heaps, by the address of their first descriptor.
#[derive(Debug, Default)]
pub struct Tables(BTreeMap<u64, Table>);

impl Tables {
    pub fn insert(&mut self, start: u64, table: Table) {
        self.0.insert(start, table);
    }

    pub fn remove(&mut self, start: u64) -> Option<Table> {
        self.0.remove(&start)
    }

    /// Whether one heap holds all `len` bytes from `address`.
    pub fn holds(&self, address: u64, len: u64) -> bool {
        let Some((&start, t)) = self.0.range(..=address).next_back() else { return false };
        address.checked_add(len).is_some_and(|end| end <= start + t.bytes)
    }

    /// The host index of the descriptor at `address`: its heap's base plus its slot, or
    /// [`UNRESOLVED`] when no heap holds it or it isn't on a descriptor boundary.
    pub fn resolve(&self, address: u64) -> u32 {
        let Some((&start, t)) = self.0.range(..=address).next_back() else { return UNRESOLVED };
        let into = address - start;
        if into >= t.bytes || !into.is_multiple_of(u64::from(t.stride)) {
            return UNRESOLVED;
        }
        t.base + (into / u64::from(t.stride)) as u32
    }
}

/// The descriptors a loose table (one a title wrote outside the shader-visible heaps) of an unbounded range is taken
/// to hold: of resources, and of samplers, whose host pool every heap and static sampler shares.
pub const UNBOUNDED_RESOURCES: u32 = 256;
pub const UNBOUNDED_SAMPLERS: u32 = 32;
/// The most descriptors a loose table is mirrored with, whatever its root signature says.
pub const MOST_LOOSE: u32 = 4096;

/// How many descriptors of a loose table `span` describes are mirrored.
pub fn loose_length(span: TableSpan) -> u32 {
    let unbounded = if span.sampler { UNBOUNDED_SAMPLERS } else { UNBOUNDED_RESOURCES };
    span.descriptors.unwrap_or(unbounded).min(MOST_LOOSE)
}

/// The most of `count` descriptors `readable` says are readable from a table's start, which holds for a prefix.
pub fn readable_prefix(count: u32, readable: impl Fn(u32) -> bool) -> u32 {
    if readable(count) {
        return count;
    }
    let (mut good, mut bad) = (0, count);
    while bad - good > 1 {
        let mid = good + (bad - good) / 2;
        if readable(mid) { good = mid } else { bad = mid }
    }
    good
}

/// The most pages after one that its [`Entry::run`] counts: the run of a page further into a longer run stays at this,
/// so a change walks back over at most this many pages.
pub const RUN_CAP: u32 = 256;

/// Whether page entry `next` continues `e`, the page before it: the same views, its bytes right after.
fn continues(e: Entry, next: Entry) -> bool {
    e.srv != NONE && next.srv == e.srv && next.uav == e.uav && Some(next.offset) == e.offset.checked_add(1 << PAGE_SHIFT)
}

/// The top index and the page in its block of a title GPU address.
pub fn split(address: u64) -> (usize, usize) {
    ((address >> TOP_SHIFT) as usize, ((address >> PAGE_SHIFT) as usize) & (BLOCK_PAGES - 1))
}

/// The directory as the host keeps it: the top level and the blocks in use, each block's pages
/// counted so an empty block goes back. The Windows side copies what changed to the GPU.
#[derive(Debug)]
pub struct Directory {
    pub top: Vec<u32>,
    pub blocks: Vec<Vec<Entry>>,
    mapped: Vec<u32>,
    spare: Vec<usize>,
    capacity: usize,
    /// Whether the top level changed since the last [`Directory::take_top_dirty`].
    top_dirty: bool,
    /// Where the entries changed since the last [`Directory::take_dirty`] sit in the flat array of blocks.
    dirty: Vec<usize>,
}

impl Directory {
    pub fn new(capacity: usize) -> Directory {
        Directory {
            top: vec![NONE; TOP_ENTRIES],
            blocks: Vec::new(),
            mapped: Vec::new(),
            spare: Vec::new(),
            capacity,
            top_dirty: false,
            dirty: Vec::new(),
        }
    }

    fn block_for(&mut self, top: usize) -> Option<usize> {
        if self.top[top] != NONE {
            return Some(self.top[top] as usize);
        }
        let b = match self.spare.pop() {
            Some(b) => b,
            None if self.blocks.len() < self.capacity => {
                self.blocks.push(vec![Entry::UNMAPPED; BLOCK_PAGES]);
                self.mapped.push(0);
                self.blocks.len() - 1
            }
            None => return None,
        };
        self.top[top] = b as u32;
        self.top_dirty = true;
        Some(b)
    }

    /// Maps the pages of `[address, address + bytes)` to views where page `p` starts at
    /// `first_offset + (p - first page) * 64 KiB`. `address` is on a page. False when the
    /// directory is out of blocks; the pages mapped so far stay.
    pub fn map(&mut self, address: u64, bytes: u64, srv: u32, uav: u32, first_offset: u32) -> bool {
        let pages = bytes.div_ceil(1 << PAGE_SHIFT);
        let mut done = 0;
        for i in 0..pages {
            let (top, page) = split(address + (i << PAGE_SHIFT));
            let Some(b) = self.block_for(top) else { break };
            let e = &mut self.blocks[b][page];
            if e.srv == NONE {
                self.mapped[b] += 1;
            }
            *e = Entry { srv, uav, offset: first_offset + ((i as u32) << PAGE_SHIFT), run: 0 };
            self.dirty.push(b * BLOCK_PAGES + page);
            done += 1;
        }
        self.fix_runs(address, done);
        done == pages
    }

    /// Unmaps the pages of `[address, address + bytes)`.
    pub fn unmap(&mut self, address: u64, bytes: u64) {
        let pages = bytes.div_ceil(1 << PAGE_SHIFT);
        for i in 0..pages {
            let (top, page) = split(address + (i << PAGE_SHIFT));
            let b = self.top[top];
            if b == NONE {
                continue;
            }
            let b = b as usize;
            if self.blocks[b][page].srv != NONE {
                self.blocks[b][page] = Entry::UNMAPPED;
                self.dirty.push(b * BLOCK_PAGES + page);
                self.mapped[b] -= 1;
                if self.mapped[b] == 0 {
                    self.top[top] = NONE;
                    self.spare.push(b);
                    self.top_dirty = true;
                }
            }
        }
        self.fix_runs(address, pages);
    }

    /// Brings [`Entry::run`] up to date after the `pages` pages from `address` changed: theirs, back to front, and
    /// those of the pages before them whose run reached them or now does. A run never counts more than [`RUN_CAP`]
    /// pages, so that walk stops within [`RUN_CAP`] pages: placing or releasing pages one call at a time costs each
    /// call its own pages and at most that many more. A run never leaves its block.
    fn fix_runs(&mut self, address: u64, pages: u64) {
        let end = address + (pages << PAGE_SHIFT);
        let mut at = end;
        while at > address {
            let (top, last) = split(at - 1);
            let block_start = (at - 1) & !((1 << TOP_SHIFT) - 1);
            let first = if block_start > address { 0 } else { split(address).1 };
            let b = self.top[top];
            if b != NONE {
                let b = b as usize;
                for page in (first..=last).rev() {
                    self.fix_run(b, page);
                }
                if block_start <= address {
                    for page in (0..first).rev() {
                        if !self.fix_run(b, page) {
                            break;
                        }
                    }
                }
            }
            at = block_start.max(address);
        }
    }

    /// Sets the run of page `page` of block `b` from the page after it; whether it changed.
    fn fix_run(&mut self, b: usize, page: usize) -> bool {
        let blk = &mut self.blocks[b];
        let e = blk[page];
        let run = match blk.get(page + 1) {
            Some(n) if continues(e, *n) => (n.run + 1).min(RUN_CAP),
            _ => 0,
        };
        if run == e.run {
            return false;
        }
        blk[page].run = run;
        self.dirty.push(b * BLOCK_PAGES + page);
        true
    }

    /// Where the entries changed since the last call sit in the flat array of blocks, each once, last first: the
    /// order to copy them to the GPU in, so a page's run never names a page not copied yet.
    pub fn take_dirty(&mut self) -> Vec<usize> {
        let mut dirty = std::mem::take(&mut self.dirty);
        dirty.sort_unstable_by(|a, b| b.cmp(a));
        dirty.dedup();
        dirty
    }

    /// The views of the one run of pages holding all of `[address, address + bytes)` (`bytes` at least 1), and what
    /// to add to an address in it, in wrapping 32-bit arithmetic, for its byte in them: `(srv, uav, delta)`. `None`
    /// when a page of the range is unmapped or the range spans more than one run.
    /// Runs stop at [`RUN_CAP`] pages, so the walk follows each run to its end and checks the page after it: one step
    /// for each [`RUN_CAP`] pages of the range.
    pub fn run_covering(&self, address: u64, bytes: u64) -> Option<(u32, u32, u32)> {
        let e = self.lookup(address);
        if e.srv == NONE {
            return None;
        }
        let last = (address + bytes.max(1) - 1) >> PAGE_SHIFT;
        let (mut page, mut at) = (address >> PAGE_SHIFT, e);
        while page + u64::from(at.run) < last {
            let end = page + u64::from(at.run);
            if (end + 1) >> (TOP_SHIFT - PAGE_SHIFT) != end >> (TOP_SHIFT - PAGE_SHIFT) {
                return None;
            }
            let (end_entry, next) = (self.lookup(end << PAGE_SHIFT), self.lookup((end + 1) << PAGE_SHIFT));
            if !continues(end_entry, next) {
                return None;
            }
            (page, at) = (end + 1, next);
        }
        Some((e.srv, e.uav, e.offset.wrapping_sub(address as u32 & !((1 << PAGE_SHIFT) - 1))))
    }

    /// The entry at `slot` of the flat array of blocks.
    pub fn entry(&self, slot: usize) -> Entry {
        self.blocks[slot / BLOCK_PAGES][slot % BLOCK_PAGES]
    }

    /// The page's entry, as a shader would find it.
    pub fn lookup(&self, address: u64) -> Entry {
        let (top, page) = split(address);
        match self.top.get(top) {
            Some(&b) if b != NONE => self.blocks[b as usize][page],
            _ => Entry::UNMAPPED,
        }
    }

    /// Where the page's entry sits in the flat array of blocks the GPU reads, if it is mapped.
    pub fn slot(&self, address: u64) -> Option<usize> {
        let (top, page) = split(address);
        let b = *self.top.get(top)?;
        (b != NONE).then(|| b as usize * BLOCK_PAGES + page)
    }

    /// Whether the top level changed since the last call.
    pub fn take_top_dirty(&mut self) -> bool {
        std::mem::take(&mut self.top_dirty)
    }
}

/// Title memory ranges packed page by page into one host buffer in address order: an address keeps
/// its offset in its page, and ranges that share a page share its host page. What the dispatch
/// runner maps through the directory.
#[derive(Debug, Default)]
pub struct Packed {
    /// Title page number -> its page in the host buffer.
    pages: BTreeMap<u64, u64>,
}

impl Packed {
    /// The pages `(address, bytes)` ranges touch; an error past the 47-bit address space or past
    /// the 4 GiB one raw view reaches.
    pub fn new(ranges: impl IntoIterator<Item = (u64, u64)>) -> Result<Packed, String> {
        let limit = (TOP_ENTRIES as u64) << TOP_SHIFT;
        let mut pages = BTreeMap::new();
        for (address, bytes) in ranges.into_iter().filter(|r| r.1 > 0) {
            let end = address.checked_add(bytes).filter(|&end| end <= limit);
            let end = end.ok_or_else(|| format!("title memory at {address:#x} (+{bytes:#x}) passes the 47-bit address space"))?;
            pages.extend((address >> PAGE_SHIFT..=(end - 1) >> PAGE_SHIFT).map(|p| (p, 0)));
        }
        if pages.len() as u64 > 1 << (32 - PAGE_SHIFT) {
            return Err(format!("title memory touches {} pages, more than the 4 GiB one view reaches", pages.len()));
        }
        for (i, host) in pages.values_mut().enumerate() {
            *host = i as u64;
        }
        Ok(Packed { pages })
    }

    /// The host buffer's size.
    pub fn bytes(&self) -> u64 {
        (self.pages.len() as u64) << PAGE_SHIFT
    }

    /// `[address, address + bytes)` cut at its pages: (host offset, offset in the range, length).
    /// Empty unless every page was packed.
    pub fn pieces(&self, address: u64, bytes: u64) -> Vec<(u64, u64, u64)> {
        let mut out = Vec::new();
        let mut at = address;
        while at < address + bytes {
            let Some(host) = self.pages.get(&(at >> PAGE_SHIFT)) else { return Vec::new() };
            let in_page = at & ((1 << PAGE_SHIFT) - 1);
            let len = ((1 << PAGE_SHIFT) - in_page).min(address + bytes - at);
            out.push(((host << PAGE_SHIFT) + in_page, at - address, len));
            at += len;
        }
        out
    }

    /// A directory with every packed page mapped to the views `srv` and `uav` of the host buffer,
    /// and a block for each 4 GiB region the pages touch.
    pub fn directory(&self, srv: u32, uav: u32) -> Directory {
        let regions: BTreeSet<u64> = self.pages.keys().map(|p| p >> (TOP_SHIFT - PAGE_SHIFT)).collect();
        let mut d = Directory::new(regions.len());
        for (&page, &host) in &self.pages {
            let mapped = d.map(page << PAGE_SHIFT, 1 << PAGE_SHIFT, srv, uav, (host << PAGE_SHIFT) as u32);
            assert!(mapped, "a block for every region");
        }
        d
    }
}

/// The directory's pages holding any byte of `ranges` (in order), as page-aligned ranges, touching ones merged: the
/// pages of title memory the GPU may reach (`xsemu_memory::gpu_visible`), a page going in whole when any of it does.
pub fn pages_holding(ranges: &[Range<u64>]) -> Vec<Range<u64>> {
    let page = 1u64 << PAGE_SHIFT;
    let mut out: Vec<Range<u64>> = Vec::new();
    for r in ranges.iter().filter(|r| r.start < r.end) {
        let (start, end) = (r.start & !(page - 1), r.end.next_multiple_of(page));
        match out.last_mut() {
            Some(last) if last.end >= start => last.end = last.end.max(end),
            _ => out.push(start..end),
        }
    }
    out
}

/// The parts of `a` outside `b`, both in order and disjoint.
fn minus(a: &[Range<u64>], b: &[Range<u64>]) -> Vec<Range<u64>> {
    let mut out = Vec::new();
    for r in a {
        let mut at = r.start;
        for c in b.iter().filter(|c| c.end > r.start && c.start < r.end) {
            if c.start > at {
                out.push(at..c.start);
            }
            at = at.max(c.end);
        }
        if at < r.end {
            out.push(at..r.end);
        }
    }
    out
}

/// What changes from the pages `old` to `new`, both in order and disjoint: the ranges now in, then those now out.
pub fn page_changes(old: &[Range<u64>], new: &[Range<u64>]) -> (Vec<Range<u64>>, Vec<Range<u64>>) {
    (minus(new, old), minus(old, new))
}

/// Live resources by title address, overlaps and all (titles alias placed resources): which
/// buffer holds an address, and which texture starts at one. The newest wins where several do.
/// Buffers are kept by length class, the class of lengths in `[2^k, 2^(k+1))`, so a lookup reads
/// only the buffers of each class starting close enough below the address to reach it, however
/// long the longest buffer is.
#[derive(Debug)]
pub struct AddressIndex<T: Copy> {
    /// Per length class: (start, serial) -> (end, the resource).
    buffers: [BTreeMap<(u64, u64), (u64, T)>; 64],
    /// The classes that hold a buffer, a bit each.
    classes: u64,
    /// (start, serial) -> the texture.
    textures: BTreeMap<(u64, u64), T>,
}

impl<T: Copy> Default for AddressIndex<T> {
    fn default() -> Self {
        AddressIndex { buffers: std::array::from_fn(|_| BTreeMap::new()), classes: 0, textures: BTreeMap::new() }
    }
}

impl<T: Copy> AddressIndex<T> {
    pub fn new() -> AddressIndex<T> {
        AddressIndex::default()
    }

    fn class(bytes: u64) -> usize {
        bytes.max(1).ilog2() as usize
    }

    pub fn insert(&mut self, start: u64, bytes: u64, serial: u64, buffer: bool, value: T) {
        let bytes = bytes.max(1);
        if buffer {
            let k = Self::class(bytes);
            self.buffers[k].insert((start, serial), (start.saturating_add(bytes), value));
            self.classes |= 1 << k;
        } else {
            self.textures.insert((start, serial), value);
        }
    }

    pub fn remove(&mut self, start: u64, serial: u64) {
        if self.textures.remove(&(start, serial)).is_some() {
            return;
        }
        let mut classes = self.classes;
        while classes != 0 {
            let k = classes.trailing_zeros() as usize;
            classes &= classes - 1;
            if self.buffers[k].remove(&(start, serial)).is_some() {
                if self.buffers[k].is_empty() {
                    self.classes &= !(1 << k);
                }
                return;
            }
        }
    }

    /// Each buffer reaching any of `[start, end)`: its start, serial and resource.
    fn reaching(&self, start: u64, end: u64) -> impl Iterator<Item = (u64, u64, T)> + '_ {
        let mut classes = self.classes;
        std::iter::from_fn(move || {
            (classes != 0).then(|| {
                let k = classes.trailing_zeros() as usize;
                classes &= classes - 1;
                k
            })
        })
        .flat_map(move |k| {
            let lowest = start.saturating_sub((2u64 << k.min(62)) - 1);
            self.buffers[k].range((lowest, 0)..(end, 0)).filter(move |(_, (e, _))| start < *e).map(|(&(s, serial), &(_, v))| (s, serial, v))
        })
    }

    /// The newest buffer holding `address`, or with `buffer` false the newest texture starting
    /// there, with its serial.
    pub fn find(&self, address: u64, buffer: bool) -> Option<(u64, T)> {
        if !buffer {
            return self.textures.range((address, 0)..=(address, u64::MAX)).next_back().map(|(&(_, serial), &v)| (serial, v));
        }
        self.reaching(address, address.saturating_add(1)).max_by_key(|&(_, serial, _)| serial).map(|(_, serial, v)| (serial, v))
    }

    /// The buffers holding any of `[start, end)`, with their serials, by start.
    pub fn buffers_over(&self, start: u64, end: u64) -> impl Iterator<Item = (u64, T)> + '_ {
        let mut over: Vec<(u64, u64, T)> = self.reaching(start, end).collect();
        over.sort_by_key(|&(s, serial, _)| (s, serial));
        over.into_iter().map(|(_, serial, v)| (serial, v))
    }
}

/// The host's sampler heap shared by the console's sampler slots: one host sampler per distinct S#
/// that some slot names, counted by the slots naming it. A slot that takes another S# lets go of its
/// old one, and a host sampler no slot names is reused once the heap has no unused entries left.
#[derive(Debug)]
pub struct SamplerPool {
    capacity: u32,
    by_bytes: HashMap<[u32; 4], u32>,
    /// Per host sampler: the S# it was made from and how many slots name it.
    entries: Vec<([u32; 4], u32)>,
    /// The host sampler each remap index names.
    slots: HashMap<u32, u32>,
    /// The host samplers [`SamplerPool::pin`] holds.
    pinned: std::collections::HashSet<u32>,
    full_said: bool,
}

/// Where a slot's S# went: its host sampler, and whether that sampler must be (re)made from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
    pub index: u32,
    pub make: bool,
}

impl SamplerPool {
    pub fn new(capacity: u32) -> SamplerPool {
        SamplerPool {
            capacity,
            by_bytes: HashMap::new(),
            entries: Vec::new(),
            slots: HashMap::new(),
            pinned: Default::default(),
            full_said: false,
        }
    }

    /// Points remap index `slot` at the host sampler for `words`. When every host sampler is
    /// named by some slot, the slot shares sampler 0 and the first time says so.
    pub fn assign(&mut self, slot: u32, words: [u32; 4]) -> Placed {
        self.release(slot);
        if let Some(&index) = self.by_bytes.get(&words) {
            self.entries[index as usize].1 += 1;
            self.slots.insert(slot, index);
            return Placed { index, make: false };
        }
        let index = if (self.entries.len() as u32) < self.capacity {
            self.entries.push((words, 0));
            self.entries.len() as u32 - 1
        } else if let Some(free) = self.entries.iter().position(|&(_, refs)| refs == 0) {
            self.evict(free);
            self.entries[free] = (words, 0);
            free as u32
        } else {
            if !self.full_said {
                self.full_said = true;
                eprintln!(
                    "xsemu-core: d3d12_xs: more than {} distinct samplers are in use at once; the rest read as the first",
                    self.capacity
                );
            }
            return Placed { index: 0, make: false };
        };
        self.by_bytes.insert(words, index);
        self.entries[index as usize].1 = 1;
        self.slots.insert(slot, index);
        Placed { index, make: true }
    }

    /// The host sampler for `words`, held for as long as the pool lives: a static sampler, which translated programs
    /// reach by its index. `None` when every host sampler is in use.
    pub fn pin(&mut self, words: [u32; 4]) -> Option<Placed> {
        if let Some(&index) = self.by_bytes.get(&words) {
            if self.pinned.insert(index) {
                self.entries[index as usize].1 += 1;
            }
            return Some(Placed { index, make: false });
        }
        let index = if (self.entries.len() as u32) < self.capacity {
            self.entries.push((words, 0));
            self.entries.len() as u32 - 1
        } else {
            let free = self.entries.iter().position(|&(_, refs)| refs == 0)?;
            self.evict(free);
            self.entries[free] = (words, 0);
            free as u32
        };
        self.by_bytes.insert(words, index);
        self.entries[index as usize].1 = 1;
        self.pinned.insert(index);
        Some(Placed { index, make: true })
    }

    /// The host sampler `index` pinned for `words` as [`SamplerPool::pin`] does, before anything else is placed: where
    /// an earlier run placed it, so its programs translate as they did then. `None` past the pool or where `index` is
    /// held already; a sampler already pinned elsewhere stays there.
    pub fn pin_at(&mut self, words: [u32; 4], index: u32) -> Option<Placed> {
        if self.by_bytes.contains_key(&words) {
            return self.pin(words);
        }
        if index >= self.capacity {
            return None;
        }
        while self.entries.len() <= index as usize {
            self.entries.push(([0; 4], 0));
        }
        if self.entries[index as usize].1 != 0 {
            return None;
        }
        self.evict(index as usize);
        self.entries[index as usize] = (words, 1);
        self.by_bytes.insert(words, index);
        self.pinned.insert(index);
        Some(Placed { index, make: true })
    }

    /// Forgets the S# host sampler `index` was made from, where it is still that S#'s; one [`SamplerPool::pin_at`] left
    /// unmade names none.
    fn evict(&mut self, index: usize) {
        let old = self.entries[index].0;
        if self.by_bytes.get(&old) == Some(&(index as u32)) {
            self.by_bytes.remove(&old);
        }
    }

    /// Lets go of whatever remap index `slot` names.
    pub fn release(&mut self, slot: u32) {
        if let Some(index) = self.slots.remove(&slot) {
            let refs = &mut self.entries[index as usize].1;
            *refs = refs.saturating_sub(1);
        }
    }

    /// How many slots name the host sampler made from `words`.
    pub fn refs(&self, words: &[u32; 4]) -> u32 {
        self.by_bytes.get(words).map_or(0, |&i| self.entries[i as usize].1)
    }
}

/// Which mirrored slots name which title addresses. A slot's host views are made from the resource
/// at the address its descriptor names, so a resource made or released over that address leaves
/// them stale even though the slot's bytes stay the same; such slots are mirrored again.
#[derive(Debug, Default)]
pub struct Dependents {
    /// (title address, slot address).
    by_target: BTreeSet<(u64, u64)>,
    /// Slot address -> the title address its descriptor names.
    target_of: BTreeMap<u64, u64>,
    stale: BTreeSet<u64>,
}

impl Dependents {
    /// The slot at `slot` now names `target`, or nothing.
    pub fn named(&mut self, slot: u64, target: Option<u64>) {
        if let Some(old) = self.target_of.remove(&slot) {
            self.by_target.remove(&(old, slot));
        }
        if let Some(t) = target {
            self.target_of.insert(slot, t);
            self.by_target.insert((t, slot));
        }
    }

    /// A resource was made or released over `bytes` from `start`: every slot naming an address
    /// there is stale.
    pub fn changed(&mut self, start: u64, bytes: u64) {
        let end = start.saturating_add(bytes.max(1));
        self.stale.extend(self.by_target.range((start, 0)..(end, 0)).map(|&(_, slot)| slot));
    }

    /// The slots of a heap that's gone.
    pub fn forget(&mut self, slots: Range<u64>) {
        let gone: Vec<_> = self.target_of.range(slots.clone()).map(|(&s, &t)| (t, s)).collect();
        for (t, s) in gone {
            self.target_of.remove(&s);
            self.by_target.remove(&(t, s));
        }
        let stale: Vec<_> = self.stale.range(slots).copied().collect();
        for s in stale {
            self.stale.remove(&s);
        }
    }

    #[cfg(test)]
    pub fn target_of(&self, slot: u64) -> Option<u64> {
        self.target_of.get(&slot).copied()
    }

    /// The stale slots, in address order, cleared.
    pub fn take_stale(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.stale).into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_memory_reaches_the_directory_by_whole_pages_and_changes_by_difference() {
        const P: u64 = 0x1_0000;
        assert_eq!(pages_holding(&[0x10..0x20, P + 0x100..2 * P + 1, 5 * P..6 * P]), [0..3 * P, 5 * P..6 * P], "any byte takes its page");
        assert_eq!(pages_holding(&[P..P, 2 * P..2 * P]), [], "an empty range holds no page");
        let old = [0..3 * P, 5 * P..6 * P];
        let new = [P..2 * P, 4 * P..7 * P];
        assert_eq!(page_changes(&old, &new), (vec![4 * P..5 * P, 6 * P..7 * P], vec![0..P, 2 * P..3 * P]));
        assert_eq!(page_changes(&old, &old), (vec![], vec![]), "nothing changes");
        assert_eq!(page_changes(&[], &new), (new.to_vec(), vec![]));
    }

    #[test]
    fn slots_naming_an_address_go_stale_when_a_resource_changes_there() {
        let mut d = Dependents::default();
        d.named(0x1000, Some(0x50_0000));
        d.named(0x1020, Some(0x50_0400));
        d.named(0x1040, Some(0x60_0000));
        d.named(0x1060, None);
        d.changed(0x50_0000, 0x1000);
        assert_eq!(d.take_stale(), [0x1000, 0x1020]);
        assert!(d.take_stale().is_empty(), "taken once");
        d.named(0x1020, Some(0x60_0000));
        d.changed(0x50_0000, 0x1000);
        assert_eq!(d.take_stale(), [0x1000], "a slot that names another address now");
        d.changed(0x60_0000, 1);
        d.forget(0x1000..0x1040);
        assert_eq!(d.take_stale(), [0x1040], "a gone heap's slots are forgotten");
        d.changed(0x50_0000, 0x1000);
        assert!(d.take_stale().is_empty());
    }

    #[test]
    fn ranges_reuse_and_merge_what_is_freed() {
        let mut r = Ranges::new(100);
        let (a, b, c) = (r.alloc(10).unwrap(), r.alloc(20).unwrap(), r.alloc(30).unwrap());
        assert_eq!((a, b, c), (0, 10, 30));
        assert_eq!(r.alloc(41), None);
        r.free(b, 20);
        assert_eq!(r.alloc(15), Some(10));
        r.free(10, 15);
        r.free(a, 10);
        r.free(c, 30);
        assert_eq!(r.alloc(100), Some(0), "everything merged back into one span");
    }

    #[test]
    fn a_table_address_resolves_to_its_heaps_base_plus_its_slot() {
        let mut t = Tables::default();
        t.insert(0x10_0000, Table { bytes: 32 * 8, stride: 32, base: 500 });
        t.insert(0x20_0000, Table { bytes: 16 * 4, stride: 16, base: 7 });
        assert_eq!(t.resolve(0x10_0000), 500);
        assert_eq!(t.resolve(0x10_0000 + 3 * 32), 503);
        assert_eq!(t.resolve(0x10_0000 + 8 * 32), UNRESOLVED, "past the heap");
        assert_eq!(t.resolve(0x10_0000 + 16), UNRESOLVED, "between descriptors");
        assert_eq!(t.resolve(0xf_ffff), UNRESOLVED, "before any heap");
        assert_eq!(t.resolve(0x20_0000 + 16 * 3), 10);
        assert_eq!(t.remove(0x10_0000).map(|t| t.base), Some(500));
        assert_eq!(t.resolve(0x10_0000), UNRESOLVED);
    }

    #[test]
    fn a_heap_holds_the_bytes_inside_it_and_none_across_its_end() {
        let mut t = Tables::default();
        t.insert(0x10_0000, Table { bytes: 32 * 8, stride: 32, base: 500 });
        assert!(t.holds(0x10_0000 + 12, 4));
        assert!(t.holds(0x10_0000 + 252, 4), "the heap's last dword");
        assert!(!t.holds(0x10_0000 + 254, 4), "across its end");
        assert!(!t.holds(0xf_fffe, 4), "before it");
        assert!(!t.holds(u64::MAX - 1, 4));
    }

    #[test]
    fn the_directory_maps_pages_across_4_gib_regions_and_frees_empty_blocks() {
        let mut d = Directory::new(4);
        let start = 0x1_ffff_0000;
        assert!(d.map(start, 0x2_0000, 9, 10, 0x1_0000));
        assert_eq!(d.lookup(start), Entry { srv: 9, uav: 10, offset: 0x1_0000, run: 0 });
        assert_eq!(d.lookup(start + 0x1_0000 + 0x123).offset, 0x2_0000, "the next page, in the next 4 GiB region");
        assert_ne!(d.top[1], d.top[2]);
        assert_eq!(d.lookup(start + 0x2_0000), Entry::UNMAPPED);
        assert!(d.take_top_dirty());
        assert!(!d.take_top_dirty());
        assert_eq!(d.slot(start + 0x1_0000), Some(d.top[2] as usize * BLOCK_PAGES));
        let first = d.slot(start).unwrap();
        d.take_dirty();
        d.unmap(start, 0x1_0000);
        assert_eq!(d.take_dirty(), vec![first], "the cleared slot, though its block went back");
        assert_eq!(d.top[1], NONE, "its only page went");
        assert_eq!(d.lookup(start), Entry::UNMAPPED);
        assert!(d.map(0x7_0000_0000, 0x1_0000, 1, NONE, 0), "the freed block is reused");
        assert_eq!(d.blocks.len(), 2);
    }

    #[test]
    fn a_pages_run_counts_the_pages_after_it_that_continue_it_and_is_cut_when_they_go() {
        const P: u64 = 1 << PAGE_SHIFT;
        let mut d = Directory::new(4);
        let run = |d: &mut Directory, page: u64| d.lookup(page * P).run;
        assert!(d.map(0, 4 * P, 1, 2, 0));
        assert_eq!((0..5).map(|p| run(&mut d, p)).collect::<Vec<_>>(), [3, 2, 1, 0, 0]);
        let dirty = d.take_dirty();
        assert_eq!(dirty, [3, 2, 1, 0], "each once, last first");
        assert!(d.map(4 * P, 2 * P, 1, 2, 4 * P as u32));
        assert_eq!((0..7).map(|p| run(&mut d, p)).collect::<Vec<_>>(), [5, 4, 3, 2, 1, 0, 0], "a map that continues the pages before");
        d.take_dirty();
        assert!(d.map(6 * P, P, 1, 2, 0));
        assert_eq!(run(&mut d, 5), 0, "the same views at an offset that doesn't follow");
        assert!(d.map(2 * P, P, 7, 8, 0));
        assert_eq!((0..7).map(|p| run(&mut d, p)).collect::<Vec<_>>(), [1, 0, 0, 2, 1, 0, 0], "other views cut the run");
        assert_eq!(d.take_dirty(), [6, 2, 1, 0], "only the entries that changed");
        d.unmap(4 * P, P);
        assert_eq!((0..5).map(|p| run(&mut d, p)).collect::<Vec<_>>(), [1, 0, 0, 0, 0], "an unmapped page cuts it");
        let top = 1u64 << TOP_SHIFT;
        assert!(d.map(top - P, 2 * P, 3, NONE, 0));
        assert_eq!((d.lookup(top - P).run, d.lookup(top).run), (0, 0), "a run never leaves its block");
    }

    #[test]
    fn a_range_in_one_run_is_found_with_the_delta_to_its_bytes() {
        const P: u64 = 1 << PAGE_SHIFT;
        let mut d = Directory::new(2);
        let base = 0x3_0000_0000;
        assert!(d.map(base, 3 * P, 5, 6, 0x2_0000));
        let (srv, uav, delta) = d.run_covering(base + 0x10, 2 * P).unwrap();
        assert_eq!((srv, uav), (5, 6));
        assert_eq!(((base + P + 8) as u32).wrapping_add(delta), 0x3_0008, "its byte in the views");
        assert_eq!(d.run_covering(base + 2 * P, P - 1), Some((5, 6, 0x2_0000u32.wrapping_sub(base as u32))), "the last page alone");
        assert_eq!(d.run_covering(base + P, 3 * P), None, "past the run");
        assert!(d.map(base + 3 * P, P, 7, NONE, 0));
        assert_eq!(d.run_covering(base + 2 * P, 2 * P), None, "across two runs");
        assert_eq!(d.run_covering(base - P, 1), None, "unmapped");
    }

    /// Mapping a run of pages in one call fixes each page's run once: the work grows with the pages, not their square.
    #[test]
    fn pages_mapped_in_one_call_fix_their_runs_once() {
        const P: u64 = 1 << PAGE_SHIFT;
        const PAGES: u64 = 4096;
        let mut d = Directory::new(2);
        let base = 0x3_0000_0000;
        assert!(d.map(base, PAGES * P, 5, 6, 0));
        assert!(d.dirty.len() as u64 <= 2 * PAGES, "{} entry writes for {PAGES} pages", d.dirty.len());
        assert_eq!(d.lookup(base).run, RUN_CAP, "a run counts at most RUN_CAP pages");
        assert_eq!(d.lookup(base + (PAGES - 3) * P).run, 2);
        assert_eq!(d.run_covering(base, PAGES * P).map(|(srv, ..)| srv), Some(5), "a range longer than a run's count");
    }

    /// Pages placed, read and released one call at a time cost each call its own pages and at most [`RUN_CAP`] more:
    /// the work grows with the pages, not their square, in whatever order.
    #[test]
    fn pages_placed_and_released_one_at_a_time_walk_at_most_the_cap() {
        const P: u64 = 1 << PAGE_SHIFT;
        const PAGES: u64 = 4096;
        let mut d = Directory::new(2);
        let base = 0x3_0000_0000;
        let bound = |calls: u64| calls * (u64::from(RUN_CAP) + 2);
        for i in 0..PAGES {
            assert!(d.map(base + i * P, P, 5, 6, (i * P) as u32));
            assert_eq!(d.run_covering(base, (i + 1) * P).map(|(srv, ..)| srv), Some(5), "the whole placed range is one run");
            assert_eq!(d.run_covering(base, (i + 2) * P), None, "and not past it");
        }
        assert!(d.take_dirty().len() as u64 <= PAGES, "the entries changed, each once");
        let before = d.dirty.len();
        for i in 0..PAGES {
            assert!(d.map(base + i * P, P, 5, 6, (i * P) as u32));
        }
        assert!((d.dirty.len() - before) as u64 <= bound(PAGES), "{} entry writes", d.dirty.len() - before);
        d.dirty.clear();
        for i in (PAGES / 2..PAGES).rev() {
            d.unmap(base + i * P, P);
        }
        assert!(d.dirty.len() as u64 <= bound(PAGES / 2), "{} entry writes releasing from the top", d.dirty.len());
        assert_eq!(d.lookup(base + (PAGES / 2 - 1) * P).run, 0);
        assert_eq!(d.lookup(base + (PAGES / 2 - 3) * P).run, 2, "unmapping from the top cuts the runs below");
        assert_eq!(d.run_covering(base, PAGES / 2 * P).map(|(srv, ..)| srv), Some(5));
        assert_eq!(d.run_covering(base, PAGES / 2 * P + 1), None);
        assert!(d.map(base + 10 * P, P, 7, 8, 0));
        assert_eq!((d.lookup(base).run, d.lookup(base + 9 * P).run), (9, 0), "a page mapped again cuts the runs before it");
        assert_eq!(d.run_covering(base, 11 * P), None);
        assert_eq!(d.run_covering(base + 11 * P, (PAGES / 2 - 11) * P).map(|(srv, ..)| srv), Some(5));
    }

    #[test]
    fn packed_ranges_share_pages_and_keep_their_offsets_across_4_gib() {
        let a = 0x1_ffff_fff0;
        let p = Packed::new([(a, 0x80), (a + 0x80, 0x80), (0x1000, 4), (0x5_0000, 0)]).unwrap();
        assert_eq!(p.bytes(), 3 << PAGE_SHIFT, "the page at 0, the last below 8 GiB and the first above; nothing for an empty range");
        assert_eq!(p.pieces(0x1000, 4), vec![(0x1000, 0, 4)]);
        assert_eq!(p.pieces(a, 0x80), vec![(0x1_fff0, 0, 0x10), (0x2_0000, 0x10, 0x70)]);
        assert_eq!(p.pieces(a + 0x80, 0x80), vec![(0x2_0070, 0, 0x80)], "the adjacent range on the same host page");
        assert!(p.pieces(0x5_0000, 4).is_empty());
        let d = p.directory(3, 4);
        assert_eq!(d.blocks.len(), 3, "a block per 4 GiB region touched");
        assert_eq!(d.lookup(a), Entry { srv: 3, uav: 4, offset: 0x1_0000, run: 0 });
        assert_eq!(d.lookup(a + 0x10).offset, 0x2_0000);
        assert_eq!(d.lookup(0x1234), Entry { srv: 3, uav: 4, offset: 0, run: 0 });
        assert_eq!(d.lookup(0x1_0000), Entry::UNMAPPED);
        assert!(Packed::new([(0x7fff_ffff_fff0, 0x10)]).is_ok());
        assert!(Packed::new([(0x7fff_ffff_fff0, 0x11)]).is_err());
        assert!(Packed::new([(0, (1 << 32) + 1)]).is_err());
    }

    #[test]
    fn a_full_directory_says_so() {
        let mut d = Directory::new(1);
        assert!(d.map(0, 0x1_0000, 1, NONE, 0));
        assert!(!d.map(1 << 32, 0x1_0000, 1, NONE, 0));
        assert_eq!(d.lookup(1 << 32), Entry::UNMAPPED);
    }

    #[test]
    fn samplers_are_shared_and_come_back_when_no_slot_names_them() {
        let mut p = SamplerPool::new(4);
        let s = |n: u32| [n, 0, 0, 0];
        assert_eq!(p.assign(10, s(1)), Placed { index: 0, make: true });
        assert_eq!(p.assign(11, s(1)), Placed { index: 0, make: false }, "the same S# shares its host sampler");
        assert_eq!(p.refs(&s(1)), 2);
        for n in 0..10_000 {
            let placed = p.assign(12, s(100 + n));
            assert!(placed.make && placed.index != 0, "one slot churning through samplers never runs out");
        }
        assert_eq!(p.refs(&s(1)), 2, "the shared one is never reused while named");
        p.release(10);
        p.release(11);
        for (slot, n) in [(20, 7), (21, 8), (22, 9)] {
            assert!(p.assign(slot, s(n)).make);
        }
        assert_eq!(p.assign(23, s(10)), Placed { index: 0, make: false }, "every host sampler named: the rest share the first");
    }

    #[test]
    fn pinned_samplers_are_shared_with_slots_and_never_come_back() {
        let mut p = SamplerPool::new(3);
        let s = |n: u32| [n, 0, 0, 0];
        assert_eq!(p.assign(10, s(1)), Placed { index: 0, make: true });
        assert_eq!(p.pin(s(1)), Some(Placed { index: 0, make: false }), "a slot's S# is pinned where it is");
        assert_eq!(p.pin(s(2)), Some(Placed { index: 1, make: true }));
        assert_eq!(p.pin(s(2)), Some(Placed { index: 1, make: false }));
        assert_eq!(p.refs(&s(2)), 1, "pinning again holds it once");
        p.release(10);
        for n in 0..100 {
            let placed = p.assign(11, s(100 + n));
            assert!(placed.make && placed.index == 2, "slots churn through the one sampler not pinned");
        }
        assert_eq!(p.pin(s(3)), None, "every host sampler held: no place for another");
        p.release(11);
        assert_eq!(p.pin(s(3)), Some(Placed { index: 2, make: true }));
    }

    #[test]
    fn samplers_pinned_where_a_run_placed_them_keep_their_places_and_leave_the_gaps_to_others() {
        let mut p = SamplerPool::new(6);
        let s = |n: u32| [n, 0, 0, 0];
        assert_eq!(p.pin_at(s(5), 3), Some(Placed { index: 3, make: true }));
        assert_eq!(p.pin_at(s(0), 1), Some(Placed { index: 1, make: true }), "an S# of zeros is no gap's");
        assert_eq!(p.pin_at(s(6), 3), None, "a place held already");
        assert_eq!(p.pin_at(s(5), 9), Some(Placed { index: 3, make: false }), "a sampler pinned already stays where it is");
        assert_eq!(p.pin_at(s(7), 6), None, "past the pool");
        assert_eq!(p.pin(s(5)), Some(Placed { index: 3, make: false }));
        assert_eq!(p.assign(10, s(8)), Placed { index: 4, make: true });
        assert_eq!(p.assign(11, s(9)), Placed { index: 5, make: true });
        assert_eq!(p.assign(12, s(10)), Placed { index: 0, make: true }, "the gaps are free");
        assert_eq!(p.assign(13, s(11)), Placed { index: 2, make: true });
        assert_eq!(p.refs(&s(0)), 1, "filling a gap never forgets a pinned S#");
        assert_eq!(p.pin(s(0)), Some(Placed { index: 1, make: false }));
    }

    #[test]
    fn an_address_finds_the_newest_buffer_that_covers_it_and_the_texture_at_its_start() {
        let mut a = AddressIndex::new();
        let base = 0x10_0000_0000u64;
        a.insert(base, 0x4_0000, 1, true, 'a');
        a.insert(base + 0x1_0000, 0x1_0000, 2, true, 'b');
        assert_eq!(a.find(base + 0x3_0000, true), Some((1, 'a')), "past the newer buffer, the older one still covers it");
        assert_eq!(a.find(base + 0x1_8000, true), Some((2, 'b')), "where both do, the newer");
        assert_eq!(a.find(base + 0x4_0000, true), None);
        a.insert(base, 0x1000, 3, true, 'c');
        assert_eq!(a.find(base, true), Some((3, 'c')), "an equal start doesn't replace the older one");
        a.remove(base, 3);
        assert_eq!(a.find(base, true), Some((1, 'a')));
        a.insert(base + 0x2_0000, 0x10, 4, false, 't');
        assert_eq!(a.find(base + 0x2_0000, false), Some((4, 't')));
        assert_eq!(a.find(base + 0x2_0000, true), Some((1, 'a')), "a buffer lookup skips the texture");
        assert_eq!(a.find(base + 0x1_0000, false), None, "a texture is found at its start only");
        let over = |s: u64, e: u64| a.buffers_over(s, e).map(|(serial, _)| serial).collect::<Vec<_>>();
        assert_eq!(over(base + 0x3_0000, base + 0x5_0000), [1], "the range's start inside an older buffer");
        assert_eq!(over(base + 0x1_0000, base + 0x1_0001), [1, 2]);
        assert!(over(base + 0x4_0000, base + 0x5_0000).is_empty(), "the texture and the bytes past every buffer");
        assert!(over(base - 0x1000, base).is_empty());
    }

    #[test]
    fn a_long_buffer_is_found_far_past_its_start_beside_many_short_ones() {
        let mut a = AddressIndex::new();
        let base = 0x20_0000_0000u64;
        a.insert(base, 4 << 30, 1, true, 'L');
        for i in 0..1000u64 {
            a.insert(base + i * 0x1_0000, 0x100, 10 + i, true, 's');
            a.insert(base + i * 0x1_0000 + 0x8000, 0x100, 5000 + i, false, 't');
        }
        assert_eq!(a.find(base + (3 << 30), true), Some((1, 'L')), "3 GiB in, only the long one");
        assert_eq!(a.find(base + 0x5_0010, true), Some((15, 's')), "a newer short one over it");
        assert_eq!(a.find(base + 0x5_0100, true), Some((1, 'L')), "just past the short one");
        assert_eq!(a.find(base + (4 << 30), true), None);
        assert_eq!(a.find(base + 0x5_8000, false), Some((5005, 't')));
        a.remove(base, 1);
        assert_eq!(a.find(base + (3 << 30), true), None, "gone with its removal");
        a.remove(base + 0x5_8000, 5005);
        assert_eq!(a.find(base + 0x5_8000, false), None);
        assert_eq!(a.buffers_over(base, base + 0x2_0001).map(|(serial, _)| serial).collect::<Vec<_>>(), [10, 11, 12]);
    }

    #[test]
    fn a_loose_table_is_its_span_unbounded_ones_a_kinds_default_and_none_past_the_most() {
        let span = |descriptors, sampler| TableSpan { descriptors, sampler };
        assert_eq!(loose_length(span(Some(11), false)), 11);
        assert_eq!(loose_length(span(None, false)), UNBOUNDED_RESOURCES);
        assert_eq!(loose_length(span(None, true)), UNBOUNDED_SAMPLERS);
        assert_eq!(loose_length(span(Some(u32::MAX), false)), MOST_LOOSE);
    }

    #[test]
    fn the_readable_prefix_is_the_longest_one() {
        for count in [0, 1, 2, 11, 256] {
            for readable in 0..=count + 1 {
                assert_eq!(readable_prefix(count, |n| n <= readable), count.min(readable), "{readable} of {count} readable");
            }
        }
    }
}
