//! Physical pages at an address of the Core's own: DirectStorage writes a request whose destination
//! is physical pages through one. The kernel's physical module owns the pages and sets the hooks;
//! write tracking sees each view as another address of the same memory, so a write through it
//! counts at the title's watched addresses too.

use std::sync::OnceLock;

/// The owner's two ways in: map the pages the title numbers `frames` (its 4 KiB frame numbers,
/// one per 64 KiB page, in order) at one address of the Core's, or the host's error; and unmap
/// the `pages` pages mapped at `base`.
#[derive(Clone, Copy)]
pub struct Hooks {
    pub map: fn(frames: &[u64]) -> Result<u64, u32>,
    pub unmap: fn(base: u64, pages: u64),
}

static HOOKS: OnceLock<Hooks> = OnceLock::new();

/// Sets the hooks, once for the process; later calls are ignored.
pub fn set(hooks: Hooks) {
    let _ = HOOKS.set(hooks);
}

/// The title's physical pages at an address of the Core's, unmapped when dropped.
pub struct CoreView {
    base: u64,
    pages: u64,
}

impl CoreView {
    /// Maps the pages `frames` names, in order; the host's error, or `ERROR_INVALID_PARAMETER`
    /// (87) when no owner set the hooks or a frame isn't one of the title's pages.
    pub fn map(frames: &[u64]) -> Result<CoreView, u32> {
        let hooks = HOOKS.get().ok_or(87_u32)?;
        let base = (hooks.map)(frames)?;
        Ok(CoreView { base, pages: frames.len() as u64 })
    }

    pub fn base(&self) -> u64 {
        self.base
    }
}

impl Drop for CoreView {
    fn drop(&mut self) {
        if let Some(hooks) = HOOKS.get() {
            (hooks.unmap)(self.base, self.pages);
        }
    }
}
