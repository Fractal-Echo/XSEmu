// Ported from TuxBox (https://github.com/brcly/TuxBox) at c1139ab, `runtime/xg/src/lib.rs`,
// licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0).
// Changed for XSEmu on 2026-12-03: HRESULTs and paths for the Core; module docs, `exports()` for
// the kernel instead of DLL export attributes, failure logging under `gpu.log_failures` and the
// title-graphics owner scope (`checked`), the computer holding a `Surface`.
// Part of XSEmu, GPL-3.0-or-later; see THIRD_PARTY.md.
//! The console's `xg_xs` library: texture and buffer layouts and the texture address computer
//! (`CTextureAddressComputer`), as the console computes them for Series S (hardware version 4) by
//! default. The layout math is [`crate::formats::xg_layout`]; this module holds the 27 exports,
//! their description rules and the computer object. A description family nobody has checked
//! against the console's library is refused with `E_NOTIMPL` or `E_INVALIDARG`, never guessed.
//! Plain Rust: the exports are `extern "system"` functions the kernel binds through [`exports`].

mod addressing;
mod computer;
mod swizzle;
mod textures;
use addressing::coordinates;
use addressing::element_offset;
use computer::allocate_computer;
use computer::create_inner;

mod copies;
mod dcc;
mod descriptor;
mod library;
mod tiling;

#[cfg(test)]
mod tests;
#[cfg(test)]
#[path = "tests/vtable.rs"]
mod vtable_tests;

use crate::formats::xg_layout::{Desc, Layout, Plane, Surface, SwizzlePatternInfo};
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};
use std::alloc::{Layout as Allocation, alloc};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::xs::Export;
use crate::xs::com::{E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, S_OK};

/// Passes back what `body` returns, logging a failing result the first time `site` returns it
/// (`gpu.log_failures`) with `inputs`, which never reads the title's output buffers.
/// The heap work of every export and method is the title's graphics memory.
fn checked(site: &'static str, inputs: impl FnOnce() -> String, body: impl FnOnce() -> i32) -> i32 {
    let _scope = owner_scope(Owner::TitleGraphics);
    crate::xs::failures::failed_in("xg_xs", body(), site, inputs)
}

/// An input record for a failure log: `null`, or its fields.
///
/// # Safety
///
/// `p` is null or readable: each caller passes the input its export's contract says is.
unsafe fn show<T: Copy + core::fmt::Debug>(p: *const T) -> String {
    // SAFETY: null or readable (the contract); read unaligned as titles may pack it.
    unsafe { p.as_ref().map_or_else(|| "null".to_owned(), |_| format!("{:?}", p.read_unaligned())) }
}

/// The 27 functions of the console's `xg_xs`, by name. Each is implemented or refuses honestly.
pub fn exports() -> Vec<Export> {
    let f = |name, address: usize| Export { module: "xg_xs", name, address: address as u64 };
    vec![
        f("XGComputeBufferLayout", compute_buffer_layout as *const () as usize),
        f("XGComputeOptimalDepthStencilSwizzleMode", swizzle::optimal_depth_swizzle as *const () as usize),
        f("XGComputeOptimalSwizzleMode", swizzle::optimal_swizzle_mode as *const () as usize),
        f("XGComputeTexture1DLayout", textures::compute_texture_1d as *const () as usize),
        f("XGComputeTexture2DLayout", textures::compute_texture_2d as *const () as usize),
        f("XGComputeTexture3DLayout", textures::compute_texture_3d as *const () as usize),
        f("XGComputeTileShape", swizzle::compute_tile_shape as *const () as usize),
        f("XGCreateBVHComputer", create_bvh_computer_cpu as *const () as usize),
        f("XGCreateBVHComputer2", create_bvh_computer as *const () as usize),
        f("XGCreateTexture1DComputer", textures::create_texture_1d as *const () as usize),
        f("XGCreateTexture2DComputer", textures::create_texture_2d as *const () as usize),
        f("XGCreateTexture3DComputer", textures::create_texture_3d as *const () as usize),
        f("XGCreateTextureComputer", create as *const () as usize),
        f("XGCreateTextureComputerFromDescriptor", descriptor::from_descriptor as *const () as usize),
        f("XGDecodeDCC", dcc::decode as *const () as usize),
        f("XGDecodeDCCSurface", decode_dcc_surface as *const () as usize),
        f("XGEnableExclusiveLocking", library::enable as *const () as usize),
        f("XGEncodeDCC", dcc::encode as *const () as usize),
        f("XGEnterExclusiveLock", library::enter as *const () as usize),
        f("XGInitializeLibrary", library::initialize as *const () as usize),
        f("XGLeaveExclusiveLock", library::leave as *const () as usize),
        f("XGSetHardwareVersion", library::set_hardware_version as *const () as usize),
        f("XGShuffleTextureBufferForDirectStorage", shuffle_texture_buffer as *const () as usize),
        f("XGSuggestSwizzleMode", swizzle::suggest_swizzle as *const () as usize),
        f("XGTerminateLibrary", library::terminate as *const () as usize),
        f("XGValidateDepthStencilSwizzleMode", swizzle::validate_depth_stencil_swizzle as *const () as usize),
        f("XGValidateDescriptor", validate_descriptor as *const () as usize),
    ]
}

