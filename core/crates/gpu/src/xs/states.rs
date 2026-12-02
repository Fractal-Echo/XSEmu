//! Console values that differ from the PC's in enums both have, mapped onto the host's (facts note,
//! section 5). Pure functions, tested on every platform.

/// The console's `PRESENT` resource state (the PC's is 0, which is also `COMMON`).
pub const STATE_PRESENT: u32 = 0x0010_0000;
/// Console-only "preserve" bits (compression, DCC, expanded planes): hints for the console's
/// metadata, which the host has no equivalent of.
const STATE_CONSOLE_ONLY: u32 = 0x7e00_0000;

/// A console resource state as the host's.
pub fn host_state(console: u32) -> u32 {
    console & !STATE_CONSOLE_ONLY & !STATE_PRESENT
}

/// The console-only barrier flag that asks not to flush the pipeline: the host decides that itself.
const BARRIER_PREVENT_PIPELINE_FLUSH: u32 = 0x1_0000;

pub fn host_barrier_flags(console: u32) -> u32 {
    console & !BARRIER_PREVENT_PIPELINE_FLUSH
}

/// Resource flags both have keep their bits (render target, depth, UAV, deny shader resource,
/// cross-adapter, simultaneous access); the console's acceleration-structure bit (0x80) is the
/// host's 0x100; the rest (compression and buffer-use hints) are the console's own.
pub fn host_resource_flags(console: u32) -> u32 {
    let common = console & 0x3f;
    if console & 0x80 != 0 { common | 0x100 } else { common }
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

/// The resource state a resource created in barrier layout `layout` starts in, for the
/// layout-based creation methods: the read and write states each layout allows, queue-specific
/// layouts as their plain ones, and `UNDEFINED`, `COMMON`, `PRESENT`, video layouts and the
/// console's own layouts as `COMMON`.
pub fn state_of_layout(layout: u32) -> u32 {
    const GENERIC_READ: u32 = 0xac3;
    const SHADER_RESOURCE: u32 = 0x40 | 0x80;
    let plain = match layout {
        18..=23 => layout - 18,
        24..=29 => layout - 24,
        _ => layout,
    };
    match (layout, plain) {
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

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(state_of_layout(27), 0xc0);
        assert_eq!(state_of_layout(29), 0x400);
        assert_eq!(state_of_layout(30), 0);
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
    fn barrier_flags_and_resource_flags() {
        assert_eq!(host_barrier_flags(0x1_0001), 1);
        assert_eq!(host_resource_flags(0x1 | 0x4 | 0x40_0000), 0x5);
        assert_eq!(host_resource_flags(0x80), 0x100);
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
