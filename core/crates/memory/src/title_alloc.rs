//! The title's allocator, `XMemAlloc`, for memory a console system component takes from it. The
//! console's d3d12 allocates its own memory through the title's allocation hooks, under the D3D
//! allocator id, and titles count on it: a title hands a descriptor heap its own block that way.
//! The kernel installs the hooks when a title starts.

use std::sync::OnceLock;

/// The kernel's `XMemAlloc` and `XMemFree`, which call the title's hooks when it has them.
#[derive(Clone, Copy)]
pub struct Hooks {
    pub alloc: fn(size: usize, attributes: u64) -> u64,
    pub free: fn(address: u64, attributes: u64),
}

static HOOKS: OnceLock<Hooks> = OnceLock::new();

/// Sets the hooks, once for the process; later calls are ignored.
pub fn install(hooks: Hooks) {
    let _ = HOOKS.set(hooks);
}

/// A block from the title's allocator, given back with the attributes it was taken with when
/// dropped.
pub struct Block {
    base: u64,
    attributes: u64,
}

impl Block {
    pub fn base(&self) -> u64 {
        self.base
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        if let Some(hooks) = HOOKS.get() {
            (hooks.free)(self.base, self.attributes);
        }
    }
}

/// `size` bytes from the title's allocator, or none with no title or when it refuses.
pub fn alloc(size: usize, attributes: u64) -> Option<Block> {
    let hooks = HOOKS.get()?;
    let base = (hooks.alloc)(size, attributes);
    (base != 0).then_some(Block { base, attributes })
}

/// The D3D allocator id (`eXALLOCAllocatorId_D3D`).
pub const ALLOCATOR_D3D: u8 = 128;

/// The console's memory types (`XALLOC_MEMTYPE_*`) a system component asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MemoryType {
    HeapCacheable = 0,
    GraphicsWriteCombine = 1,
    GraphicsGpuUncached = 0xa,
}

/// The page size field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Pages {
    K4 = 0,
    K64 = 1,
    M2 = 2,
}

impl Pages {
    /// The pages the console's d3d12 takes resource and heap memory in: 2 MiB pages for 2 MiB and
    /// more, else 64 KiB pages.
    pub fn for_graphics(bytes: u64) -> Pages {
        if bytes >= 2 << 20 { Pages::M2 } else { Pages::K64 }
    }
}

/// An `XALLOC_ATTRIBUTES` value: object type (14 bits), page size (2), allocator id (8), alignment
/// as a power of two (5, 0 for the default), memory type (4), and the 32-bit address bit.
pub fn attributes(object_type: u16, pages: Pages, allocator: u8, alignment_log2: u8, memory: MemoryType, address_32bit: bool) -> u64 {
    u64::from(object_type & 0x3fff)
        | (pages as u64) << 14
        | u64::from(allocator) << 16
        | u64::from(alignment_log2 & 0x1f) << 24
        | (memory as u64) << 29
        | u64::from(address_32bit) << 33
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fields land where the console's attributes keep them: what a title's hooks test.
    #[test]
    fn attributes_put_each_field_in_its_bits() {
        let a = attributes(4, Pages::K64, ALLOCATOR_D3D, 16, MemoryType::GraphicsWriteCombine, true);
        assert_eq!(a & 0x3fff, 4, "object type");
        assert_eq!((a >> 14) & 3, 1, "64 KiB pages");
        assert_eq!((a >> 16) & 0xff, 128, "D3D");
        assert_eq!((a >> 24) & 0x1f, 16, "64 KiB alignment");
        assert_eq!((a >> 29) & 0xf, 1, "write-combined graphics memory");
        assert_eq!(a >> 33, 1, "below 4 GiB");
        assert_eq!(attributes(0, Pages::M2, ALLOCATOR_D3D, 0, MemoryType::HeapCacheable, false) & 0xc000, 0x8000, "2 MiB pages");
        assert_eq!(attributes(0, Pages::K4, 0, 0, MemoryType::GraphicsGpuUncached, false) & 0x1_e000_0000, 0x1_4000_0000);
    }

    #[test]
    fn graphics_memory_takes_2_mib_pages_from_2_mib() {
        assert_eq!(Pages::for_graphics(0x10000), Pages::K64);
        assert_eq!(Pages::for_graphics(0x1f_ffff), Pages::K64);
        assert_eq!(Pages::for_graphics(0x20_0000), Pages::M2);
        assert_eq!(Pages::for_graphics(0x2008000), Pages::M2);
    }
}
