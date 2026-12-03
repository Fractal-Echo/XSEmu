// Ported from TuxBox (https://github.com/brcly/TuxBox) at c1139ab, `runtime/xg/src/computer.rs`,
// licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0).
// Changed for XSEmu on 2026-12-03: HRESULTs and paths for the Core; the description rules moved to
// `Surface::from_desc`; the debug-string log replaced by `gpu.log_failures`.
// Part of XSEmu, GPL-3.0-or-later; see THIRD_PARTY.md.
//! Building a layout computer from a descriptor.
use super::*;

/// # Safety
/// `out` must be a valid writable pointer, disjoint from the new object.
pub(super) unsafe fn allocate_computer(surface: Surface, image: descriptor::Image, out: *mut *mut Computer) -> i32 {
    // SAFETY: `Layout::new::<Computer>()` has a non-zero size; a null result is handled below.
    let object = unsafe { alloc(Allocation::new::<Computer>()).cast::<Computer>() };
    if object.is_null() {
        return E_OUTOFMEMORY;
    }
    // SAFETY: `object` is a fresh allocation for one `Computer`, written before anything reads it; `out` is
    // writable and disjoint from it (the contract).
    unsafe {
        object.write(Computer { methods: &METHODS, refs: AtomicU32::new(1), surface, image });
        out.write(object);
    }
    S_OK
}

/// # Safety
///
/// `desc` must be null or readable, and `out` null or writable and disjoint
/// from the new object.
pub(super) unsafe fn create_inner(desc: *const Desc, out: *mut *mut Computer) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: `out` was checked non-null and is writable (the contract).
    unsafe { out.write(ptr::null_mut()) };
    // SAFETY: `desc` is null or readable (the contract).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    library::initialize();
    match Surface::from_desc(desc, library::hardware()) {
        // SAFETY: `out` was checked non-null and is writable and disjoint from the new object.
        Ok(surface) => unsafe { allocate_computer(surface, descriptor::Image::Typed(desc.format), out) },
        Err(hr) => hr,
    }
}