/// The layout computer object XG gives a title.
#[repr(C)]
pub struct Computer {
    methods: &'static Methods,
    refs: AtomicU32,
    surface: Surface,
    image: descriptor::Image,
}

/// Buffer layout descriptor consumed by the Xbox XG library. This is the
/// 24-byte `XG_BUFFER_DESC` of the 26100 SDK.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BufferDesc {
    byte_width: u32,
    usage: u32,
    bind_flags: u32,
    cpu_access: u32,
    misc_flags: u32,
    structure_byte_stride: u32,
}

/// Tile dimensions of a tiled resource.
#[repr(C)]
pub struct TileShape {
    width: u32,
    height: u32,
    depth: u32,
}

fn has_stencil(format: u32) -> bool {
    matches!(format, 19 | 20 | 22 | 44 | 45 | 47 | 62 | 118 | 119 | 120)
}

/// Compute a buffer's linear allocation layout.
///
/// # Safety
/// Valid non-null pointers must refer to a readable descriptor and a writable,
/// disjoint `Layout`, respectively.
pub(super) unsafe extern "system" fn compute_buffer_layout(desc: *const BufferDesc, out: *mut Layout) -> i32 {
    checked(
        "XGComputeBufferLayout",
        || format!("desc = {}", unsafe { show(desc) }),
        || {
            if desc.is_null() || out.is_null() {
                return E_INVALIDARG;
            }
            // SAFETY: checked non-null above; a readable descriptor per the contract.
            let desc = unsafe { &*desc };
            if desc.byte_width == 0
                || desc.bind_flags & 0xffff_f900 != 0
                || desc.misc_flags & 0xf385_6d0a != 0
                || (desc.misc_flags & 0x0400_0000 != 0 && desc.byte_width & 0xffff != 0)
            {
                return E_INVALIDARG;
            }
            // SAFETY: `out` was checked non-null and is a writable `Layout` (the contract); zeroing it first gives
            // every field a defined value.
            unsafe {
                out.write_bytes(0, 1);
                (*out).bytes = u64::from(desc.byte_width);
                (*out).alignment = if desc.misc_flags & 0x0c00_0000 != 0 { 65536 } else { 4 };
                (*out).mips = 1;
                (*out).dimension = 1;
            }
            S_OK
        },
    )
}

#[repr(C)]
struct Methods {
    add_ref: unsafe extern "system" fn(*mut Computer) -> u32,
    release: unsafe extern "system" fn(*mut Computer) -> u32,
    layout: unsafe extern "system" fn(&Computer, *mut Layout) -> i32,
    bytes: extern "system" fn(&Computer) -> u64,
    alignment: extern "system" fn(&Computer) -> u64,
    mip_offset: extern "system" fn(&Computer, u32, u32) -> u64,
    offset: unsafe extern "system" fn(&Computer, u32, u32, u64, u32, u32, u32, *mut u32) -> u64,
    coordinate: unsafe extern "system" fn(&Computer, u64, *mut u32, *mut u32, *mut u64, *mut u32, *mut u32, *mut u32) -> i32,
    copy_into: unsafe extern "system" fn(&Computer, *mut u8, u32, u32, *const u8, u32, u32) -> i32,
    copy_from: unsafe extern "system" fn(&Computer, *mut u8, u32, u32, u32, *const u8, u32, u32) -> i32,
    resource_tiling: unsafe extern "system" fn(
        &Computer,
        *mut u32,
        *mut tiling::PackedMips,
        *mut TileShape,
        *mut u32,
        u32,
        *mut tiling::SubresourceTiling,
    ) -> i32,
    image_descriptor: unsafe extern "system" fn(&Computer, u32, *mut [u32; 8]) -> i32,
    is_sparse: extern "system" fn(&Computer) -> u8,
    swizzle_pattern: unsafe extern "system" fn(&Computer, u32, *mut SwizzlePatternInfo) -> i32,
}

