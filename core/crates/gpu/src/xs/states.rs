//! Console values that differ from the PC's in enums both have, mapped onto the host's (facts note,
//! section 5). Pure functions, tested on every platform.

use crate::formats::xg_layout::{DepthStencil, Desc, Hardware, Surface};

/// The console's `PRESENT` resource state (the PC's is 0, which is also `COMMON`).
pub const STATE_PRESENT: u32 = 0x0010_0000;
/// Console-only "preserve" bits (compression, DCC, expanded planes): hints for the console's
/// metadata, which the host has no equivalent of.
const STATE_CONSOLE_ONLY: u32 = 0x7e00_0000;

/// A console resource state as the host's.
pub fn host_state(console: u32) -> u32 {
    console & !STATE_CONSOLE_ONLY & !STATE_PRESENT
}

/// States a translated shader reaches a buffer in: vertex and constant buffers, unordered access
/// and both shader-resource states. Translated shaders read and write buffers as raw views of
/// title memory, vertex fetch and constant buffers included.
const SHADER_STATES: u32 = 0x1 | 0x8 | 0x40 | 0x80;
const UNORDERED_ACCESS: u32 = 0x8;

/// A console resource state as the host's, for a buffer translated shaders can write: whatever
/// shaders alone use it for becomes `UNORDERED_ACCESS`, because a translated program reads a
/// buffer through its write view wherever it has one (the binding contract), and a host buffer
/// read through a UAV has to be in that state. A state that also names a fixed-function use
/// (index buffer, indirect arguments, copies, stream output) keeps that use and drops the shader
/// states; [`shared_with_fixed_function`] says when.
pub fn host_buffer_state(console: u32) -> u32 {
    let s = host_state(console);
    match (s & SHADER_STATES != 0, s & !SHADER_STATES != 0) {
        (true, false) => UNORDERED_ACCESS,
        (true, true) => s & !SHADER_STATES,
        _ => s,
    }
}

