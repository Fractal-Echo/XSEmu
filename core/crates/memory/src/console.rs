//! The console's page protections, and what each becomes on the host (docs/core/ARCHITECTURE.md,
//! section 5.2).
//!
//! A console protection is a CPU protection, as on Windows, optionally with the CPU cache
//! modifiers (`PAGE_NOCACHE`, `PAGE_WRITECOMBINE`), and for graphics memory also a GPU access
//! value with the GPU cache modifiers. Coherency is a property of the page, so the protection
//! decides the [`Class`] the tracker keeps for it. The host gets the CPU protection only: the
//! title's memory is plain cached host memory, since the GPU reads it through mirrors, never in
//! place, and write-combined pages would make the Core's own reads of them slow.

use crate::tracking::Class;

/// The end of the console's address space for title memory: the console's GPU addresses have 40
/// bits, a GPU address is the title's own address of the memory, and the console's system
/// components check it (an acceleration structure's destination, for one). Whatever the Core
/// places where the host picks, it places below this.
pub const ADDRESS_END: u64 = 1 << 40;

/// The CPU protections (the low byte), as on Windows.
const CPU: u32 = 0xff;
const PAGE_GUARD: u32 = 0x100;
const PAGE_NOCACHE: u32 = 0x200;
const PAGE_WRITECOMBINE: u32 = 0x400;
/// `PAGE_GRAPHICS_NOACCESS` to `PAGE_GRAPHICS_EXECUTE_READWRITE`: what the GPU may do.
const GPU_ACCESS: u32 = 0x800 | 0x1000 | 0x2000 | 0x4000 | 0x8000 | 0x1_0000;
const PAGE_GRAPHICS_COHERENT: u32 = 0x2_0000;
const PAGE_GRAPHICS_NOCACHE: u32 = 0x4_0000;
const PAGE_READWRITE: u32 = 0x04;
const PAGE_NOACCESS: u32 = 0x01;
const KNOWN: u32 = CPU | PAGE_GUARD | PAGE_NOCACHE | PAGE_WRITECOMBINE | GPU_ACCESS | PAGE_GRAPHICS_COHERENT | PAGE_GRAPHICS_NOCACHE;

/// A console page protection, split for the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsoleProtect {
    /// The protection the host's pages get: the CPU protection, with a guard page kept.
    pub host: u32,
    /// The GPU may access the pages.
    pub gpu: bool,
    pub class: Class,
}

impl ConsoleProtect {
    /// Splits `protect`, or `None` if it holds bits no console protection has.
    pub fn parse(protect: u32) -> Option<ConsoleProtect> {
        if protect & !KNOWN != 0 {
            return None;
        }
        let gpu = protect & GPU_ACCESS != 0;
        let class = if protect & PAGE_GRAPHICS_NOCACHE != 0 {
            Class::GpuUncached
        } else if protect & PAGE_WRITECOMBINE != 0 {
            Class::WriteCombined
        } else if protect & PAGE_GRAPHICS_COHERENT != 0 {
            Class::Coherent
        } else if gpu {
            Class::CachedNonCoherent
        } else {
            Class::Cached
        };
        // Graphics memory the CPU can't access is still the Core's to read and write: titles map
        // memory for textures with no CPU access (`PAGE_NOACCESS` with a graphics value) and
        // stream into it with DirectStorage, which the Core carries out on the CPU, and the
        // texture fills read it. So the host keeps it readable and writable.
        let cpu = match protect & CPU {
            0 | PAGE_NOACCESS if gpu => PAGE_READWRITE,
            cpu => cpu,
        };
        Some(ConsoleProtect { host: cpu | (protect & PAGE_GUARD), gpu, class })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_protections_split_into_the_host_protection_and_a_class() {
        let p = |v| ConsoleProtect::parse(v).unwrap();
        assert_eq!(p(0x04), ConsoleProtect { host: 0x04, gpu: false, class: Class::Cached });
        assert_eq!(p(0x04 | 0x400 | 0x2000), ConsoleProtect { host: 0x04, gpu: true, class: Class::WriteCombined });
        assert_eq!(p(0x04 | 0x2_0000 | 0x2000).class, Class::Coherent);
        assert_eq!(p(0x04 | 0x1000).class, Class::CachedNonCoherent);
        assert_eq!(p(0x04 | 0x400 | 0x4_0000 | 0x1_0000).class, Class::GpuUncached, "command buffers");
        assert_eq!(p(0x2000).host, 0x04, "GPU-only memory stays readable to the Core");
        assert_eq!(p(0x01 | 0x2000).host, 0x04, "and so does graphics memory the CPU has no access to");
        assert_eq!(p(0x01 | 0x800).host, 0x04, "whatever its graphics value");
        assert_eq!(p(0x01).host, 0x01, "memory that isn't graphics memory stays inaccessible");
        assert_eq!(p(0x02 | 0x200).host, 0x02, "no CPU cache modifier reaches the host");
        assert_eq!(p(0x04 | 0x100).host, 0x104, "a guard page stays one");
        assert_eq!(ConsoleProtect::parse(0x8_0000), None);
    }
}
