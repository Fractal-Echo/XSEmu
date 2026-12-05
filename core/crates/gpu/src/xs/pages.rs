//! Page pools and their remaps: `RegisterPagePoolX` names a run of 64 KiB pages of title memory a
//! title streams from, and a queue's `CopyPageMappings*X` maps pool pages at other addresses (a
//! tiled resource's), as aliases of the same physical pages. A batch is a destination address and
//! its ranges, each a kind, a first pool page and a page count; the destination runs on from range
//! to range. The remap itself is the memory model's (`xsemu_memory::pages`): this module checks the
//! title's records against the pool and turns them into its [`Remap`]s.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

pub use xsemu_memory::pages::{PAGE, Remap, Source};

/// `D3D12XBOX_PAGE_MAPPING_RANGE`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Range {
    pub kind: u32,
    pub start: u32,
    pub count: u32,
}

/// `D3D12XBOX_PAGE_MAPPING_BATCH`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Batch {
    pub at: u64,
    pub count: u32,
    pub _reserved: u32,
    pub ranges: *const Range,
}

const _: () = assert!(size_of::<Range>() == 12 && size_of::<Batch>() == 24);

static QUEUED: AtomicBool = AtomicBool::new(false);

/// Devices made from now on return from a queue's remap once it is queued (`gpu.queued_remaps`), or once it is done.
pub fn set_queued(on: bool) {
    QUEUED.store(on, Ordering::Relaxed);
}

pub fn queued() -> bool {
    QUEUED.load(Ordering::Relaxed)
}

/// A device's remaps queued and not yet applied: a list whose recorded draws and dispatches name known runs of the
/// directory checks them once these are applied.
#[derive(Default)]
pub struct Unapplied {
    count: Mutex<usize>,
    applied: Condvar,
}

impl Unapplied {
    pub fn add(&self) {
        *self.count.lock().unwrap_or_else(|e| e.into_inner()) += 1;
    }

    /// One queued remap applied, or dropped.
    pub fn done(&self) {
        let mut n = self.count.lock().unwrap_or_else(|e| e.into_inner());
        *n = n.saturating_sub(1);
        if *n == 0 {
            self.applied.notify_all();
        }
    }

    /// Waits until none is left, for at most `limit`; false if some still are.
    pub fn wait(&self, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        let mut n = self.count.lock().unwrap_or_else(|e| e.into_inner());
        while *n != 0 {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            n = self.applied.wait_timeout(n, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }
}

/// Why a title's records were refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    Misaligned(u64),
    Kind(u32),
    /// A range's pool pages past the pool's end.
    PastPool {
        start: u32,
        count: u32,
        pool_pages: u64,
    },
    Overflow,
}

/// The remaps for batches of `(destination, ranges)` over the pool of `pool_pages` pages at
/// `pool`: kind 0 maps pool pages in order, 1 one pool page throughout, 2 unmaps and 3 leaves its
/// pages as they are.
pub fn plan<'a>(batches: impl IntoIterator<Item = (u64, &'a [Range])>, pool: u64, pool_pages: u64) -> Result<Vec<Remap>, Refused> {
    if !pool.is_multiple_of(PAGE) {
        return Err(Refused::Misaligned(pool));
    }
    pool_pages.checked_mul(PAGE).and_then(|bytes| pool.checked_add(bytes)).ok_or(Refused::Overflow)?;
    let mut out = Vec::new();
    for (at, ranges) in batches {
        if !at.is_multiple_of(PAGE) {
            return Err(Refused::Misaligned(at));
        }
        let mut at = at;
        for r in ranges {
            let pages = u64::from(r.count);
            let past = || Refused::PastPool { start: r.start, count: r.count, pool_pages };
            let start = u64::from(r.start);
            // Inside the pool, whose end was checked above.
            let source = || pool + start * PAGE;
            let from = match r.kind {
                0 if start + pages <= pool_pages => Source::Run(source()),
                1 if start < pool_pages => Source::Repeat(source()),
                1 if pages == 0 => Source::Nothing,
                0 | 1 => return Err(past()),
                2 => Source::Nothing,
                3 => {
                    at = at.checked_add(pages * PAGE).ok_or(Refused::Overflow)?;
                    continue;
                }
                k => return Err(Refused::Kind(k)),
            };
            if pages != 0 {
                out.push(Remap { at, pages, from });
            }
            at = at.checked_add(pages * PAGE).ok_or(Refused::Overflow)?;
        }
    }
    Ok(out)
}

