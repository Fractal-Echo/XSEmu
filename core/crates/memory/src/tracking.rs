//! Write tracking by reader (docs/core/ARCHITECTURE.md, sections 5.3 and 5.5). Title memory is
//! tracked in 64 KiB units. Each unit has 8 bytes of state: its coherency class and the id of its
//! reader set, the GPU mirrors made from it. Reader sets are interned and shared, so a buffer's
//! thousand units cost one set. At a title sync point the sender thread hands in the pages the OS
//! saw written since the last one, and gets back, for each mirror, the unit ranges it must update.
//! Units nobody reads produce nothing.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

/// The console's small page, the unit of tracking.
pub const UNIT: u64 = 64 * 1024;

/// A GPU mirror made from title memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReaderId(pub u32);

/// Coherency, from the protection the title gave the memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Class {
    /// CPU cached, not graphics memory.
    #[default]
    Cached,
    /// CPU writes go straight out; the GPU reads without flushes.
    WriteCombined,
    /// CPU cached and coherent with the GPU.
    Coherent,
    /// CPU cached, not coherent: the title flushes around GPU use.
    CachedNonCoherent,
    /// Command buffers and fence writeback: read by the Core, never by the GPU.
    GpuUncached,
}

impl Class {
    fn from_u8(v: u8) -> Class {
        match v {
            1 => Class::WriteCombined,
            2 => Class::Coherent,
            3 => Class::CachedNonCoherent,
            4 => Class::GpuUncached,
            _ => Class::Cached,
        }
    }
}

/// One unit's state: the reader set's id in the low 32 bits, the class above it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Unit(u64);

impl Unit {
    fn set(self) -> u32 {
        self.0 as u32
    }
    fn class(self) -> Class {
        Class::from_u8((self.0 >> 32) as u8)
    }
    fn with_set(self, set: u32) -> Unit {
        Unit((self.0 & !0xffff_ffff) | u64::from(set))
    }
    fn with_class(self, class: Class) -> Unit {
        Unit((self.0 & !(0xff << 32)) | (u64::from(class as u8) << 32))
    }
}

const EMPTY: u32 = 0;

/// Interned reader sets with reference counts. Set 0 is the empty set and is never freed.
#[derive(Debug)]
struct Sets {
    members: Vec<Box<[ReaderId]>>,
    refs: Vec<u64>,
    ids: HashMap<Box<[ReaderId]>, u32>,
    free: Vec<u32>,
}

impl Sets {
    fn new(units: u64) -> Sets {
        let empty: Box<[ReaderId]> = Box::new([]);
        Sets { members: vec![empty.clone()], refs: vec![units], ids: HashMap::from([(empty, EMPTY)]), free: Vec::new() }
    }

    fn intern(&mut self, members: Vec<ReaderId>) -> u32 {
        if let Some(&id) = self.ids.get(members.as_slice()) {
            return id;
        }
        let members: Box<[ReaderId]> = members.into();
        let id = match self.free.pop() {
            Some(id) => {
                self.members[id as usize] = members.clone();
                id
            }
            None => {
                self.members.push(members.clone());
                self.refs.push(0);
                (self.members.len() - 1) as u32
            }
        };
        self.ids.insert(members, id);
        id
    }

    fn retain(&mut self, id: u32) {
        self.refs[id as usize] += 1;
    }

    fn release(&mut self, id: u32) {
        let r = &mut self.refs[id as usize];
        *r -= 1;
        if *r == 0 && id != EMPTY {
            let members = std::mem::take(&mut self.members[id as usize]);
            self.ids.remove(&members);
            self.free.push(id);
        }
    }

    fn live(&self) -> usize {
        self.members.len() - self.free.len()
    }
}

/// The tracking state of one reservation of title memory.
#[derive(Debug)]
pub struct Tracker {
    base: u64,
    units: Vec<Unit>,
    sets: Sets,
}

/// What a sync point owes the mirrors: for each reader, the address ranges of the written units it
/// reads, merged into runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Updates {
    pub ranges: BTreeMap<ReaderId, Vec<Range<u64>>>,
    /// Written units no mirror reads.
    pub unread_units: u64,
}

impl Updates {
    /// Bytes the copy engine moves for these updates.
    pub fn bytes(&self) -> u64 {
        self.ranges.values().flatten().map(|r| r.end - r.start).sum()
    }
}

