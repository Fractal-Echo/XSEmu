//! Title memory backed by pagefile sections, as xmem maps it: each view maps a run of a section's
//! bytes at a title address, and views come and go piece by piece (a title splits a placeholder and
//! replaces each piece in turn, or maps physical pages in any order). The GPU opens a section once
//! as a host heap and places resources at their offset in it; xmem registers each view when it
//! maps it and removes it before unmapping it.

use std::collections::BTreeMap;
use std::sync::Mutex;

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

/// One pagefile section of title memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Section {
    /// xmem's id for the section, unique for the process's lifetime.
    pub id: u64,
    /// The section's `HANDLE`, valid while any view of it is registered.
    pub handle: isize,
    /// The section's size in bytes.
    pub size: u64,
}

/// A run of title addresses mapping a run of one section's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View {
    pub address: u64,
    pub len: u64,
    pub section: Section,
    /// The section offset of `address`.
    pub offset: u64,
}

/// Mapped views by start address: their end, section and the section offset of their start.
static VIEWS: Mutex<BTreeMap<u64, (u64, Section, u64)>> = Mutex::new(BTreeMap::new());

/// `[address, address + len)` now maps `section` from `offset` on. False, with nothing registered,
/// for a run past the section's end or over a registered view.
pub fn insert(address: u64, len: u64, section: Section, offset: u64) -> bool {
    let end = address.checked_add(len);
    let inside = offset.checked_add(len).is_some_and(|e| len != 0 && e <= section.size);
    let _scope = owner_scope(Owner::CoreHeap);
    let mut views = VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    let (Some(end), true) = (end, inside) else { return false };
    if views.range(..end).next_back().is_some_and(|(_, (e, _, _))| *e > address) {
        return false;
    }
    views.insert(address, (end, section, offset));
    true
}

/// The views inside `[address, address + len)` are going away. A view the range only overlaps
/// keeps its part outside the range.
pub fn remove(address: u64, len: u64) {
    let end = address.saturating_add(len);
    let _scope = owner_scope(Owner::CoreHeap);
    let mut views = VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    let hit: Vec<_> = views.range(..end).rev().map(|(&s, &v)| (s, v)).take_while(|(_, (e, _, _))| *e > address).collect();
    for (start, (stop, section, offset)) in hit {
        views.remove(&start);
        if start < address {
            views.insert(start, (address, section, offset));
        }
        if stop > end {
            views.insert(end, (stop, section, offset + (end - start)));
        }
    }
}

/// The views covering every byte of `[address, address + len)` in address order, each cut to the
/// range; `None` where a byte of it has no view.
pub fn views(address: u64, len: u64) -> Option<Vec<View>> {
    let end = address.checked_add(len.max(1))?;
    let all = VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    let (&first, _) = all.range(..=address).next_back().filter(|(_, (e, _, _))| *e > address)?;
    let mut out = Vec::new();
    let mut at = address;
    for (&start, &(stop, section, offset)) in all.range(first..end) {
        if start > at {
            return None;
        }
        let from = at.max(start);
        let to = stop.min(end);
        out.push(View { address: from, len: to - from, section, offset: offset + (from - start) });
        at = to;
    }
    (at >= end).then_some(out)
}

/// The parts of `[address, address + len)` views map, in address order, each cut to the range; none where no view is.
pub fn within(address: u64, len: u64) -> Vec<View> {
    let end = address.saturating_add(len);
    let all = VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    let first = all.range(..=address).next_back().filter(|(_, (e, _, _))| *e > address).map_or(address, |(&s, _)| s);
    all.range(first..end)
        .map(|(&start, &(stop, section, offset))| {
            let from = address.max(start);
            View { address: from, len: stop.min(end) - from, section, offset: offset + (from - start) }
        })
        .collect()
}