/// The pools a device's title registered, by base; a pool's handle is its base.
#[derive(Default)]
pub struct Pools(Mutex<BTreeMap<u64, u64>>);

impl Pools {
    /// `RegisterPagePoolX`: the handle, or none for an empty or misaligned pool.
    pub fn register(&self, base: u64, pages: u32) -> Option<u64> {
        if base == 0 || pages == 0 || !base.is_multiple_of(PAGE) {
            return None;
        }
        self.0.lock().unwrap_or_else(|e| e.into_inner()).insert(base, u64::from(pages));
        Some(base)
    }

    /// `UnregisterPagePoolX`: whether `handle` named a pool.
    pub fn unregister(&self, handle: u64) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(&handle).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_for_queued_remaps_ends_when_the_last_is_applied() {
        let u = std::sync::Arc::new(Unapplied::default());
        assert!(u.wait(Duration::ZERO));
        u.add();
        u.add();
        assert!(!u.wait(Duration::from_millis(20)));
        u.done();
        assert!(!u.wait(Duration::from_millis(20)));
        let applier = u.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            applier.done();
        });
        assert!(u.wait(Duration::from_secs(10)));
        t.join().unwrap();
        u.done();
        assert!(u.wait(Duration::ZERO), "a remap dropped more than once leaves none");
    }

    const POOL: u64 = 0x10_0000_0000;
    const AT: u64 = 0x20_0000_0000;

    fn r(kind: u32, start: u32, count: u32) -> Range {
        Range { kind, start, count }
    }

    #[test]
    fn ranges_run_on_from_the_batch_destination() {
        let a = [r(0, 4, 2), r(3, 0, 1), r(1, 7, 3), r(2, 99, 2), r(0, 0, 0)];
        let b = [r(2, 0, 1)];
        let plan = plan([(AT, &a[..]), (AT + 0x100 * PAGE, &b[..])], POOL, 8).unwrap();
        assert_eq!(
            plan,
            [
                Remap { at: AT, pages: 2, from: Source::Run(POOL + 4 * PAGE) },
                Remap { at: AT + 3 * PAGE, pages: 3, from: Source::Repeat(POOL + 7 * PAGE) },
                Remap { at: AT + 6 * PAGE, pages: 2, from: Source::Nothing },
                Remap { at: AT + 0x100 * PAGE, pages: 1, from: Source::Nothing },
            ]
        );
    }

    #[test]
    fn records_outside_the_pool_or_of_unknown_kind_are_refused_whole() {
        assert_eq!(plan([(AT, &[r(0, 6, 3)][..])], POOL, 8), Err(Refused::PastPool { start: 6, count: 3, pool_pages: 8 }));
        assert_eq!(plan([(AT, &[r(1, 8, 1)][..])], POOL, 8), Err(Refused::PastPool { start: 8, count: 1, pool_pages: 8 }));
        assert_eq!(plan([(AT, &[r(4, 0, 1)][..])], POOL, 8), Err(Refused::Kind(4)));
        assert_eq!(plan([(AT + 0x1000, &[r(2, 0, 1)][..])], POOL, 8), Err(Refused::Misaligned(AT + 0x1000)));
        assert_eq!(plan([(u64::MAX - PAGE + 1, &[r(3, 0, 2)][..])], POOL, 8), Err(Refused::Overflow));
        assert_eq!(plan([(AT, &[r(0, 1, 1)][..])], u64::MAX - PAGE + 1, 2), Err(Refused::Overflow), "a pool past the address space");
    }

    #[test]
    fn a_pools_handle_is_its_base() {
        let pools = Pools::default();
        assert_eq!(pools.register(POOL, 16), Some(POOL));
        assert_eq!(pools.register(POOL + 0x1000, 16), None);
        assert_eq!(pools.register(POOL, 0), None);
        assert!(pools.unregister(POOL));
        assert!(!pools.unregister(POOL));
    }
}
