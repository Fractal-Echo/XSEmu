//! Page pools and their remaps: `RegisterPagePoolX` names a run of 64 KiB pages of title memory a
//! title streams from, and a queue's `CopyPageMappings*X` maps pool pages at other addresses (a
//! tiled resource's), as aliases of the same physical pages. A batch is a destination address and
//! its ranges, each a kind, a first pool page and a page count; the destination runs on from range
//! to range. The remap itself is the memory model's (`Remapper`, built by the memory crate): this
//! module checks the title's records against the pool and turns them into [`Remap`]s.

use std::collections::BTreeMap;
use std::sync::Mutex;

/// The pool's page, and the remap's.
pub const PAGE: u64 = 0x1_0000;

/// What a destination run maps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum From {
    /// The pages mapped at this address on, in order.
    Run(u64),
    /// The one page mapped at this address, at every destination page.
    Repeat(u64),
    /// No page: the destination is unmapped.
    Nothing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Remap {
    pub at: u64,
    pub pages: u64,
    pub from: From,
}

/// Why a remap failed, with the first page it failed at.
#[derive(Debug, PartialEq, Eq)]
pub enum RemapError {
    Misaligned { at: u64 },
    NotMappable { at: u64 },
    SourceUnmapped { va: u64 },
    CacheMismatch { at: u64 },
    Host { at: u64, code: u32 },
}

/// The memory model's side: maps a batch whole, or none of it.
pub trait Remapper: Send + Sync {
    fn remap(&self, batch: &[Remap]) -> Result<(), RemapError>;
}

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
                0 if start + pages <= pool_pages => From::Run(source()),
                1 if start < pool_pages => From::Repeat(source()),
                1 if pages == 0 => From::Nothing,
                0 | 1 => return Err(past()),
                2 => From::Nothing,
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
                Remap { at: AT, pages: 2, from: From::Run(POOL + 4 * PAGE) },
                Remap { at: AT + 3 * PAGE, pages: 3, from: From::Repeat(POOL + 7 * PAGE) },
                Remap { at: AT + 6 * PAGE, pages: 2, from: From::Nothing },
                Remap { at: AT + 0x100 * PAGE, pages: 1, from: From::Nothing },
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
