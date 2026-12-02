//! The host side of the binding contract (`xsemu_shader::binding`), as logic with no D3D12 in it:
//! where each shader-visible console heap sits in the one large host heap, how a descriptor-table
//! address resolves to a host index, and the two-level directory that maps title GPU addresses to
//! the raw views covering them. The Windows side (`heaps.rs`) owns the host objects these index.

use std::collections::BTreeMap;

/// A descriptor-table entry no registered heap covers: the shader reads through memory instead.
pub const UNRESOLVED: u32 = u32::MAX;
/// A directory view index for none.
pub const NONE: u32 = u32::MAX;

pub const PAGE_SHIFT: u32 = 16;
pub const TOP_SHIFT: u32 = 32;
/// One top entry per 4 GiB of a 47-bit address space.
pub const TOP_ENTRIES: usize = 1 << 15;
/// One block holds the pages of one 4 GiB region.
pub const BLOCK_PAGES: usize = 1 << (TOP_SHIFT - PAGE_SHIFT);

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

/// One directory page, as the shader reads it (`uint4`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub srv: u32,
    pub uav: u32,
    pub offset: u32,
    pub reserved: u32,
}

impl Entry {
    pub const UNMAPPED: Entry = Entry { srv: NONE, uav: NONE, offset: 0, reserved: 0 };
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
}

impl Directory {
    pub fn new(capacity: usize) -> Directory {
        Directory { top: vec![NONE; TOP_ENTRIES], blocks: Vec::new(), mapped: Vec::new(), spare: Vec::new(), capacity, top_dirty: false }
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
        for i in 0..pages {
            let (top, page) = split(address + (i << PAGE_SHIFT));
            let Some(b) = self.block_for(top) else { return false };
            let e = &mut self.blocks[b][page];
            if e.srv == NONE {
                self.mapped[b] += 1;
            }
            *e = Entry { srv, uav, offset: first_offset + ((i as u32) << PAGE_SHIFT), reserved: 0 };
        }
        true
    }

    /// Unmaps the pages of `[address, address + bytes)`, returning where their entries sit in the
    /// flat array of blocks, so the GPU's copy can be cleared even when a block goes back.
    pub fn unmap(&mut self, address: u64, bytes: u64) -> Vec<usize> {
        let mut cleared = Vec::new();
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
                cleared.push(b * BLOCK_PAGES + page);
                self.mapped[b] -= 1;
                if self.mapped[b] == 0 {
                    self.top[top] = NONE;
                    self.spare.push(b);
                    self.top_dirty = true;
                }
            }
        }
        cleared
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn the_directory_maps_pages_across_4_gib_regions_and_frees_empty_blocks() {
        let mut d = Directory::new(4);
        let start = 0x1_ffff_0000;
        assert!(d.map(start, 0x2_0000, 9, 10, 0x1_0000));
        assert_eq!(d.lookup(start), Entry { srv: 9, uav: 10, offset: 0x1_0000, reserved: 0 });
        assert_eq!(d.lookup(start + 0x1_0000 + 0x123).offset, 0x2_0000, "the next page, in the next 4 GiB region");
        assert_ne!(d.top[1], d.top[2]);
        assert_eq!(d.lookup(start + 0x2_0000), Entry::UNMAPPED);
        assert!(d.take_top_dirty());
        assert!(!d.take_top_dirty());
        assert_eq!(d.slot(start + 0x1_0000), Some(d.top[2] as usize * BLOCK_PAGES));
        let first = d.slot(start).unwrap();
        assert_eq!(d.unmap(start, 0x1_0000), vec![first], "the cleared slot, though its block went back");
        assert_eq!(d.top[1], NONE, "its only page went");
        assert_eq!(d.lookup(start), Entry::UNMAPPED);
        assert!(d.map(0x7_0000_0000, 0x1_0000, 1, NONE, 0), "the freed block is reused");
        assert_eq!(d.blocks.len(), 2);
    }

    #[test]
    fn a_full_directory_says_so() {
        let mut d = Directory::new(1);
        assert!(d.map(0, 0x1_0000, 1, NONE, 0));
        assert!(!d.map(1 << 32, 0x1_0000, 1, NONE, 0));
        assert_eq!(d.lookup(1 << 32), Entry::UNMAPPED);
    }
}
