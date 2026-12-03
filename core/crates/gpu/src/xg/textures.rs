// Ported from TuxBox (https://github.com/brcly/TuxBox) at c1139ab, `runtime/xg/src/textures.rs`,
// licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0).
// Changed for XSEmu on 2026-12-03: HRESULTs and paths for the Core; failure logging; the volume
// rules shared with `Surface` through `Plane::compute_volume`.
// Part of XSEmu, GPL-3.0-or-later; see THIRD_PARTY.md.
//! One, two and three dimensional texture computers.
use super::*;

/// The console accepts a zero pitch or one at least as wide as the texture,
/// then ignores it. A smaller non-zero pitch is invalid.
fn pitch_is_acceptable(pitch: u32, width: u32) -> bool {
    pitch == 0 || pitch >= width
}

pub(super) fn texture_2d_plane(desc: &Texture2DDesc) -> Result<Plane, i32> {
    // A row-major block-compressed resource is invalid unless it is a staging
    // readback, which is the shape a texture download uses. The console returns
    // E_INVALIDARG for the default-usage form rather than declining it.
    if desc.swizzle == 0 && matches!(desc.format, 70..=84 | 94..=99) && desc.usage != 3 {
        return Err(E_INVALIDARG);
    }
    // Restrict support to the two usage/swizzle combinations compared against
    // the supplied Xbox library. Other combinations are not equivalent to
    // blindly substituting a D3D12 resource descriptor.
    if !matches!((desc.usage, desc.swizzle), (3, 0) | (0 | 1, 5))
        || desc.bind_flags != 8
        || desc.cpu_access != 0
        || desc.misc_flags != 0
        || desc.samples != 1
        || desc.quality != 0
        || desc.mips == 0
    {
        return Err(E_NOTIMPL);
    }
    if !pitch_is_acceptable(desc.pitch, desc.width) {
        return Err(E_INVALIDARG);
    }
    let mips = u16::try_from(desc.mips).map_err(|_| E_INVALIDARG)?;
    let slices = u16::try_from(desc.slices).map_err(|_| E_INVALIDARG)?;
    Plane::compute(&Desc {
        dimension: 3,
        alignment: 0,
        width: u64::from(desc.width),
        height: desc.height,
        slices,
        mips,
        format: desc.format,
        samples: 1,
        quality: 0,
        layout: 256 + desc.swizzle,
        flags: 0,
    })
}

/// # Safety
/// Non-null pointers must reference a readable descriptor and a disjoint,
/// writable layout. Unsupported descriptor combinations return an error.
pub(super) unsafe extern "system" fn compute_texture_2d(desc: *const Texture2DDesc, out: *mut Layout) -> i32 {
    checked(
        "XGComputeTexture2DLayout",
        || format!("desc = {}", unsafe { show(desc) }),
        || {
            let _guard = library::Guard::acquire();
            if desc.is_null() || out.is_null() {
                return E_INVALIDARG;
            }
            library::initialize();
            // SAFETY: `desc` was checked non-null and is the caller's readable descriptor (the contract).
            let plane = match texture_2d_plane(unsafe { &*desc }) {
                Ok(plane) => plane,
                Err(hr) => return hr,
            };
            // SAFETY: `out` was checked non-null and is a writable layout disjoint from the descriptor, as
            // `write_texture_layout` requires.
            unsafe { write_texture_layout(out, plane, 3) };
            S_OK
        },
    )
}

/// # Safety
/// Non-null pointers must reference a readable descriptor and a disjoint,
/// writable output pointer. Release a successful object through slot 1.
pub(super) unsafe extern "system" fn create_texture_2d(desc: *const Texture2DDesc, out: *mut *mut Computer) -> i32 {
    checked(
        "XGCreateTexture2DComputer",
        || format!("desc = {}", unsafe { show(desc) }),
        || {
            let _guard = library::Guard::acquire();
            if desc.is_null() || out.is_null() {
                return E_INVALIDARG;
            }
            // SAFETY: `out` was checked non-null and is writable (the contract).
            unsafe { out.write(ptr::null_mut()) };
            library::initialize();
            // SAFETY: `desc` was checked non-null and is the caller's readable descriptor (the contract).
            let plane = match texture_2d_plane(unsafe { &*desc }) {
                Ok(plane) => plane,
                Err(hr) => return hr,
            };
            // SAFETY: `desc` is readable and `out` writable, both checked non-null above, as `allocate_computer`
            // requires.
            unsafe {
                let surface = Surface::new(plane, 3, 0, (*desc).misc_flags, library::hardware());
                allocate_computer(surface, descriptor::Image::Typed((*desc).format), out)
            }
        },
    )
}

pub(super) fn texture_1d_plane(desc: &Texture1DDesc) -> Result<Plane, i32> {
    // Native controls establish this linear, shader-resource subset only.
    // Xbox 1D textures reject block-compressed formats; do not reuse the 2D
    // implementation for those or for unmeasured usage and swizzle modes.
    if !matches!(desc.usage, 0 | 1 | 3)
        || desc.bind_flags != 8
        || desc.cpu_access != 0
        || desc.misc_flags != 0
        || desc.swizzle != 0
        || desc.mips == 0
        || (70..=84).contains(&desc.format)
        || (94..=99).contains(&desc.format)
    {
        return Err(E_NOTIMPL);
    }
    if !pitch_is_acceptable(desc.pitch, desc.width) {
        return Err(E_INVALIDARG);
    }
    let mips = u16::try_from(desc.mips).map_err(|_| E_INVALIDARG)?;
    let slices = u16::try_from(desc.slices).map_err(|_| E_INVALIDARG)?;
    Plane::compute(&Desc {
        dimension: 3,
        alignment: 0,
        width: u64::from(desc.width),
        height: 1,
        slices,
        mips,
        format: desc.format,
        samples: 1,
        quality: 0,
        layout: 256,
        flags: 0,
    })
}

