//! The Rust heap, charged to the owner of the current thread's scope.
//!
//! Each block carries its owner in a header in front of it, so a free credits the owner that
//! allocated it, on any thread. The header is max(16, align) bytes. The binary opts in with
//! `#[global_allocator] static A: TaggedAlloc<System> = TaggedAlloc::new(System);`.

use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::sync::atomic::{AtomicI64, Ordering};

use crate::ledger::LEDGER;
use crate::owner::{Domain, Owner};

thread_local! {
    static SCOPE: Cell<u8> = const { Cell::new(Owner::CoreHeap as u8) };
}

/// The owner charged for heap allocations on this thread until the guard drops.
pub fn owner_scope(owner: Owner) -> ScopeGuard {
    let previous = SCOPE.with(|s| s.replace(owner as u8));
    ScopeGuard { previous, _not_send: std::marker::PhantomData }
}

pub fn current_owner() -> Owner {
    Owner::from_index(current_index())
}

fn current_index() -> u8 {
    SCOPE.try_with(Cell::get).unwrap_or(Owner::CoreHeap as u8)
}

pub struct ScopeGuard {
    previous: u8,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        let previous = self.previous;
        let _ = SCOPE.try_with(|s| s.set(previous));
    }
}

/// The bytes the Core holds in the process heap: the Rust heap's blocks of every owner, and the
/// blocks other modules take from it and charge ([`add_heap_bytes`]).
static LIVE: AtomicI64 = AtomicI64::new(0);

pub fn heap_bytes() -> u64 {
    LIVE.load(Ordering::Relaxed).max(0) as u64
}

/// Counts bytes a module takes from the process heap outside the Rust heap, and charges itself.
pub fn add_heap_bytes(bytes: i64) {
    LIVE.fetch_add(bytes, Ordering::Relaxed);
}

pub struct TaggedAlloc<A> {
    inner: A,
}

impl<A> TaggedAlloc<A> {
    pub const fn new(inner: A) -> Self {
        TaggedAlloc { inner }
    }
}

fn header(layout: Layout) -> usize {
    layout.align().max(16)
}

fn outer(layout: Layout) -> Option<Layout> {
    let size = layout.size().checked_add(header(layout))?;
    Layout::from_size_align(size, layout.align()).ok()
}

fn bytes(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

// SAFETY: every block handed out is the inner allocator's block offset by `header(layout)`, and
// every free and realloc undoes that offset with the same layout the caller passes back.
unsafe impl<A: GlobalAlloc> GlobalAlloc for TaggedAlloc<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded contract of GlobalAlloc::alloc.
        unsafe { self.tagged(layout, |l| self.inner.alloc(l)) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded contract of GlobalAlloc::alloc_zeroed.
        unsafe { self.tagged(layout, |l| self.inner.alloc_zeroed(l)) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let Some(full) = outer(layout) else { return };
        let head = header(layout);
        // SAFETY: `ptr` came from `alloc`, so the owner byte sits right before it and the inner block
        // starts `head` bytes earlier.
        unsafe {
            let owner = Owner::from_index(*ptr.sub(1));
            LEDGER.add(owner, Domain::Ram, -bytes(layout.size()));
            LIVE.fetch_sub(bytes(layout.size()), Ordering::Relaxed);
            self.inner.dealloc(ptr.sub(head), full);
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let head = header(layout);
        let (Some(full), Some(new_full)) = (outer(layout), new_size.checked_add(head)) else {
            return std::ptr::null_mut();
        };
        // SAFETY: as in dealloc; the header keeps its offset because the alignment doesn't change.
        unsafe {
            let owner = Owner::from_index(*ptr.sub(1));
            let base = self.inner.realloc(ptr.sub(head), full, new_full);
            if base.is_null() {
                return base;
            }
            LEDGER.add(owner, Domain::Ram, bytes(new_size) - bytes(layout.size()));
            LIVE.fetch_add(bytes(new_size) - bytes(layout.size()), Ordering::Relaxed);
            base.add(head)
        }
    }
}

impl<A: GlobalAlloc> TaggedAlloc<A> {
    /// SAFETY: `raw` must allocate the layout it's given.
    unsafe fn tagged(&self, layout: Layout, raw: impl FnOnce(Layout) -> *mut u8) -> *mut u8 {
        let Some(full) = outer(layout) else { return std::ptr::null_mut() };
        let base = raw(full);
        if base.is_null() {
            return base;
        }
        let owner = current_index();
        let head = header(layout);
        // SAFETY: the block is `head + size` bytes, so `base + head - 1` is inside it.
        unsafe {
            *base.add(head - 1) = owner;
        }
        LEDGER.add(Owner::from_index(owner), Domain::Ram, bytes(layout.size()));
        LIVE.fetch_add(bytes(layout.size()), Ordering::Relaxed);
        // SAFETY: `head` is a multiple of the alignment and inside the block.
        unsafe { base.add(head) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::System;

    static A: TaggedAlloc<System> = TaggedAlloc::new(System);

    #[test]
    fn a_block_is_charged_to_its_scope_and_credited_back_to_it_on_free() {
        let layout = Layout::from_size_align(1000, 8).unwrap();
        let before = LEDGER.bytes(Owner::Audio, Domain::Ram);
        let p = {
            let _scope = owner_scope(Owner::Audio);
            // SAFETY: non-zero layout.
            unsafe { A.alloc(layout) }
        };
        assert!(!p.is_null());
        assert_eq!(LEDGER.bytes(Owner::Audio, Domain::Ram) - before, 1000);
        // SAFETY: from A.alloc with this layout; freed on a thread whose scope is CoreHeap.
        unsafe {
            let p = A.realloc(p, layout, 3000);
            assert_eq!(LEDGER.bytes(Owner::Audio, Domain::Ram) - before, 3000);
            A.dealloc(p, Layout::from_size_align(3000, 8).unwrap());
        }
        assert_eq!(LEDGER.bytes(Owner::Audio, Domain::Ram), before);
    }

    #[test]
    fn large_alignments_keep_the_block_aligned() {
        let layout = Layout::from_size_align(64, 4096).unwrap();
        // SAFETY: non-zero layout, freed with the same layout.
        unsafe {
            let p = A.alloc_zeroed(layout);
            assert_eq!(p as usize % 4096, 0);
            assert!(std::slice::from_raw_parts(p, 64).iter().all(|b| *b == 0));
            A.dealloc(p, layout);
        }
    }

    #[test]
    fn scopes_nest_and_restore() {
        assert_eq!(current_owner(), Owner::CoreHeap);
        {
            let _a = owner_scope(Owner::ShaderCache);
            {
                let _b = owner_scope(Owner::Overlay);
                assert_eq!(current_owner(), Owner::Overlay);
            }
            assert_eq!(current_owner(), Owner::ShaderCache);
        }
        assert_eq!(current_owner(), Owner::CoreHeap);
    }
}
