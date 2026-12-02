//! The console address space: physical pages and bandwidth bands, page protections and their coherency class, page pools, per-64 KiB reader tracking, the VRAM budget and the title side of the memory census.
//!
//! Phase 2 brings the first piece, [`Region`]: address space reserved at a fixed address (where a
//! title expects its image), committed and protected page by page, with the committed bytes charged
//! to an owner. The rest comes with Phase 4 of docs/core/ARCHITECTURE.md.

mod protect;
#[cfg(windows)]
mod region;

pub use protect::{PAGE, Protect, page_span};
#[cfg(windows)]
pub use region::Region;
