//! The xmem ABI as values: `XALLOC_ATTRIBUTES`, the `XMemFlags` of `XMemVirtualAlloc`, the
//! page sizes in its allocation type, and where the default allocator sends a request. Facts from
//! the GDK in our own words: the captain Drive's handoffs/xmem-abi.md.

/// The bits `XMemVirtualAlloc`'s allocation type takes for 2 MiB pages; 64 KiB pages add
/// `MEM_PHYSICAL`.
pub const MEM_2MB_PAGES: u32 = 0x2000_0000;
pub const MEM_PHYSICAL: u32 = 0x40_0000;
pub const MEM_64K_PAGES: u32 = MEM_2MB_PAGES | MEM_PHYSICAL;

/// A console page size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PageSize {
    K4,
    K64,
    M2,
}

impl PageSize {
    pub fn bytes(self) -> u64 {
        match self {
            PageSize::K4 => 0x1000,
            PageSize::K64 => 0x1_0000,
            PageSize::M2 => 0x20_0000,
        }
    }

    /// The page size an allocation type asks for, and the type with those bits taken out.
    pub fn split(allocation_type: u32) -> (PageSize, u32) {
        if allocation_type & MEM_64K_PAGES == MEM_64K_PAGES {
            (PageSize::K64, allocation_type & !MEM_64K_PAGES)
        } else if allocation_type & MEM_2MB_PAGES != 0 {
            (PageSize::M2, allocation_type & !MEM_2MB_PAGES)
        } else {
            (PageSize::K4, allocation_type)
        }
    }

    /// The allocation type bits for this page size.
    pub fn allocation_type(self) -> u32 {
        match self {
            PageSize::K4 => 0,
            PageSize::K64 => MEM_64K_PAGES,
            PageSize::M2 => MEM_2MB_PAGES,
        }
    }
}

/// An `XALLOC_ATTRIBUTES` memory type: what the memory is for, and so its page protection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryType {
    HeapCacheable,
    GraphicsWriteCombine,
    GraphicsWriteCombineGpuReadOnly,
    GraphicsCacheable,
    GraphicsCacheableNonCoherentGpuReadOnly,
    GraphicsCommandBufferWriteCombine,
    GraphicsCommandBufferCacheable,
    PhysicalCacheable,
    PhysicalWriteCombine,
    PhysicalUncached,
    GraphicsGpuUncached,
    GraphicsShaderCacheableNonCoherent,
    GraphicsExecutableWriteCombine,
}

const PAGE_READWRITE: u32 = 0x04;
const PAGE_NOCACHE: u32 = 0x200;
const PAGE_WRITECOMBINE: u32 = 0x400;
const GPU_READONLY: u32 = 0x1000;
const GPU_READWRITE: u32 = 0x2000;
const GPU_EXECUTE_READ: u32 = 0x8000;
const GPU_EXECUTE_READWRITE: u32 = 0x1_0000;
const GPU_COHERENT: u32 = 0x2_0000;
const GPU_NOCACHE: u32 = 0x4_0000;

impl MemoryType {
    pub fn from_code(code: u8) -> Option<MemoryType> {
        use MemoryType::*;
        Some(match code {
            0 => HeapCacheable,
            1 => GraphicsWriteCombine,
            2 => GraphicsWriteCombineGpuReadOnly,
            3 => GraphicsCacheable,
            4 => GraphicsCacheableNonCoherentGpuReadOnly,
            5 => GraphicsCommandBufferWriteCombine,
            6 => GraphicsCommandBufferCacheable,
            7 => PhysicalCacheable,
            8 => PhysicalWriteCombine,
            9 => PhysicalUncached,
            0xa => GraphicsGpuUncached,
            0xb => GraphicsShaderCacheableNonCoherent,
            0xc => GraphicsExecutableWriteCombine,
            _ => return None,
        })
    }

    pub fn graphics(self) -> bool {
        !matches!(
            self,
            MemoryType::HeapCacheable | MemoryType::PhysicalCacheable | MemoryType::PhysicalWriteCombine | MemoryType::PhysicalUncached
        )
    }

    pub fn physical(self) -> bool {
        matches!(self, MemoryType::PhysicalCacheable | MemoryType::PhysicalWriteCombine | MemoryType::PhysicalUncached)
    }