impl Tracker {
    /// Tracks `len` bytes at `base`, both multiples of [`UNIT`].
    pub fn new(base: u64, len: u64) -> Tracker {
        assert!(base.is_multiple_of(UNIT) && len.is_multiple_of(UNIT), "tracked ranges are whole units");
        let count = len / UNIT;
        Tracker { base, units: vec![Unit::default(); count as usize], sets: Sets::new(count) }
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn len(&self) -> u64 {
        self.units.len() as u64 * UNIT
    }

    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// The units covering `range`, clipped to the tracked range.
    fn unit_span(&self, range: Range<u64>) -> Range<usize> {
        let end = self.base + self.len();
        let (start, stop) = (range.start.clamp(self.base, end), range.end.clamp(self.base, end));
        if start >= stop {
            return 0..0;
        }
        ((start - self.base) / UNIT) as usize..(stop - self.base).div_ceil(UNIT) as usize
    }

    fn unit_of(&self, addr: u64) -> Option<usize> {
        let i = addr.checked_sub(self.base)? / UNIT;
        (i < self.units.len() as u64).then_some(i as usize)
    }

    pub fn set_class(&mut self, range: Range<u64>, class: Class) {
        for i in self.unit_span(range) {
            self.units[i] = self.units[i].with_class(class);
        }
    }

    pub fn class(&self, addr: u64) -> Option<Class> {
        self.unit_of(addr).map(|i| self.units[i].class())
    }

    pub fn readers(&self, addr: u64) -> &[ReaderId] {
        self.unit_of(addr).map_or(&[], |i| &self.sets.members[self.units[i].set() as usize])
    }

    /// Distinct reader sets in use, the empty one included.
    pub fn live_sets(&self) -> usize {
        self.sets.live()
    }

    /// Changes every unit's set over `range` by `change`, interning each distinct result once per run
    /// of equal sets.
    fn update(&mut self, range: Range<u64>, change: impl Fn(&[ReaderId]) -> Vec<ReaderId>) {
        let mut last: Option<(u32, u32)> = None;
        for i in self.unit_span(range) {
            let old = self.units[i].set();
            let new = match last {
                Some((from, to)) if from == old => to,
                _ => {
                    let to = self.sets.intern(change(&self.sets.members[old as usize]));
                    last = Some((old, to));
                    to
                }
            };
            if new != old {
                self.sets.retain(new);
                self.sets.release(old);
                self.units[i] = self.units[i].with_set(new);
            }
        }
    }

    /// Records that mirror `reader` was made from the units covering `range`.
    pub fn add_reader(&mut self, reader: ReaderId, range: Range<u64>) {
        self.update(range, |old| {
            let mut s = old.to_vec();
            if let Err(at) = s.binary_search(&reader) {
                s.insert(at, reader);
            }
            s
        });
    }

    /// Forgets mirror `reader` over `range` (all of it when the mirror goes away).
    pub fn remove_reader(&mut self, reader: ReaderId, range: Range<u64>) {
        self.update(range, |old| old.iter().copied().filter(|&r| r != reader).collect());
    }

    /// The updates owed for the pages the OS saw written (addresses of any granularity inside the
    /// tracked range; others are ignored).
    pub fn written(&self, pages: impl IntoIterator<Item = u64>) -> Updates {
        let mut units: Vec<usize> = pages.into_iter().filter_map(|a| self.unit_of(a)).collect();
        units.sort_unstable();
        units.dedup();
        let mut out = Updates::default();
        for i in units {
            let set = &self.sets.members[self.units[i].set() as usize];
            if set.is_empty() {
                out.unread_units += 1;
                continue;
            }
            let start = self.base + i as u64 * UNIT;
            for &r in set.iter() {
                let runs = out.ranges.entry(r).or_default();
                match runs.last_mut() {
                    Some(last) if last.end == start => last.end += UNIT,
                    _ => runs.push(start..start + UNIT),
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    const BASE: u64 = 0x2_0000_0000;
    const A: ReaderId = ReaderId(1);
    const B: ReaderId = ReaderId(2);

    fn at(unit: u64) -> u64 {
        BASE + unit * UNIT
    }

    #[test]
    fn unit_state_is_eight_bytes() {
        assert_eq!(size_of::<Unit>(), 8);
        let t = Tracker::new(BASE, 8 << 30);
        assert_eq!(t.units.len() * size_of::<Unit>(), 1 << 20, "8 GB of title memory costs 1 MB of tracking");
    }

    #[test]
    fn a_sequential_write_over_a_mirrored_buffer_is_one_run() {
        let mut t = Tracker::new(BASE, 64 * UNIT);
        t.add_reader(A, at(4)..at(12));
        let pages = (at(2)..at(20)).step_by(0x1000);
        let u = t.written(pages);
        assert_eq!(u.ranges[&A], vec![at(4)..at(12)]);
        assert_eq!(u.unread_units, 10);
        assert_eq!(u.bytes(), 8 * UNIT);
    }

    #[test]
    fn scattered_writes_reach_only_the_mirrors_that_read_them() {
        let mut t = Tracker::new(BASE, 64 * UNIT);
        t.add_reader(A, at(0)..at(8));
        t.add_reader(B, at(6)..at(16));
        let u = t.written([at(1) + 5, at(2), at(7) + 0xfff, at(15), at(40)]);
        assert_eq!(u.ranges[&A], vec![at(1)..at(3), at(7)..at(8)]);
        assert_eq!(u.ranges[&B], vec![at(7)..at(8), at(15)..at(16)]);
        assert_eq!(u.unread_units, 1);
    }

    #[test]
    fn a_partial_unit_counts_as_read_and_ranges_clip_to_the_reservation() {
        let mut t = Tracker::new(BASE, 4 * UNIT);
        t.add_reader(A, at(1) + 10..at(1) + 20);
        t.add_reader(B, BASE - UNIT..BASE + 1);
        assert_eq!(t.readers(at(1)), [A]);
        assert_eq!(t.readers(BASE), [B]);
        assert_eq!(t.readers(at(9)), []);
        assert!(t.written([BASE - 1, at(4)]).ranges.is_empty());
    }

    #[test]
    fn removed_mirrors_stop_getting_updates_and_their_sets_are_freed() {
        let mut t = Tracker::new(BASE, 1024 * UNIT);
        for k in 0..100 {
            t.add_reader(ReaderId(k), at(u64::from(k))..at(u64::from(k) + 50));
        }
        assert!(t.live_sets() > 100);
        for k in 0..100 {
            t.remove_reader(ReaderId(k), BASE..BASE + t.len());
        }
        assert_eq!(t.live_sets(), 1, "only the empty set is left");
        assert!(t.written((0..1024).map(at)).ranges.is_empty());
    }

    #[test]
    fn classes_are_kept_per_unit_beside_the_readers() {
        let mut t = Tracker::new(BASE, 8 * UNIT);
        t.set_class(at(2)..at(4), Class::WriteCombined);
        t.add_reader(A, at(0)..at(8));
        t.set_class(at(3)..at(3) + 1, Class::GpuUncached);
        assert_eq!(t.class(at(1)), Some(Class::Cached));
        assert_eq!(t.class(at(2)), Some(Class::WriteCombined));
        assert_eq!(t.class(at(3)), Some(Class::GpuUncached));
        assert_eq!(t.readers(at(3)), [A], "setting a class keeps the readers");
        assert_eq!(t.class(at(8)), None);
    }

    /// A small deterministic generator, so the random pattern test needs no dependency.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self, below: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % below
        }
    }

    #[test]
    fn random_patterns_match_a_naive_model() {
        const UNITS: u64 = 256;
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut t = Tracker::new(BASE, UNITS * UNIT);
        let mut model: Vec<BTreeSet<ReaderId>> = vec![BTreeSet::new(); UNITS as usize];
        for _ in 0..2000 {
            let start = rng.next(UNITS * UNIT);
            let range = BASE + start..BASE + (start + rng.next(32 * UNIT) + 1).min(UNITS * UNIT);
            let reader = ReaderId(rng.next(12) as u32);
            let units = ((range.start - BASE) / UNIT)..(range.end - BASE).div_ceil(UNIT);
            match rng.next(3) {
                0 => {
                    t.add_reader(reader, range.clone());
                    units.for_each(|u| _ = model[u as usize].insert(reader));
                }
                1 => {
                    t.remove_reader(reader, range.clone());
                    units.for_each(|u| _ = model[u as usize].remove(&reader));
                }
                _ => {
                    let pages: Vec<u64> = (0..rng.next(64)).map(|_| BASE + rng.next(UNITS * UNIT)).collect();
                    let got = t.written(pages.iter().copied());
                    let mut want: BTreeMap<ReaderId, BTreeSet<u64>> = BTreeMap::new();
                    let mut unread = BTreeSet::new();
                    for p in &pages {
                        let u = (p - BASE) / UNIT;
                        if model[u as usize].is_empty() {
                            unread.insert(u);
                        }
                        for r in &model[u as usize] {
                            want.entry(*r).or_default().insert(u);
                        }
                    }
                    let got_units: BTreeMap<ReaderId, BTreeSet<u64>> = got
                        .ranges
                        .iter()
                        .map(|(r, runs)| (*r, runs.iter().flat_map(|x| ((x.start - BASE) / UNIT)..((x.end - BASE) / UNIT)).collect()))
                        .collect();
                    assert_eq!(got_units, want);
                    assert_eq!(got.unread_units, unread.len() as u64);
                    for runs in got.ranges.values() {
                        assert!(runs.windows(2).all(|w| w[0].end < w[1].start), "runs are merged and ordered");
                    }
                }
            }
            for u in 0..UNITS {
                assert_eq!(t.readers(at(u)), model[u as usize].iter().copied().collect::<Vec<_>>().as_slice());
            }
        }
        let distinct: BTreeSet<_> = model.iter().collect();
        assert_eq!(t.live_sets(), distinct.len() + usize::from(!distinct.iter().any(|s| s.is_empty())));
    }
}
