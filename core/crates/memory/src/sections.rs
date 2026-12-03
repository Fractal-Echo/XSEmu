//! Title memory backed by pagefile sections, as xmem maps it: each section is mapped at one title
//! address range, its offset `o` at `base + o`, by views that may come and go piece by piece (a
//! title splits a placeholder and replaces each piece in turn). The GPU opens a section once as a
//! host heap and places resources at their offset in it, so one resource can span any number of
//! views; xmem registers each view when it maps it and removes it before unmapping it.

use std::collections::BTreeMap;
use std::sync::Mutex;

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

/// One section of title memory and where it is mapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Section {
    /// xmem's id for the section, unique for the process's lifetime.
    pub id: u64,
    /// The section's `HANDLE`, valid while any view of it is registered.
    pub handle: isize,
    /// The title address of the section's offset 0.
    pub base: u64,
    /// The section's size in bytes.
    pub size: u64,
}

/// Mapped views by start address: their end and their section.
static VIEWS: Mutex<BTreeMap<u64, (u64, Section)>> = Mutex::new(BTreeMap::new());

/// A view of `section` now maps `[address, address + len)`, at offset `address - section.base`.
/// False, with nothing registered, for a range outside the section or over a registered view.
pub fn insert(address: u64, len: u64, section: Section) -> bool {
    let end = address.checked_add(len);
    let inside = end.is_some_and(|end| len != 0 && address >= section.base && end <= section.base + section.size);
    let _scope = owner_scope(Owner::TitleGraphics);
    let mut views = VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    let (Some(end), true) = (end, inside) else { return false };
    if views.range(..end).next_back().is_some_and(|(_, (e, _))| *e > address) {
        return false;
    }
    views.insert(address, (end, section));
    true
}

/// The views inside `[address, address + len)` are going away. A view the range only overlaps
/// keeps its part outside the range.
pub fn remove(address: u64, len: u64) {
    let end = address.saturating_add(len);
    let _scope = owner_scope(Owner::TitleGraphics);
    let mut views = VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    let hit: Vec<_> = views.range(..end).rev().map(|(&s, &v)| (s, v)).take_while(|(_, (e, _))| *e > address).collect();
    for (start, (stop, section)) in hit {
        views.remove(&start);
        if start < address {
            views.insert(start, (address, section));
        }
        if stop > end {
            views.insert(end, (stop, section));
        }
    }
}

/// The section under all of `[address, address + len)`, when every byte of it is a registered view
/// of that one section.
pub fn backing(address: u64, len: u64) -> Option<Section> {
    let end = address.checked_add(len.max(1))?;
    let views = VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    let (mut covered, section) = views.range(..=address).next_back().map(|(_, v)| *v).filter(|(e, _)| *e > address)?;
    while covered < end {
        let &(next, s) = views.get(&covered)?;
        if s.id != section.id {
            return None;
        }
        covered = next;
    }
    Some(section)
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: u64 = 1 << 20;

    fn section(id: u64, base: u64) -> Section {
        Section { id, handle: id as isize, base, size: 256 * M }
    }

    #[test]
    fn a_range_across_views_of_one_section_is_backed_by_it() {
        let base = 0x7_0000_0000;
        let s = section(1, base);
        for i in 0..4 {
            assert!(insert(base + i * 64 * M, 64 * M, s));
        }
        assert_eq!(backing(base + 32 * M, 160 * M), Some(s), "three view boundaries");
        assert_eq!(backing(base + 255 * M, 2 * M), None, "past the section's end");
        assert!(!insert(base + 64 * M, 64 * M, s), "over a registered view");
        assert!(!insert(base + 250 * M, 64 * M, s), "past the section");

        remove(base + 64 * M, 64 * M);
        assert_eq!(backing(base + 32 * M, 160 * M), None, "a hole where a view was");
        assert_eq!(backing(base, 64 * M), Some(s));
        assert_eq!(backing(base + 128 * M, 128 * M), Some(s));
        remove(base, 256 * M);
        assert_eq!(backing(base, 1), None);
    }

    #[test]
    fn views_of_two_sections_side_by_side_back_nothing_together() {
        let base = 0x8_0000_0000;
        let (a, b) = (Section { size: 64 * M, ..section(2, base) }, Section { size: 64 * M, ..section(3, base + 64 * M) });
        assert!(insert(base, 64 * M, a));
        assert!(insert(base + 64 * M, 64 * M, b));
        assert_eq!(backing(base + 32 * M, 64 * M), None);
        assert_eq!(backing(base + 64 * M, 64 * M), Some(b));
        remove(base + 16 * M, 16 * M);
        assert_eq!(backing(base, 16 * M), Some(a), "the part outside a removed range stays");
        assert_eq!(backing(base + 32 * M, 32 * M), Some(a));
        assert_eq!(backing(base + 16 * M, 1), None);
        remove(base, 128 * M);
    }
}
