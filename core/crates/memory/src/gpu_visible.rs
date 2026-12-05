//! Which title memory the GPU may reach: the ranges the title gave a GPU access value (`PAGE_GRAPHICS_*`, see
//! [`crate::console::ConsoleProtect`]). On the console the GPU faults on any other page; here it would write the
//! title's own CPU memory in place, so the GPU module puts only these pages of the title's in the address directory
//! translated programs reach memory through, and refuses host commands that would write elsewhere. The kernel keeps
//! the ranges as the title commits, maps, protects and frees memory, and turns the rule on when a title starts
//! ([`enforce`]); until then every address counts as visible, so the Core's own tests and the harness, which have no
//! title allocator, reach whatever they open.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Disjoint, non-touching ranges, start to end.
#[derive(Debug, Default)]
pub struct Visible(BTreeMap<u64, u64>);

impl Visible {
    /// Makes `range` visible to the GPU, or not.
    pub fn set(&mut self, range: Range<u64>, gpu: bool) {
        let (mut start, mut end) = (range.start, range.end);
        if start >= end {
            return;
        }
        let touching: Vec<(u64, u64)> = self.0.range(..=end).filter(|&(_, &e)| e >= start).map(|(&s, &e)| (s, e)).collect();
        for &(s, e) in &touching {
            self.0.remove(&s);
            if gpu {
                start = start.min(s);
                end = end.max(e);
            } else {
                if s < start {
                    self.0.insert(s, start);
                }
                if e > end {
                    self.0.insert(end, e);
                }
            }
        }
        if gpu {
            self.0.insert(start, end);
        }
    }

    /// The visible parts of `range`, in order.
    pub fn within(&self, range: Range<u64>) -> Vec<Range<u64>> {
        let first = self.0.range(..=range.start).next_back().filter(|&(_, &e)| e > range.start).map(|(&s, _)| s);
        let from = first.unwrap_or(range.start);
        self.0.range(from..range.end).map(|(&s, &e)| s.max(range.start)..e.min(range.end)).filter(|r| r.start < r.end).collect()
    }

    /// Whether all of `range` is visible.
    pub fn all(&self, range: Range<u64>) -> bool {
        range.start >= range.end || matches!(self.within(range.clone()).as_slice(), [r] if *r == range)
    }
}

static VISIBLE: RwLock<Visible> = RwLock::new(Visible(BTreeMap::new()));
static ENFORCED: AtomicBool = AtomicBool::new(false);
static CHANGES: AtomicU64 = AtomicU64::new(0);

/// The title gave `range` a protection with GPU access (`gpu`) or without, or freed it (`false`).
pub fn set(range: Range<u64>, gpu: bool) {
    VISIBLE.write().unwrap_or_else(|e| e.into_inner()).set(range, gpu);
    CHANGES.fetch_add(1, Ordering::AcqRel);
}

/// Memory of the Core's own the GPU reaches as the title's would (a descriptor heap or command allocator memory the
/// title's allocator didn't give), visible while this lives.
pub struct Granted(Range<u64>);

pub fn grant(range: Range<u64>) -> Granted {
    set(range.clone(), true);
    Granted(range)
}

impl Drop for Granted {
    fn drop(&mut self) {
        set(self.0.clone(), false);
    }
}

/// From now on only the ranges [`set`] visible are; the kernel calls it when a title starts.
pub fn enforce() {
    ENFORCED.store(true, Ordering::Relaxed);
    CHANGES.fetch_add(1, Ordering::AcqRel);
}

pub fn enforced() -> bool {
    ENFORCED.load(Ordering::Relaxed)
}

/// How many times what is visible has changed: a consumer that mapped by it maps again only when this has.
pub fn changes() -> u64 {
    CHANGES.load(Ordering::Acquire)
}

/// The parts of `range` the GPU may reach, in order: all of it until [`enforce`].
pub fn within(range: Range<u64>) -> Vec<Range<u64>> {
    if !enforced() {
        return vec![range];
    }
    VISIBLE.read().unwrap_or_else(|e| e.into_inner()).within(range)
}

/// Whether the GPU may reach all of `range`.
pub fn all(range: Range<u64>) -> bool {
    !enforced() || VISIBLE.read().unwrap_or_else(|e| e.into_inner()).all(range)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_merge_as_they_become_visible_and_split_as_parts_stop_being() {
        let mut v = Visible::default();
        v.set(0x1_0000..0x3_0000, true);
        v.set(0x3_0000..0x4_0000, true);
        v.set(0x8_0000..0x9_0000, true);
        assert_eq!(v.within(0..0x10_0000), [0x1_0000..0x4_0000, 0x8_0000..0x9_0000], "touching ranges merge");
        v.set(0x2_0000..0x2_1000, false);
        assert_eq!(v.within(0..0x10_0000), [0x1_0000..0x2_0000, 0x2_1000..0x4_0000, 0x8_0000..0x9_0000]);
        assert_eq!(v.within(0x1_8000..0x2_8000), [0x1_8000..0x2_0000, 0x2_1000..0x2_8000], "clipped to the asked range");
        assert!(v.all(0x2_1000..0x4_0000));
        assert!(!v.all(0x1_f000..0x2_2000), "a hole");
        assert!(!v.all(0x3_f000..0x4_1000), "past the end");
        v.set(0..0x10_0000, false);
        assert_eq!(v.within(0..0x10_0000), []);
        v.set(0x5_0000..0x6_0000, true);
        v.set(0x4_0000..0x7_0000, true);
        assert_eq!(v.within(0..0x10_0000).first(), Some(&(0x4_0000..0x7_0000)), "a range covering another takes it in");
        assert_eq!(v.within(0..0x10_0000).len(), 1);
        assert!(v.all(0x10..0x10), "an empty range");
    }
}
