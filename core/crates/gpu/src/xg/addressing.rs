// Ported from TuxBox (https://github.com/brcly/TuxBox) at c1139ab, `runtime/xg/src/addressing.rs`,
// licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0).
// Changed for XSEmu on 2026-12-03: HRESULTs and paths for the Core; slots 6 and 7 answer from
// `Surface`.
// Part of XSEmu, GPL-3.0-or-later; see THIRD_PARTY.md.
//! Where an element of a surface is stored: slots 6 and 7.
use super::*;

/// # Safety
///
/// `this` must be alive, and each output null or writable.
#[allow(clippy::too_many_arguments)]
pub(super) unsafe extern "system" fn coordinates(
    this: &Computer,
    offset: u64,
    plane: *mut u32,
    mip: *mut u32,
    x: *mut u64,
    y: *mut u32,
    slice: *mut u32,
    sample: *mut u32,
) -> i32 {
    checked(
        "CTextureAddressComputer::GetTexelCoordinate",
        || format!("offset = {offset:#x}"),
        || {
            let Some(at) = this.surface.coordinate(offset) else {
                return E_INVALIDARG;
            };
            // SAFETY: each output is null or the caller's writable value (the contract).
            unsafe {
                if !plane.is_null() {
                    plane.write(at.plane);
                }
                if !mip.is_null() {
                    mip.write(at.mip);
                }
                if !x.is_null() {
                    x.write(at.x);
                }
                if !y.is_null() {
                    y.write(at.y);
                }
                if !slice.is_null() {
                    slice.write(at.slice);
                }
                if !sample.is_null() {
                    sample.write(at.sample);
                }
            }
            S_OK
        },
    )
}

/// The element's byte offset from the start of the resource, or `u64::MAX` outside it; a
/// failed query leaves the bit output untouched.
///
/// # Safety
///
/// `bit` must be null or writable.
#[allow(clippy::too_many_arguments)]
pub(super) unsafe extern "system" fn element_offset(
    this: &Computer,
    plane: u32,
    mip: u32,
    x: u64,
    y: u32,
    slice: u32,
    sample: u32,
    bit: *mut u32,
) -> u64 {
    let Some(element) = this.surface.element_offset(plane, mip, x, y, slice, sample) else {
        return u64::MAX;
    };
    if !bit.is_null() {
        // SAFETY: `bit` is non-null here and the caller's writable output.
        unsafe { bit.write(element.bit) };
    }
    element.offset
}