/// The one section under all of `[address, address + len)` and the section offset of `address`,
/// when the range is that section's bytes in order (offsets growing with the address).
pub fn backing(address: u64, len: u64) -> Option<(Section, u64)> {
    let runs = views(address, len)?;
    let first = runs[0];
    runs.iter()
        .all(|v| v.section.id == first.section.id && v.offset == first.offset + (v.address - address))
        .then_some((first.section, first.offset))
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: u64 = 1 << 20;

    fn section(id: u64) -> Section {
        Section { id, handle: id as isize, size: 256 * M }
    }

    #[test]
    fn the_views_within_a_range_are_cut_to_it_and_gaps_are_left_out() {
        let base = 0x7a00_0000_0000;
        assert!(insert(base, 2 * M, section(91), 0));
        assert!(insert(base + 4 * M, M, section(92), 8 * M));
        let got = within(base + M, 4 * M);
        assert_eq!(
            got,
            vec![
                View { address: base + M, len: M, section: section(91), offset: M },
                View { address: base + 4 * M, len: M, section: section(92), offset: 8 * M },
            ]
        );
        assert!(within(base + 2 * M, 2 * M).is_empty(), "nothing between them");
        remove(base, 8 * M);
        assert!(within(base, 8 * M).is_empty());
    }

    #[test]
    fn a_range_across_views_of_a_section_in_order_is_backed_by_it() {
        let base = 0x7_0000_0000;
        let s = section(1);
        for i in 0..4 {
            assert!(insert(base + i * 64 * M, 64 * M, s, i * 64 * M));
        }
        assert_eq!(backing(base + 32 * M, 160 * M), Some((s, 32 * M)), "three view boundaries");
        assert_eq!(backing(base + 255 * M, 2 * M), None, "past the last view");
        assert!(!insert(base + 64 * M, 64 * M, s, 0), "over a registered view");
        assert!(!insert(base + 512 * M, 64 * M, s, 250 * M), "past the section's end");

        remove(base + 64 * M, 64 * M);
        assert_eq!(backing(base + 32 * M, 160 * M), None, "a hole where a view was");
        assert_eq!(views(base + 32 * M, 160 * M), None);
        assert_eq!(backing(base, 64 * M), Some((s, 0)));
        assert_eq!(backing(base + 160 * M, 96 * M), Some((s, 160 * M)));
        remove(base, 256 * M);
        assert_eq!(views(base, 1), None);
    }

    #[test]
    fn runs_out_of_order_are_views_but_no_backing() {
        let base = 0x8_0000_0000;
        let s = section(2);
        assert!(insert(base, 16 * M, s, 100 * M));
        assert!(insert(base + 16 * M, 32 * M, s, 0));
        assert!(insert(base + 48 * M, 16 * M, s, 32 * M));
        assert_eq!(backing(base + 8 * M, 16 * M), None);
        assert_eq!(
            views(base + 8 * M, 48 * M),
            Some(vec![
                View { address: base + 8 * M, len: 8 * M, section: s, offset: 108 * M },
                View { address: base + 16 * M, len: 32 * M, section: s, offset: 0 },
                View { address: base + 48 * M, len: 8 * M, section: s, offset: 32 * M },
            ])
        );
        assert_eq!(backing(base + 16 * M, 48 * M), Some((s, 0)), "two runs that continue each other");
        remove(base + 20 * M, 4 * M);
        assert_eq!(backing(base + 24 * M, 8 * M), Some((s, 8 * M)), "the right part keeps its offset");
        assert_eq!(views(base + 16 * M, 16 * M), None);
        remove(base, 64 * M);
    }

    #[test]
    fn views_of_two_sections_side_by_side_back_nothing_together() {
        let base = 0x9_0000_0000;
        let (a, b) = (section(3), section(4));
        assert!(insert(base, 64 * M, a, 0));
        assert!(insert(base + 64 * M, 64 * M, b, 64 * M));
        assert_eq!(backing(base + 32 * M, 64 * M), None);
        assert_eq!(views(base + 32 * M, 64 * M).map(|v| v.len()), Some(2));
        assert_eq!(backing(base + 64 * M, 64 * M), Some((b, 64 * M)));
        remove(base, 128 * M);
    }
}