    /// The console page protection the default allocator gives this type.
    pub fn protect(self) -> u32 {
        use MemoryType::*;
        PAGE_READWRITE
            | match self {
                HeapCacheable | PhysicalCacheable => 0,
                GraphicsWriteCombine => PAGE_WRITECOMBINE | GPU_READWRITE,
                GraphicsWriteCombineGpuReadOnly => PAGE_WRITECOMBINE | GPU_READONLY,
                GraphicsCacheable => GPU_COHERENT | GPU_READWRITE,
                GraphicsCacheableNonCoherentGpuReadOnly => GPU_READONLY,
                GraphicsCommandBufferWriteCombine => PAGE_WRITECOMBINE | GPU_NOCACHE | GPU_EXECUTE_READWRITE,
                GraphicsCommandBufferCacheable => GPU_EXECUTE_READWRITE | GPU_NOCACHE | GPU_COHERENT,
                PhysicalWriteCombine => PAGE_WRITECOMBINE,
                PhysicalUncached => PAGE_NOCACHE,
                GraphicsGpuUncached => GPU_COHERENT | GPU_NOCACHE | GPU_READWRITE,
                GraphicsShaderCacheableNonCoherent => GPU_EXECUTE_READ,
                GraphicsExecutableWriteCombine => PAGE_WRITECOMBINE | GPU_EXECUTE_READWRITE,
            }
    }
}

/// An `XALLOC_ATTRIBUTES` value, the second argument of `XMemAlloc` and `XMemFree`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attributes {
    pub object_type: u16,
    pub page_size: PageSize,
    pub allocator: u8,
    /// The alignment code: 0 for any, else 2^code bytes.
    pub alignment: u8,
    pub memory_type: MemoryType,
    pub address_32bit: bool,
}

impl Attributes {
    /// Reads the fields, or `None` for a page size or memory type the console doesn't have.
    pub fn parse(raw: u64) -> Option<Attributes> {
        let page_size = match (raw >> 14) & 3 {
            0 => PageSize::K4,
            1 => PageSize::K64,
            2 => PageSize::M2,
            _ => return None,
        };
        Some(Attributes {
            object_type: (raw & 0x3fff) as u16,
            page_size,
            allocator: (raw >> 16) as u8,
            alignment: ((raw >> 24) & 0x1f) as u8,
            memory_type: MemoryType::from_code(((raw >> 29) & 0xf) as u8)?,
            address_32bit: raw & (1 << 33) != 0,
        })
    }

    /// The alignment in bytes, at least the default allocator's 16.
    pub fn alignment_bytes(&self) -> u64 {
        if self.alignment < 4 { 16 } else { 1 << self.alignment.min(0x13) }
    }

    /// Where the default allocator (`XMemAllocDefault`) sends a request of `size` bytes.
    pub fn route(&self, size: u64) -> Route {
        let direct =
            self.memory_type.physical() || self.address_32bit || size > 128 * 1024 || self.alignment > 16 || self.page_size == PageSize::M2;
        if direct {
            Route::Direct
        } else if self.memory_type == MemoryType::HeapCacheable && self.alignment <= 4 && self.page_size == PageSize::K4 {
            Route::Heap
        } else {
            Route::Pooled
        }
    }

    /// The page size the default allocator uses: graphics memory gets at least 64 KiB pages.
    pub fn pages(&self) -> PageSize {
        if self.memory_type.graphics() { self.page_size.max(PageSize::K64) } else { self.page_size }
    }

    /// The `XMemFlags` the default allocator passes when it goes to `XMemVirtualAlloc`.
    pub fn xmem_flags(&self) -> u64 {
        match (self.memory_type.graphics(), self.address_32bit) {
            (true, true) => XMEM_GRAPHICS_32BIT_ADDRESS,
            (true, false) => XMEM_GRAPHICS,
            (false, _) => XMEM_CPU,
        }
    }
}

/// Where the default allocator sends a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// The title's Win32 heap.
    Heap,
    /// The internal heap for its memory type.
    Pooled,
    /// `XMemVirtualAlloc` of its own.
    Direct,
}

pub const XMEM_CPU: u64 = 0x1;
pub const XMEM_GRAPHICS: u64 = 0x3;
pub const XMEM_GRAPHICS_32BIT_ADDRESS: u64 = 0x7;
const XMEM_TOOL: u64 = 0x10;
const XMEM_MAPPABLE: u64 = 0x20;
const XMEM_2MB_ALIGN: u64 = 0x40;
const BANDWIDTH: u64 = 0x380;
const ADDRESS_WIDTH: u64 = 0x7000;
const XMEM_2MB_CLUSTERS: u64 = 0x2000_0000;
const TAG: u64 = 0xff_ffff << 40;
const KNOWN: u64 = 0x7 | XMEM_TOOL | XMEM_MAPPABLE | XMEM_2MB_ALIGN | BANDWIDTH | ADDRESS_WIDTH | XMEM_2MB_CLUSTERS | TAG;

/// An `XMemVirtualAlloc` call's `XMemFlags`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XFlags {
    pub raw: u64,
    pub graphics: bool,
    pub tool: bool,
    pub mappable: bool,
    /// `XMEM_2MB_ALIGN`: the base is 2 MiB aligned.
    pub align_2mb: bool,
    /// The highest address the memory may end at, from a 32-bit or narrower address request.
    pub highest: Option<u64>,
    /// The 24-bit tag.
    pub tag: u32,
}

