//! The address ranges the Core holds private memory in: xmem's reservations, its own regions and
//! the host D3D12 buffers it maps and charges. The sampler counts the process's private memory
//! outside them as the host's: the process heaps that aren't the Core's (`host.heaps`), and the
//! rest, which the GPU driver and the D3D12 runtime allocate on their own (`host.driver`).

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

static SPANS: Mutex<BTreeMap<u64, u64>> = Mutex::new(BTreeMap::new());

fn spans() -> MutexGuard<'static, BTreeMap<u64, u64>> {
    SPANS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A range of the Core's, held until dropped.
#[must_use = "dropping a Span forgets its range at once"]
#[derive(Debug)]
pub struct Span {
    base: u64,
}

pub fn span(base: u64, len: u64) -> Span {
    spans().insert(base, len.max(1));
    Span { base }
}

impl Drop for Span {
    fn drop(&mut self) {
        spans().remove(&self.base);
    }
}

/// The ranges held now, base to length, for one pass over the address space.
pub fn held() -> Spans {
    Spans(spans().clone())
}

pub struct Spans(BTreeMap<u64, u64>);

impl Spans {
    pub fn count(&self) -> usize {
        self.0.len()
    }

    /// Whether [start, end) meets a held range. Held ranges don't overlap.
    pub fn meet(&self, start: u64, end: u64) -> bool {
        self.0.range(..end).next_back().is_some_and(|(&base, &len)| base + len > start)
    }

    /// The end of the held range `at` is in, if it is in one.
    pub fn end_of(&self, at: u64) -> Option<u64> {
        self.0.range(..=at).next_back().map(|(&base, &len)| base + len).filter(|&end| end > at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_span_is_held_until_dropped() {
        let s = span(0x7f00_0000_0000, 0x2_0000);
        let now = held();
        assert!(now.meet(0x7f00_0001_0000, 0x7f00_0001_1000), "inside");
        assert!(now.meet(0x7eff_ffff_0000, 0x7f00_0000_1000), "across its start");
        assert!(!now.meet(0x7f00_0002_0000, 0x7f00_0003_0000), "after its end");
        assert!(!now.meet(0x7eff_fff0_0000, 0x7f00_0000_0000), "before its start");
        assert_eq!(now.end_of(0x7f00_0001_0000), Some(0x7f00_0002_0000));
        assert_eq!(now.end_of(0x7f00_0002_0000), None);
        drop(s);
        assert!(!held().meet(0x7f00_0001_0000, 0x7f00_0001_1000));
    }
}
