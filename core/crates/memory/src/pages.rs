//! Remapping physical pages for the GPU's page pools (`RegisterPagePoolX`, `CopyPageMappingsX`
//! and the rest): the 64 KiB pages already mapped at one run of title addresses are mapped again
//! at another, in batches, as aliases of the same memory. The physical pages are the kernel's
//! (`xsemu_kernel`'s `physical.rs`), which installs the implementation when a title starts; the
//! GPU crate only depends on this one. Until it is installed, [`remap`] fails with
//! [`RemapError::Unavailable`].

use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// A physical page: 64 KiB.
pub const PAGE: u64 = 0x1_0000;

/// What a run of destination pages gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The physical pages mapped at `va`, `va + PAGE`, … in order.
    Run(u64),
    /// The one physical page mapped at `va`, at every destination page.
    Repeat(u64),
    /// No page: the destination goes back to an unmapped placeholder.
    Nothing,
}

/// `pages` destination pages from `at` get `from`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Remap {
    pub at: u64,
    pub pages: u64,
    pub from: Source,
}

impl Remap {
    /// The address whose page the `i`th destination page gets, or `None` to unmap it.
    pub fn source(&self, i: u64) -> Option<u64> {
        match self.from {
            Source::Run(va) => Some(va.wrapping_add(i.wrapping_mul(PAGE))),
            Source::Repeat(va) => Some(va),
            Source::Nothing => None,
        }
    }
}

/// Why a batch changed nothing, with the first page that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemapError {
    /// A destination or source address that isn't 64 KiB aligned.
    Misaligned { at: u64 },
    /// A destination page outside every reservation the title made mappable with 64 KiB pages.
    NotMappable { at: u64 },
    /// A source page with no physical page mapped at it.
    SourceUnmapped { va: u64 },
    /// The host refused to map or unmap the destination page `at`; the pages done before it were
    /// put back.
    Host { at: u64, code: u32 },
    /// No title is running, so there are no physical pages to remap.
    Unavailable,
}

impl fmt::Display for RemapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            RemapError::Misaligned { at } => write!(f, "{at:#x} is not 64 KiB aligned"),
            RemapError::NotMappable { at } => write!(f, "{at:#x} is not in a mappable reservation of 64 KiB pages"),
            RemapError::SourceUnmapped { va } => write!(f, "no physical page is mapped at {va:#x}"),
            RemapError::Host { at, code } => write!(f, "the host refused to remap {at:#x} (error {code})"),
            RemapError::Unavailable => write!(f, "page remap not available: no title is running"),
        }
    }
}

impl std::error::Error for RemapError {}

/// What remapping costs, for the overlay and the log.
pub struct Stats {
    pub batches: AtomicU64,
    /// Destination pages mapped as aliases.
    pub mapped: AtomicU64,
    /// Destination pages unmapped.
    pub unmapped: AtomicU64,
    /// Batches that failed and changed nothing.
    pub failed: AtomicU64,
    /// Time spent in batches.
    pub ns: AtomicU64,
}

pub static STATS: Stats = Stats {
    batches: AtomicU64::new(0),
    mapped: AtomicU64::new(0),
    unmapped: AtomicU64::new(0),
    failed: AtomicU64::new(0),
    ns: AtomicU64::new(0),
};

/// Applies a whole batch, or none of it.
pub type Remapper = fn(&[Remap]) -> Result<(), RemapError>;

static REMAPPER: OnceLock<Remapper> = OnceLock::new();

/// Makes `remapper` the process's; the first one installed stays.
pub fn install(remapper: Remapper) {
    let _ = REMAPPER.get_or_init(|| remapper);
}

/// Applies `batch` in order: all of it, checked before anything changes, or none of it. A
/// destination page maps the same physical page as its source address, one copy shared, with
/// the destination reservation's protection and the source page's cache attribute; a page
/// already mapped there is replaced. [`crate::sections`] has the new views before it returns.
pub fn remap(batch: &[Remap]) -> Result<(), RemapError> {
    let remapper = REMAPPER.get().ok_or(RemapError::Unavailable)?;
    let started = std::time::Instant::now();
    let result = remapper(batch);
    STATS.batches.fetch_add(1, Ordering::Relaxed);
    if result.is_err() {
        STATS.failed.fetch_add(1, Ordering::Relaxed);
    }
    STATS.ns.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_source_kind_names_its_pages() {
        let run = Remap { at: 0x10_0000, pages: 3, from: Source::Run(0x40_0000) };
        assert_eq!((0..3).map(|i| run.source(i)).collect::<Vec<_>>(), [Some(0x40_0000), Some(0x41_0000), Some(0x42_0000)]);
        let repeat = Remap { from: Source::Repeat(0x40_0000), ..run };
        assert!((0..3).all(|i| repeat.source(i) == Some(0x40_0000)));
        assert_eq!(Remap { from: Source::Nothing, ..run }.source(1), None);
    }
}