/// # Safety
/// Non-null pointers must reference a readable descriptor and a disjoint,
/// writable layout. Unsupported descriptor combinations return an error.
pub(super) unsafe extern "system" fn compute_texture_1d(desc: *const Texture1DDesc, out: *mut Layout) -> i32 {
    checked(
        "XGComputeTexture1DLayout",
        || format!("desc = {}", unsafe { show(desc) }),
        || {
            let _guard = library::Guard::acquire();
            if desc.is_null() || out.is_null() {
                return E_INVALIDARG;
            }
            library::initialize();
            // SAFETY: `desc` was checked non-null and is the caller's readable descriptor (the contract).
            let plane = match texture_1d_plane(unsafe { &*desc }) {
                Ok(plane) => plane,
                Err(hr) => return hr,
            };
            // SAFETY: `out` was checked non-null and is a writable layout disjoint from the descriptor, as
            // `write_texture_layout` requires.
            unsafe { write_texture_layout(out, plane, 2) };
            S_OK
        },
    )
}

/// # Safety
/// Non-null pointers must reference a readable descriptor and a disjoint,
/// writable output pointer. Release a successful object through slot 1.
pub(super) unsafe extern "system" fn create_texture_1d(desc: *const Texture1DDesc, out: *mut *mut Computer) -> i32 {
    checked(
        "XGCreateTexture1DComputer",
        || format!("desc = {}", unsafe { show(desc) }),
        || {
            let _guard = library::Guard::acquire();
            if desc.is_null() || out.is_null() {
                return E_INVALIDARG;
            }
            // SAFETY: `out` was checked non-null and is writable (the contract).
            unsafe { out.write(ptr::null_mut()) };
            library::initialize();
            // SAFETY: `desc` was checked non-null and is the caller's readable descriptor (the contract).
            let plane = match texture_1d_plane(unsafe { &*desc }) {
                Ok(plane) => plane,
                Err(hr) => return hr,
            };
            // SAFETY: `desc` is readable and `out` writable, both checked non-null above, as `allocate_computer`
            // requires.
            unsafe {
                let surface = Surface::new(plane, 2, 0, (*desc).misc_flags, library::hardware());
                allocate_computer(surface, descriptor::Image::Typed((*desc).format), out)
            }
        },
    )
}

pub(super) fn texture_3d_plane(desc: &Texture3DDesc) -> Result<Plane, i32> {
    // Linear color volumes and bounded 4 KiB volume layouts.
    if !matches!((desc.usage, desc.swizzle), (0 | 1 | 3, 0) | (0 | 1, 5))
        || desc.bind_flags != 8
        || desc.cpu_access != 0
        || desc.misc_flags != 0
        || desc.mips == 0
        || (desc.swizzle == 0 && matches!(desc.format, 70..=84 | 94..=99))
    {
        return Err(E_NOTIMPL);
    }
    if !pitch_is_acceptable(desc.pitch, desc.width) {
        return Err(E_INVALIDARG);
    }
    Plane::compute_volume(desc.width, desc.height, desc.depth, desc.mips, desc.format, desc.swizzle)
}

/// # Safety
/// Non-null pointers must reference a readable descriptor and a disjoint,
/// writable layout. Unsupported descriptor combinations return an error.
pub(super) unsafe extern "system" fn compute_texture_3d(desc: *const Texture3DDesc, out: *mut Layout) -> i32 {
    checked(
        "XGComputeTexture3DLayout",
        || format!("desc = {}", unsafe { show(desc) }),
        || {
            let _guard = library::Guard::acquire();
            if desc.is_null() || out.is_null() {
                return E_INVALIDARG;
            }
            library::initialize();
            // SAFETY: `desc` was checked non-null and is the caller's readable descriptor (the contract).
            let plane = match texture_3d_plane(unsafe { &*desc }) {
                Ok(plane) => plane,
                Err(hr) => return hr,
            };
            // SAFETY: `out` was checked non-null and is a writable layout disjoint from the descriptor, as
            // `write_texture_layout` requires.
            unsafe { write_texture_layout(out, plane, 4) };
            S_OK
        },
    )
}

/// # Safety
/// Non-null pointers must reference a readable descriptor and a disjoint,
/// writable output pointer. Release a successful object through slot 1.
pub(super) unsafe extern "system" fn create_texture_3d(desc: *const Texture3DDesc, out: *mut *mut Computer) -> i32 {
    checked(
        "XGCreateTexture3DComputer",
        || format!("desc = {}", unsafe { show(desc) }),
        || {
            let _guard = library::Guard::acquire();
            if desc.is_null() || out.is_null() {
                return E_INVALIDARG;
            }
            // SAFETY: `out` was checked non-null and is writable (the contract).
            unsafe { out.write(ptr::null_mut()) };
            library::initialize();
            // SAFETY: `desc` was checked non-null and is the caller's readable descriptor (the contract).
            let plane = match texture_3d_plane(unsafe { &*desc }) {
                Ok(plane) => plane,
                Err(hr) => return hr,
            };
            // SAFETY: `desc` is readable and `out` writable, both checked non-null above, as `allocate_computer`
            // requires.
            unsafe {
                let surface = Surface::new(plane, 4, 0, (*desc).misc_flags, library::hardware());
                allocate_computer(surface, descriptor::Image::Typed((*desc).format), out)
            }
        },
    )
}
