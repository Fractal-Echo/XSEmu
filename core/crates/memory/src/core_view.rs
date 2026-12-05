//! Physical pages at addresses of the Core's own: DirectStorage writes a request whose destination
//! is physical pages through them. The kernel's physical module maps each section of pages whole
//! at an address of the Core's when it makes the section, and sets the hook, so finding a page's
//! address is arithmetic, with no lock and no mapping per request. Write tracking knows each of
//! those addresses as another address of the same memory that is never armed
//! ([`crate::watch::core_mapped`]), so a write through one under [`crate::watch::writing`] counts
//! at the title's watched addresses.

use std::any::Any;
use std::sync::{Arc, OnceLock};

/// The console's physical pages: 64 KiB each.
const PAGE: u64 = 0x1_0000;

/// What keeps a page's address of the Core's mapped while a write goes through it.
pub type Hold = Arc<dyn Any + Send + Sync>;

/// The owner's way in: the page the title numbers `frame` (its 4 KiB frame number, a 64 KiB
/// page's first) at an address of the Core's, committed, with what keeps it mapped there; or the
/// host's error.
#[derive(Clone, Copy)]
pub struct Hooks {
    pub page: fn(frame: u64) -> Result<(u64, Hold), u32>,
}

static HOOKS: OnceLock<Hooks> = OnceLock::new();

/// Sets the hooks, once for the process; later calls are ignored.
pub fn set(hooks: Hooks) {
    let _ = HOOKS.set(hooks);
}

/// Bytes of the title's physical pages at the Core's addresses of them, as runs.
pub struct CoreView {
    pieces: Vec<(u64, u64)>,
    _holds: Vec<Hold>,
}

impl CoreView {
    /// The `len` bytes from `offset` into the pages `frames` names, in order; the host's error,
    /// or `ERROR_INVALID_PARAMETER` (87) when no owner set the hooks, a frame isn't one of the
    /// title's pages, or the frames are too few for the bytes.
    pub fn map(frames: &[u64], offset: u64, len: u64) -> Result<CoreView, u32> {
        let hooks = HOOKS.get().ok_or(87_u32)?;
        let count = offset.checked_add(len).ok_or(87_u32)?.div_ceil(PAGE);
        if count > frames.len() as u64 {
            return Err(87);
        }
        let mut addresses = Vec::with_capacity(count as usize);
        let mut holds: Vec<Hold> = Vec::new();
        for &frame in &frames[..count as usize] {
            let (address, hold) = (hooks.page)(frame)?;
            if !holds.iter().any(|h| Arc::ptr_eq(h, &hold)) {
                holds.push(hold);
            }
            addresses.push(address);
        }
        Ok(CoreView { pieces: pieces(&addresses, offset, len), _holds: holds })
    }

    /// The bytes' runs of addresses, in order: one when the pages lie in a row at the Core's.
    pub fn pieces(&self) -> &[(u64, u64)] {
        &self.pieces
    }
}

/// The `len` bytes from `offset` into pages at `addresses`, in order, as runs (address, length),
/// pages next to each other at the Core's joined.
fn pieces(addresses: &[u64], offset: u64, len: u64) -> Vec<(u64, u64)> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    let end = offset + len;
    for (i, &page) in addresses.iter().enumerate() {
        let from = (i as u64 * PAGE).max(offset);
        let to = ((i as u64 + 1) * PAGE).min(end);
        if from >= to {
            continue;
        }
        let at = page + from % PAGE;
        match runs.last_mut() {
            Some((start, n)) if *start + *n == at => *n += to - from,
            _ => runs.push((at, to - from)),
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_next_to_each_other_are_one_run_and_the_rest_one_each() {
        let b = 0x10_0000_0000;
        assert_eq!(pieces(&[b, b + PAGE, b + 2 * PAGE], 0x100, 2 * PAGE), [(b + 0x100, 2 * PAGE)]);
        assert_eq!(pieces(&[b + PAGE, b], 0, 2 * PAGE), [(b + PAGE, PAGE), (b, PAGE)]);
        assert_eq!(pieces(&[b, b + 5 * PAGE], PAGE - 0x10, 0x20), [(b + PAGE - 0x10, 0x10), (b + 5 * PAGE, 0x10)]);
        assert_eq!(pieces(&[b], 0x40, 0x10), [(b + 0x40, 0x10)]);
    }
}