static METHODS: Methods = Methods {
    add_ref,
    release,
    layout: get_layout,
    bytes: resource_bytes,
    alignment: resource_alignment,
    mip_offset,
    offset: element_offset,
    coordinate: coordinates,
    copy_into: copies::into,
    copy_from: copies::from,
    resource_tiling: tiling::resource_tiling,
    image_descriptor: descriptor::get,
    is_sparse: tiling::is_sparse,
    swizzle_pattern,
};

/// # Safety
///
/// `this` must be a computer this library made, with a reference the caller
/// holds.
unsafe extern "system" fn add_ref(this: *mut Computer) -> u32 {
    // SAFETY: `this` is a computer this library allocated, alive while the caller holds a reference.
    unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

/// # Safety
///
/// As for `add_ref`; the caller gives up that reference.
unsafe extern "system" fn release(this: *mut Computer) -> u32 {
    // SAFETY: as above.
    let left = unsafe { (*this).refs.fetch_sub(1, Ordering::AcqRel) } - 1;
    if left == 0 {
        // The final owner reclaims the global allocation made by the factory.
        // SAFETY: the last reference is gone, so nothing else uses the object. `allocate_computer`
        // made it with the global allocator and `Layout::new::<Computer>()`, which is what
        // `Box::from_raw` frees with.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

extern "system" fn resource_bytes(this: &Computer) -> u64 {
    this.surface.size()
}

extern "system" fn resource_alignment(this: &Computer) -> u64 {
    this.surface.alignment()
}

extern "system" fn mip_offset(this: &Computer, plane: u32, level: u32) -> u64 {
    this.surface.mip_offset(plane, level).unwrap_or(u64::MAX)
}

/// # Safety
/// A non-null `out` points to a writable pattern record.
unsafe extern "system" fn swizzle_pattern(this: &Computer, plane: u32, out: *mut SwizzlePatternInfo) -> i32 {
    checked(
        "CTextureAddressComputer::GetSwizzlePatternInfo",
        || format!("plane = {plane}"),
        || {
            if out.is_null() {
                return E_INVALIDARG;
            }
            match this.surface.swizzle_pattern(plane) {
                Ok(info) => {
                    // SAFETY: `out` was checked non-null and is the caller's writable output.
                    unsafe { out.write_unaligned(info) };
                    S_OK
                }
                Err(hr) => hr,
            }
        },
    )
}

/// # Safety
///
/// `out` must be null or a writable `Layout`, disjoint from `this`.
unsafe extern "system" fn get_layout(this: &Computer, out: *mut Layout) -> i32 {
    checked("CTextureAddressComputer::GetResourceLayout", String::new, || {
        if out.is_null() {
            return E_POINTER;
        }
        // The guest supplies one complete layout. Inactive planes and reserved
        // fields have a defined zero representation, irrespective of prior contents.
        // SAFETY: `out` was checked non-null and is the caller's writable layout (the contract).
        unsafe { out.write_unaligned(this.surface.layout()) };
        S_OK
    })
}

/// # Safety
/// `out` points to a writable `Layout`.
unsafe fn write_texture_layout(out: *mut Layout, plane: Plane, dimension: u32) {
    // SAFETY: `out` is a writable `Layout` (the contract).
    unsafe { out.write_unaligned(Layout::of_plane(plane, dimension)) };
}

/// Xbox-specific 2D texture descriptor, distinct from a D3D12 resource desc.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Texture2DDesc {
    width: u32,
    height: u32,
    mips: u32,
    slices: u32,
    format: u32,
    samples: u32,
    quality: u32,
    usage: u32,
    bind_flags: u32,
    cpu_access: u32,
    misc_flags: u32,
    swizzle: u32,
    pitch: u32,
}

/// Xbox-specific 1D texture descriptor. It differs from the D3D12 descriptor.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Texture1DDesc {
    width: u32,
    mips: u32,
    slices: u32,
    format: u32,
    usage: u32,
    bind_flags: u32,
    cpu_access: u32,
    misc_flags: u32,
    swizzle: u32,
    pitch: u32,
}

/// Xbox-specific 3D texture descriptor.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Texture3DDesc {
    width: u32,
    height: u32,
    depth: u32,
    mips: u32,
    format: u32,
    usage: u32,
    bind_flags: u32,
    cpu_access: u32,
    misc_flags: u32,
    swizzle: u32,
    pitch: u32,
}