/// The host state a resource is made in from the console's: [`host_buffer_state`] for a buffer
/// that takes unordered access, [`host_state`] for any other resource that does, and
/// [`host_state_without_uav`] for one that doesn't.
#[cfg(windows)]
pub fn initial_state(console: u32, buffer: bool, host: &windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC) -> u32 {
    let uav = host.Flags.contains(windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    match (buffer, uav) {
        (true, true) => host_buffer_state(console),
        (false, true) => host_state(console),
        _ => host_state_without_uav(console),
    }
}

/// [`host_state`] for a resource the host made without unordered access (a depth target shaders also write,
/// [`host_resource_flags`]): it can't be in `UNORDERED_ACCESS`, so that state is dropped.
pub fn host_state_without_uav(console: u32) -> u32 {
    host_state(console) & !UNORDERED_ACCESS
}

/// Whether a writable buffer's console state names shader access and a fixed-function use at once,
/// which the host can't hold together: shaders then reach it through a view its state doesn't allow.
pub fn shared_with_fixed_function(console: u32) -> bool {
    let s = host_state(console);
    s & SHADER_STATES != 0 && s & !SHADER_STATES != 0
}

/// The console-only barrier flag that asks not to flush the pipeline: the host decides that itself.
const BARRIER_PREVENT_PIPELINE_FLUSH: u32 = 0x1_0000;

pub fn host_barrier_flags(console: u32) -> u32 {
    console & !BARRIER_PREVENT_PIPELINE_FLUSH
}

/// Resource flags both have keep their bits (render target, depth, UAV, deny shader resource,
/// cross-adapter, simultaneous access); the console's acceleration-structure bit (0x80) is the
/// host's 0x100; the rest (compression and buffer-use hints) are the console's own. A depth target
/// shaders also write ([`depth_written_by_shaders`]) keeps depth and loses unordered access, which the host
/// can't give a depth target: its write views are null.
pub fn host_resource_flags(console: u32) -> u32 {
    let mut common = console & 0x3f;
    if depth_written_by_shaders(console) {
        common &= !FLAG_UNORDERED_ACCESS;
    }
    if console & 0x80 != 0 { common | 0x100 } else { common }
}

/// Whether console resource flags ask for a depth target that shaders also write through UAVs.
pub fn depth_written_by_shaders(console: u32) -> bool {
    console & (FLAG_DEPTH_STENCIL | FLAG_UNORDERED_ACCESS) == FLAG_DEPTH_STENCIL | FLAG_UNORDERED_ACCESS
}

const FLAG_DEPTH_STENCIL: u32 = 0x2;
const FLAG_UNORDERED_ACCESS: u32 = 0x4;

/// Host resource flags with unordered access added wherever the host takes it, so a descriptor's
/// write view is a real UAV (the binding contract): every GPU-only buffer, and a single-sample
/// texture that isn't a depth target in a format the host writes through typed UAVs.
pub fn with_unordered_access(host_flags: u32, buffer: bool, samples: u32, format_takes_uav: bool) -> u32 {
    if host_flags & FLAG_DEPTH_STENCIL != 0 || samples > 1 || !(buffer || format_takes_uav) {
        host_flags
    } else {
        host_flags | FLAG_UNORDERED_ACCESS
    }
}

/// The console's texture layouts 0x100-0x11F name a swizzle mode; the host picks its own layout
/// for those (`UNKNOWN`). The PC's own values pass.
pub fn host_texture_layout(console: u32) -> u32 {
    if console & 0x100 != 0 { 0 } else { console }
}

/// What `GetCustomHeapProperties` answers for heap type `kind`, as (CPU page property, memory
/// pool): the console is a cache-coherent UMA machine, so every heap is in the one pool (L0), the
/// default heap without CPU access and upload and readback write-back, as D3D12 answers on such an
/// adapter. `None` for a type that isn't one of the three.
pub fn custom_heap_properties(kind: u32) -> Option<(u32, u32)> {
    const NOT_AVAILABLE: u32 = 1;
    const WRITE_BACK: u32 = 3;
    const L0: u32 = 1;
    match kind {
        1 => Some((NOT_AVAILABLE, L0)),
        2 | 3 => Some((WRITE_BACK, L0)),
        _ => None,
    }
}

/// The reads a compute queue may hold: vertex and constant buffer, non-pixel shader resource,
/// indirect argument and copy source.
const COMPUTE_READ: u32 = 0x1 | 0x40 | 0x200 | 0x800;
/// Every read: `D3D12_RESOURCE_STATE_GENERIC_READ`.
pub const GENERIC_READ: u32 = 0xac3;

/// The resource state a resource created in barrier layout `layout` starts in, for the
/// layout-based creation methods: the read and write states each layout allows; queue-specific
/// layouts as their plain ones, except that the compute queue's hold only the reads a compute
/// queue may (its shader resource no pixel shader read, its generic read [`COMPUTE_READ`]); the
/// console's generic read (32), which both queues reach, as `COMMON`, which each queue's reads
/// promote from; and `UNDEFINED`, `COMMON`, `PRESENT` (the PC's 0 and the console's 31) and
/// video layouts as `COMMON`.
pub fn state_of_layout(layout: u32) -> u32 {
    const SHADER_RESOURCE: u32 = 0x40 | 0x80;
    let plain = match layout {
        18..=23 => layout - 18,
        24..=29 => layout - 24,
        _ => layout,
    };
    match (layout, plain) {
        (24..=29, 1) => COMPUTE_READ,
        (24..=29, 3) => 0x40,
        (18..=29, 0) => 0,
        (18..=29, 1) => GENERIC_READ,
        (18..=29, 2) => 0x8,
        (18..=29, 3) => SHADER_RESOURCE,
        (18..=29, 4) => 0x800,
        (18..=29, 5) => 0x400,
        (_, 1) => GENERIC_READ,
        (_, 2) => 0x4,
        (_, 3) => 0x8,
        (_, 4) => 0x10,
        (_, 5) => 0x20,
        (_, 6) => SHADER_RESOURCE,
        (_, 7) => 0x800,
        (_, 8) => 0x400,
        (_, 9) => 0x2000,
        (_, 10) => 0x1000,
        (_, 11) => 0x0100_0000,
        _ => 0,
    }
}

/// A texture as the console's driver lays it out: as `xg_xs` does for the same description on
/// the Series S (`Lockhart`). A mip count of 0 is the whole chain, as D3D12 reads it.
///
/// # Errors
///
/// The layout library's refusal: `E_NOTIMPL` for a family nobody checked against the console,
/// `E_INVALIDARG` for one the console refuses.
pub fn texture_surface(mut desc: Desc) -> Result<Surface, i32> {
    if desc.mips == 0 {
        let depth = if desc.dimension == 4 { u64::from(desc.slices) } else { 1 };
        let extent = desc.width.max(desc.height.into()).max(depth).max(1);
        desc.mips = (extent.ilog2() + 1) as u16;
    }
    Surface::from_desc(&desc, Hardware::Lockhart)
}

/// A depth-stencil texture's size and alignment in title memory when [`texture_surface`] has no
/// layout for it: its depth plane, stencil plane and HTILE as the console keeps them apart, where
/// the host packs depth and stencil into one wider format (8 bytes a texel for a 32-bit depth with
/// stencil). None for any other texture.
pub fn depth_stencil_size(desc: Desc) -> Option<(u64, u64)> {
    let planes = DepthStencil::size_only(&desc).ok()?;
    Some((planes.size().next_multiple_of(0x1_0000), 0x1_0000))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texture(dimension: u32, width: u64, height: u32, slices: u16, mips: u16) -> Desc {
        Desc { dimension, alignment: 0, width, height, slices, mips, format: 28, samples: 1, quality: 0, layout: 0, flags: 0 }
    }

    #[test]
    fn a_texture_with_no_mip_count_has_the_whole_chain() {
        let whole = texture_surface(texture(3, 256, 64, 1, 0)).unwrap();
        assert_eq!(whole.size(), texture_surface(texture(3, 256, 64, 1, 9)).unwrap().size());
        assert!(whole.size() > texture_surface(texture(3, 256, 64, 1, 1)).unwrap().size());
        let volume = |mips| texture_surface(Desc { layout: 261, ..texture(4, 64, 32, 16, mips) }).unwrap().size();
        assert_eq!(volume(0), volume(7));
        assert_eq!(whole.alignment(), Surface::from_desc(&texture(3, 256, 64, 1, 9), Hardware::Lockhart).unwrap().alignment());
    }

    #[test]
    fn depth_stencil_textures_take_their_planes_size_not_a_packed_format() {
        let depth = |width, height, format, flags| {
            depth_stencil_size(Desc {
                dimension: 3,
                alignment: 0,
                width,
                height,
                slices: 1,
                mips: 1,
                format,
                samples: 1,
                quality: 0,
                layout: 0,
                flags,
            })
        };
        let texture_compatible = 0x80_0002;
        assert_eq!(depth(1280, 720, 19, texture_compatible), Some((0x4d_0000, 0x1_0000)), "depth, stencil and HTILE");
        assert_eq!(depth(1280, 720, 19, 0x8030_0006), Some((0x4b_0000, 0x1_0000)), "no HTILE");
        assert_eq!(depth(3840, 2160, 19, 0x180_0002), Some((0x291_0000, 0x1_0000)));
        assert_eq!(depth(1280, 720, 40, texture_compatible), Some((0x3e_0000, 0x1_0000)), "no stencil");
        assert_eq!(depth(1280, 720, 118, texture_compatible), Some((0x2f_0000, 0x1_0000)), "16-bit depth with stencil");
        assert_eq!(depth(1280, 720, 28, texture_compatible), None, "not a depth format");
        assert_eq!(depth(1280, 720, 19, 0x1), None, "not a depth-stencil texture");
    }

    #[test]
    fn layouts_start_in_the_states_they_allow() {
        assert_eq!(state_of_layout(u32::MAX), 0);
        assert_eq!(state_of_layout(0), 0);
        assert_eq!(state_of_layout(2), 0x4);
        assert_eq!(state_of_layout(4), 0x10);
        assert_eq!(state_of_layout(6), 0xc0);
        assert_eq!(state_of_layout(8), 0x400);
        assert_eq!(state_of_layout(18), 0);
        assert_eq!(state_of_layout(20), 0x8);
        assert_eq!(state_of_layout(27), 0x40, "the compute queue's shader resource");
        assert_eq!(state_of_layout(29), 0x400);
        assert_eq!(state_of_layout(30), 0);
        assert_eq!(state_of_layout(31), 0, "the console's PRESENT");
        assert_eq!(state_of_layout(32), 0, "the console's generic read, which both queues reach");
        assert_eq!(state_of_layout(19), 0xac3);
        assert_eq!(state_of_layout(25), 0xa41, "the compute queue's generic read");
        assert_eq!(state_of_layout(0x40), 0);
    }

    #[test]
    fn states_drop_what_only_the_console_has() {
        assert_eq!(host_state(STATE_PRESENT), 0);
        assert_eq!(host_state(0x8c3), 0x8c3, "the console's generic read is a valid host read set");
        assert_eq!(host_state(0x4 | 0x1000_0000), 0x4, "render target, compressed color preserved");
        assert_eq!(host_state(0x400), 0x400);
        assert_eq!(host_state(0x0100_0000), 0x0100_0000, "shading-rate source is shared");
    }

    #[test]
    fn writable_buffers_are_in_unordered_access_for_every_shader_use() {
        assert_eq!(host_buffer_state(0x40), 0x8, "non-pixel shader resource");
        assert_eq!(host_buffer_state(0xc0), 0x8, "both shader-resource states");
        assert_eq!(host_buffer_state(0x1), 0x8, "vertex and constant buffer");
        assert_eq!(host_buffer_state(0x8), 0x8);
        assert_eq!(host_buffer_state(0x400), 0x400, "copy destination");
        assert_eq!(host_buffer_state(0x800), 0x800);
        assert_eq!(host_buffer_state(0x2), 0x2, "index buffer");
        assert_eq!(host_buffer_state(0), 0, "common");
        assert_eq!(host_buffer_state(STATE_PRESENT | 0x40), 0x8);
        assert_eq!(host_buffer_state(0xac3), 0xa02, "generic read keeps index, indirect and copy source");
        assert!(shared_with_fixed_function(0xac3));
        assert!(shared_with_fixed_function(0x240));
        assert!(!shared_with_fixed_function(0xc0));
        assert!(!shared_with_fixed_function(0x800));
    }

    #[test]
    fn barrier_flags_and_resource_flags() {
        assert_eq!(host_barrier_flags(0x1_0001), 1);
        assert_eq!(host_resource_flags(0x1 | 0x4 | 0x40_0000), 0x5);
        assert_eq!(host_resource_flags(0x80), 0x100);
        assert_eq!(host_resource_flags(0x8030_0006), 0x2, "a depth target shaders write keeps depth, not unordered access");
        assert!(depth_written_by_shaders(0x8030_0006) && !depth_written_by_shaders(0x2) && !depth_written_by_shaders(0x5));
        assert_eq!(host_state_without_uav(0x8 | 0x10), 0x10, "depth write kept, unordered access dropped");
        assert_eq!(host_state_without_uav(0x8), 0, "common");
        assert_eq!(host_texture_layout(0x108), 0);
        assert_eq!(host_texture_layout(1), 1);
    }

    #[test]
    fn heap_types_have_the_properties_of_a_coherent_uma_machine() {
        assert_eq!(custom_heap_properties(1), Some((1, 1)), "default: no CPU access");
        assert_eq!(custom_heap_properties(2), Some((3, 1)), "upload");
        assert_eq!(custom_heap_properties(3), Some((3, 1)), "readback");
        assert_eq!(custom_heap_properties(4), None, "custom isn't asked about");
        assert_eq!(custom_heap_properties(0), None);
    }

    #[test]
    fn unordered_access_is_added_where_the_host_takes_it() {
        assert_eq!(with_unordered_access(0, true, 1, false), 0x4, "a GPU-only buffer");
        assert_eq!(with_unordered_access(0x1, false, 1, true), 0x5, "a render target in a UAV format");
        assert_eq!(with_unordered_access(0x1, false, 1, false), 0x1, "a format without typed UAVs");
        assert_eq!(with_unordered_access(0x1, false, 4, true), 0x1, "MSAA");
        assert_eq!(with_unordered_access(0x2, false, 1, true), 0x2, "a depth target");
    }
}
