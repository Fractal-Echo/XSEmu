//! The binding contract between translated shaders and the gpu crate's binder: which registers a translated program
//! reads, what the binder puts in them, and how a shader reaches title memory. The translator emits against these
//! values and the gpu crate fills them; neither side defines its own.
//!
//! Every translated pipeline has the same root signature, so a pipeline is a cache key of its shaders alone:
//!
//! - [`USER_DATA`] (`b0, space 0`): a root CBV per stage, holding that stage's user SGPRs as the console would have
//!   loaded them from its user-data writes, dword `i` for `s[i]` ([`MAX_USER_SGPRS`] at most).
//! - [`BINDINGS`] (`b1, space 0`): a root CBV shared by all stages, holding [`Bindings`]: where the directory and the
//!   sampler remap are, and one resolved host index per descriptor-table root parameter.
//! - Every resource is reached through SM 6.6's `ResourceDescriptorHeap` and `SamplerDescriptorHeap`.
//!
//! Descriptors come in two forms:
//!
//! - Heap-indexed, for a descriptor read from a table the binder resolved: `ResourceDescriptorHeap[tables[k] + slot]`,
//!   where `k` is the table's root slot and `slot` is the descriptor's byte offset in the table divided by
//!   [`RESOURCE_STRIDE`]. Samplers go through the remap: `SamplerDescriptorHeap[remap[tables[k] + slot]]` with a
//!   [`SAMPLER_STRIDE`] slot. A table the binder couldn't resolve holds [`UNRESOLVED`].
//! - Memory-addressed, for everything else (root descriptors, descriptors the code builds, a table [`UNRESOLVED`] or an
//!   offset that isn't a multiple of the stride): the shader reads the console descriptor's bytes from title memory and
//!   reaches the memory it names through the [`directory`].

/// The register space of both root CBVs.
pub const SPACE: u32 = 0;
/// `b0`: the stage's user SGPRs.
pub const USER_DATA: u32 = 0;
/// `b1`: [`Bindings`].
pub const BINDINGS: u32 = 1;
/// User SGPRs a stage can be given (GFX10's user-data registers per stage).
pub const MAX_USER_SGPRS: u32 = 32;

/// Root parameters a console root signature can have, and so the length of [`Bindings::tables`].
pub const MAX_TABLES: usize = 64;
/// A table entry the binder couldn't resolve to a registered heap: the shader takes the memory-addressed form.
pub const UNRESOLVED: u32 = u32::MAX;

/// Bytes per descriptor in a console CBV/SRV/UAV heap, and in a sampler heap (types 1 and 4).
pub const RESOURCE_STRIDE: u32 = 32;
pub const SAMPLER_STRIDE: u32 = 16;

/// The contents of `b1`, as dwords in this order.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bindings {
    /// `ResourceDescriptorHeap` index of the directory, a `StructuredBuffer<uint4>` of [`directory::Entry`].
    pub directory: u32,
    /// The directory's first page (the title GPU address it starts at, shifted right by [`directory::PAGE_SHIFT`]) and
    /// its page count. An address outside it has no memory behind it.
    pub directory_first_page: u32,
    pub directory_pages: u32,
    /// `ResourceDescriptorHeap` index of the sampler remap, a `StructuredBuffer<uint>` of `SamplerDescriptorHeap`
    /// indices.
    pub sampler_remap: u32,
    /// Per root slot `k` holding a descriptor table: the `ResourceDescriptorHeap` index of the table's first
    /// descriptor (`host base of its heap + (address - heap start) / stride`), or for a sampler table the index of its
    /// first entry in the sampler remap; [`UNRESOLVED`] otherwise.
    pub tables: [u32; MAX_TABLES],
}

impl Bindings {
    /// The dword where [`Bindings::tables`] starts.
    pub const TABLES_DWORD: u32 = 4;
    pub const DWORDS: u32 = Self::TABLES_DWORD + MAX_TABLES as u32;

    pub fn dwords(&self) -> [u32; Self::DWORDS as usize] {
        let mut out = [0; Self::DWORDS as usize];
        out[..4].copy_from_slice(&[self.directory, self.directory_first_page, self.directory_pages, self.sampler_remap]);
        out[4..].copy_from_slice(&self.tables);
        out
    }
}

/// The title's GPU address space as the shader reaches it: one entry per [`PAGE_BYTES`] page, naming the raw views
/// (`ByteAddressBuffer` and `RWByteAddressBuffer`) in `ResourceDescriptorHeap` that cover the page, and where the
/// page starts in them. A shader reads byte `a` of title memory at `offset + (a & (PAGE_BYTES - 1))` of the entry of
/// page `a >> PAGE_SHIFT`. A view spans at most 4 GiB, the reach of its 32-bit offsets.
pub mod directory {
    pub const PAGE_SHIFT: u32 = 16;
    pub const PAGE_BYTES: u64 = 1 << PAGE_SHIFT;
    /// A view index for none: reads give 0 and writes are dropped.
    pub const NONE: u32 = u32::MAX;

    /// One page, as a `uint4`.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Entry {
        /// The `ByteAddressBuffer` view, or [`NONE`] for an unmapped page.
        pub srv: u32,
        /// The `RWByteAddressBuffer` view of the same bytes, or [`NONE`] where the host memory can't be written by a
        /// shader.
        pub uav: u32,
        /// The byte offset in both views where the page starts.
        pub offset: u32,
        pub reserved: u32,
    }

    impl Entry {
        pub const UNMAPPED: Entry = Entry { srv: NONE, uav: NONE, offset: 0, reserved: 0 };
    }

    /// The page of a title GPU address.
    pub fn page(address: u64) -> u64 {
        address >> PAGE_SHIFT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_are_the_dwords_the_shader_reads() {
        assert_eq!(size_of::<Bindings>(), Bindings::DWORDS as usize * 4);
        assert_eq!(size_of::<directory::Entry>(), 16);
        let mut tables = [UNRESOLVED; MAX_TABLES];
        tables[3] = 77;
        let b = Bindings { directory: 1, directory_first_page: 2, directory_pages: 3, sampler_remap: 4, tables };
        let d = b.dwords();
        assert_eq!(d[..4], [1, 2, 3, 4]);
        assert_eq!(d[(Bindings::TABLES_DWORD + 3) as usize], 77);
        assert_eq!(d[Bindings::TABLES_DWORD as usize], UNRESOLVED);
    }

    #[test]
    fn a_page_is_64_kib() {
        assert_eq!(directory::page(0x1_2345_6789), 0x1_2345);
        assert_eq!(directory::PAGE_BYTES, 0x1_0000);
    }
}