/// Returns an owned texture computer for a supported texture descriptor.
///
/// # Safety
/// Non-null inputs must describe a readable x64 resource descriptor and a
/// disjoint writable output pointer. Release the returned object through slot 1.
pub(super) unsafe extern "system" fn create(desc: *const Desc, out: *mut *mut Computer) -> i32 {
    checked(
        "XGCreateTextureComputer",
        || format!("desc = {}", unsafe { show(desc) }),
        || {
            let _guard = library::Guard::acquire();
            // SAFETY: the caller's pointers, under the contract `create_inner` shares with this function.
            unsafe { create_inner(desc, out) }
        },
    )
}

/// Report the optional BVH computer as unavailable until its GPU kernels are supported.
///
/// # Safety
/// A nonnull output must point to a writable interface pointer.
pub unsafe extern "system" fn create_bvh_computer(device: *mut core::ffi::c_void, out: *mut *mut core::ffi::c_void) -> i32 {
    checked(
        "XGCreateBVHComputer2",
        || format!("device = {device:p}"),
        || {
            if out.is_null() {
                return E_POINTER;
            }
            // SAFETY: `out` was checked non-null and is writable.
            unsafe { out.write(core::ptr::null_mut()) };
            if device.is_null() { E_INVALIDARG } else { E_NOTIMPL }
        },
    )
}

/// The CPU BVH computer is not implemented either; clear the output and
/// report the same unavailable status as the device form.
///
/// # Safety
/// A nonnull output must point to a writable interface pointer.
pub unsafe extern "system" fn create_bvh_computer_cpu(out: *mut *mut core::ffi::c_void) -> i32 {
    checked("XGCreateBVHComputer", String::new, || {
        if out.is_null() {
            return E_POINTER;
        }
        // SAFETY: as above.
        unsafe { out.write(core::ptr::null_mut()) };
        E_NOTIMPL
    })
}

/// A surface decode is a DCC operation this provider does not implement.
///
/// # Safety
/// The pointers are only inspected for null; no guest memory is read or written.
pub(super) unsafe extern "system" fn decode_dcc_surface(
    _count: u32,
    _blocks: u32,
    _format: u32,
    _swizzle: u32,
    _options: *const u32,
    _offset: u64,
    _size: u64,
    _source: *const c_void,
    _keys: *const c_void,
    _dest: *mut c_void,
) -> i32 {
    checked("XGDecodeDCCSurface", || format!("count = {_count}, format = {_format}, swizzle = {_swizzle}"), || E_NOTIMPL)
}

/// DirectStorage texture shuffling is not implemented.
///
/// # Safety
/// The pointers are only inspected for null; no guest memory is read or written.
pub(super) unsafe extern "system" fn shuffle_texture_buffer(
    _source: *const c_void,
    _dest: *mut c_void,
    _size: usize,
    _format: u32,
    _mode: *mut u32,
) -> i32 {
    checked("XGShuffleTextureBufferForDirectStorage", || format!("size = {_size}, format = {_format}"), || E_NOTIMPL)
}

/// Descriptor validation is not implemented.
///
/// # Safety
/// The descriptor pointer is only inspected for null.
pub(super) unsafe extern "system" fn validate_descriptor(_count: u32, _descriptor: *const u32, _flags: u32) -> i32 {
    checked("XGValidateDescriptor", || format!("count = {_count}, flags = {_flags:#x}"), || E_NOTIMPL)
}