impl XFlags {
    /// Reads the flags, or `None` for bits the GDK doesn't define.
    pub fn parse(raw: u64) -> Option<XFlags> {
        if raw & !KNOWN != 0 {
            return None;
        }
        let width = (raw & ADDRESS_WIDTH) >> 12;
        let highest = if raw & 0x4 != 0 {
            Some(0xffff_ffff)
        } else if width != 0 {
            Some((1u64 << (47 - width)) - 1)
        } else {
            None
        };
        Some(XFlags {
            raw,
            graphics: raw & 0x2 != 0,
            tool: raw & XMEM_TOOL != 0,
            mappable: raw & XMEM_MAPPABLE != 0,
            align_2mb: raw & XMEM_2MB_ALIGN != 0,
            highest,
            tag: (raw >> 40) as u32,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attributes(memory_type: u64, page_size: u64, alignment: u64, size_bits: u64) -> u64 {
        0x123 | page_size << 14 | 0x80 << 16 | alignment << 24 | memory_type << 29 | size_bits << 33
    }

    #[test]
    fn xalloc_attributes_read_field_by_field() {
        let a = Attributes::parse(attributes(3, 1, 7, 1)).unwrap();
        assert_eq!(
            a,
            Attributes {
                object_type: 0x123,
                page_size: PageSize::K64,
                allocator: 0x80,
                alignment: 7,
                memory_type: MemoryType::GraphicsCacheable,
                address_32bit: true,
            }
        );
        assert_eq!(a.alignment_bytes(), 128);
        assert_eq!(Attributes::parse(attributes(0, 0, 0, 0)).unwrap().alignment_bytes(), 16);
        assert_eq!(Attributes::parse(attributes(0xd, 0, 0, 0)), None, "memory types 13-15 don't exist");
        assert_eq!(Attributes::parse(attributes(0, 3, 0, 0)), None, "nor page size 3");
    }

    #[test]
    fn the_default_allocator_routes_by_type_size_alignment_and_page_size() {
        let route = |memory_type, page_size, alignment, size| {
            Attributes::parse(attributes(memory_type, page_size, alignment, 0)).unwrap().route(size)
        };
        assert_eq!(route(0, 0, 4, 64), Route::Heap);
        assert_eq!(route(0, 0, 5, 64), Route::Pooled, "more than 16-byte alignment");
        assert_eq!(route(0, 1, 0, 64), Route::Pooled, "64 KiB pages");
        assert_eq!(route(1, 0, 0, 64), Route::Pooled, "graphics");
        assert_eq!(route(1, 0, 0, 128 * 1024 + 1), Route::Direct, "large");
        assert_eq!(route(0, 0, 17, 64), Route::Direct, "past 64 KiB alignment");
        assert_eq!(route(0, 2, 0, 64), Route::Direct, "2 MiB pages");
        assert_eq!(route(7, 0, 0, 64), Route::Direct, "physical");
        let graphics = Attributes::parse(attributes(1, 0, 0, 0)).unwrap();
        assert_eq!((graphics.pages(), graphics.xmem_flags()), (PageSize::K64, XMEM_GRAPHICS));
    }

    #[test]
    fn memory_types_carry_the_console_protection_and_its_class() {
        use xsemu_memory::console::ConsoleProtect;
        use xsemu_memory::tracking::Class;
        let class = |code| ConsoleProtect::parse(MemoryType::from_code(code).unwrap().protect()).unwrap().class;
        assert_eq!(
            [0, 1, 3, 4, 5, 6, 0xa, 0xb].map(class),
            [
                Class::Cached,
                Class::WriteCombined,
                Class::Coherent,
                Class::CachedNonCoherent,
                Class::GpuUncached,
                Class::GpuUncached,
                Class::GpuUncached,
                Class::CachedNonCoherent
            ]
        );
    }

    #[test]
    fn xmem_flags_and_page_sizes_read_as_documented() {
        let f = XFlags::parse(XMEM_GRAPHICS | 0x280 | (0x41_4243 << 40)).unwrap();
        assert!(f.graphics && !f.tool && !f.mappable);
        assert_eq!((f.highest, f.tag), (None, 0x41_4243));
        assert_eq!(XFlags::parse(XMEM_GRAPHICS_32BIT_ADDRESS).unwrap().highest, Some(0xffff_ffff));
        assert_eq!(XFlags::parse(XMEM_CPU | 0x7000).unwrap().highest, Some((1 << 40) - 1), "40-bit addresses");
        assert_eq!(XFlags::parse(XMEM_CPU | 0x8), None, "an undefined bit");
        assert_eq!(PageSize::split(0x3000 | MEM_64K_PAGES), (PageSize::K64, 0x3000));
        assert_eq!(PageSize::split(0x2000 | MEM_2MB_PAGES), (PageSize::M2, 0x2000));
        assert_eq!(PageSize::split(0x1000), (PageSize::K4, 0x1000));
    }
}
