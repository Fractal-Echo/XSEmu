//! Commit on use: title memory a section holds can be reserved, its pages committed only when they
//! are first used (the user's rule, docs/core/ARCHITECTURE.md section 13). xmem's physical pages
//! answer a fault on a page not yet committed by committing it; whoever owns such memory sets
//! these hooks, and the Core's own users that reach title memory without faulting commit it first:
//! the OS writing from the kernel ([`crate::watch::writing`]), write tracking arming pages, and the
//! GPU opening a section's bytes as a heap, which the host refuses unless every page is committed.

use std::sync::OnceLock;

/// The owner's two ways in: commit the pages mapped in `[address, address + len)`, and commit bytes
/// `[offset, offset + len)` of the section with id `section` through a view of them at `via`.
#[derive(Clone, Copy)]
pub struct Hooks {
    pub range: fn(address: u64, len: u64),
    pub section: fn(section: u64, offset: u64, len: u64, via: u64) -> Result<(), u32>,
}

static HOOKS: OnceLock<Hooks> = OnceLock::new();

/// Sets the hooks, once for the process; later calls are ignored.
pub fn set(hooks: Hooks) {
    let _ = HOOKS.set(hooks);
}

/// Commits the pages mapped in `[address, address + len)` that aren't yet.
pub fn range(address: u64, len: u64) {
    if let Some(h) = HOOKS.get() {
        (h.range)(address, len);
    }
}

/// Commits bytes `[offset, offset + len)` of the section `section`, mapped at `via`, that aren't
/// yet; the host's error if it refuses. Nothing to do for memory no hook owns.
pub fn section(section: u64, offset: u64, len: u64, via: u64) -> Result<(), u32> {
    HOOKS.get().map_or(Ok(()), |h| (h.section)(section, offset, len, via))
}
