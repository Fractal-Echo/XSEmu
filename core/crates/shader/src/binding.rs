//! The binding contract between translated shaders and the gpu crate's binder: which registers a translated program
//! reads, what the binder puts in them, and how a shader reaches title memory. The translator emits against these
//! values and the gpu crate fills them; neither side defines its own.
//!
//! Every translated pipeline has the same root signature, so a pipeline is a cache key of its shaders alone:
//!
//! - [`USER_DATA`] (`b0, space 0`): a root CBV per stage, holding that stage's user SGPRs as the console would have
//!   loaded them from its user-data writes, dword `i` for `s[i]` ([`MAX_USER_SGPRS`] at most), and at
//!   [`CODE_ADDRESS_DWORD`] the GPU address of the stage's code, which `s_getpc_b64` reads.
//! - [`BINDINGS`] (`b1, space 0`): a root CBV shared by all stages, holding [`Bindings`]: where the directory's two
//!   levels and the two remaps are, one resolved remap index per descriptor-table root parameter, the GPU clock as
//!   the draw or dispatch was recorded, and for a draw its vertex buffers and first instance.
//! - Every resource is reached through SM 6.6's `ResourceDescriptorHeap` and `SamplerDescriptorHeap`.
//!
//! Descriptors come in two forms:
//!
//! - Heap-indexed, for an image or sampler descriptor (T# or S#) read from a table, a heap root parameter or a table
//!   address in root constants ([`ConstantTable`]) the binder resolved, always through a remap with one entry per
//!   console slot, since a console heap can be larger than the host's. The resource remap's entry for CBV/SRV/UAV slot
//!   `slot` of root slot `k` is `e = resource_remap[tables[k] + slot]`, a `uint2`: `e.x` is the read view's
//!   `ResourceDescriptorHeap` index (a texture SRV) and `e.y` the write view's (the same view as a UAV, or the null
//!   write view [`Bindings::null_write_view`] where the slot has none). Stores and atomics use the write view, and so
//!   does every access to a descriptor source the shader also writes through, loads included (sources the translation
//!   can't tell apart are compared by console slot as the shader runs). `slot` is the descriptor's byte offset in the
//!   table or heap (the load's immediate plus its SGPR offset) divided by [`RESOURCE_STRIDE`]. Samplers likewise:
//!   `SamplerDescriptorHeap[sampler_remap[tables[k] + slot]]` with a [`SAMPLER_STRIDE`] slot. An S# the code builds from
//!   constants is a static sampler: the translation lists each distinct one in `Translated::samplers` and reaches
//!   sampler `i` as `SamplerDescriptorHeap[i]` (and [`PLAIN_SAMPLERS`] above it). Every remap entry names valid views (a
//!   slot that's null or not mirrored yet names a shared null pair), so the shader never checks one. The shader reads
//!   an entry once per wave where `tables[k] + slot` is the same in every lane (it comes from SGPRs), else once per lane.
//!   A table the binder couldn't resolve holds [`UNRESOLVED`]. Images have no memory-addressed form: the binder fails a
//!   draw or dispatch by name when a root slot the translation lists in `Translated::heap_slots` is [`UNRESOLVED`].
//! - Memory-addressed, for every buffer descriptor (V#), wherever it comes from (a table, a heap, root descriptors, or
//!   built by the code), and for an image or sampler descriptor a table [`UNRESOLVED`] or an offset that isn't a
//!   multiple of the stride leaves no remap entry for: the shader reads the console descriptor's bytes from title memory
//!   at the address the user data holds (a table's, a heap's or a constant table's, as the console's code would) and
//!   reaches the memory it names through the [`directory`]. Every table and heap a draw or dispatch can reach is in the
//!   directory while its lists can run: shader-visible heaps for their lifetime, other tables until their allocator's
//!   reset.
//! - A known run, for a buffer access whose V# a pipeline was built knowing (`translate::Known::buffer_runs`): its
//!   whole range in one directory run, whose views and offset the binder puts in [`Bindings::known_runs`] entry `k`.
//!   The access keeps the V#'s own range check and reads no directory entry: where the check passes, address `a` is at
//!   byte `(a as u32).wrapping_add(delta)` of the entry's views. The translation takes it only where that check bounds
//!   the address by the range the binder checked ([`KnownRun`]).
//! - A typed view, for a typed buffer access whose V# a pipeline was built knowing (`translate::Known::buffer_views`):
//!   a typed UAV over its range whose element `i` is the V#'s record `i`, which the binder puts in
//!   [`Bindings::typed_views`] entry `k`. An access by index alone loads or stores one element through it with the
//!   host's format conversion, and D3D's bounds stand for the V#'s ([`TypedView`]).
//!
//! Typed UAV loads depend on the host: [`UavFormats`] says per device which formats load through a typed UAV.

/// The register space of both root CBVs.
pub const SPACE: u32 = 0;
/// `b0`: the stage's user SGPRs.
pub const USER_DATA: u32 = 0;
/// `b1`: [`Bindings`].
pub const BINDINGS: u32 = 1;
/// User SGPRs a stage can be given (GFX10's user-data registers per stage).
pub const MAX_USER_SGPRS: u32 = 32;
/// The `b0` dwords (low, then high) holding the GPU address of the stage's first code dword: the binder's copy of the
/// program's code as stored (a pixel program's with its exports patched, `NativeProgram::code_with_exports`), data
/// after `s_endpgm` included, mapped in the directory for as long as the pipeline lives. A program reads it when
/// `Translated::code_address` says so; in the translation alone it would key the cache on where the copy sits.
pub const CODE_ADDRESS_DWORD: u32 = MAX_USER_SGPRS;

/// A root constants parameter that a program reads descriptors through as a table: the console's driver loads root
/// constants into user SGPRs as they are, so a title may set a descriptor's address as a constant and the program load
/// the descriptor from it. Root slot `slot`'s constant `dword` is the address's low half; its high half is `high`, the
/// constant the program puts beside it, or with `None` the next constant. The binder resolves that address as it does a
/// table's into [`Bindings::tables`] at `entry`, which the program indexes its descriptors through: the root slot's own
/// entry where the program reads one table through the parameter, else `MAX_TABLES + dword`
/// ([`CONSTANT_TABLES`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConstantTable {
    pub slot: u32,
    pub dword: u8,
    pub high: Option<u32>,
    pub entry: u32,
}

impl ConstantTable {
    /// The table's address, from the constants the root parameter holds; `None` where they don't reach it.
    pub fn address(&self, constants: &[u32]) -> Option<u64> {
        let d = usize::from(self.dword);
        let high = match self.high {
            Some(h) => h,
            None => *constants.get(d + 1)?,
        };
        Some(u64::from(high) << 32 | u64::from(*constants.get(d)?))
    }
}

/// Root parameters a console root signature can have: [`Bindings::tables`] has an entry for each.
pub const MAX_TABLES: usize = 64;
/// Root constants a table address can be read from, by their place in their root parameter, where a program reads tables
/// through several constants of one parameter: the binder resolves the table whose address it reads from constant `d`
/// into [`Bindings::tables`] entry `MAX_TABLES + d` ([`ConstantTable::entry`]).
pub const CONSTANT_TABLES: usize = 64;
/// The length of [`Bindings::tables`].
pub const TABLES: usize = MAX_TABLES + CONSTANT_TABLES;
/// A table entry the binder couldn't resolve to a registered heap: the shader takes the memory-addressed form.
pub const UNRESOLVED: u32 = u32::MAX;

/// The input-assembler slots a pipeline's input layout can name, and so the V#s in [`Bindings::vertex_buffers`].
pub const VERTEX_BUFFER_SLOTS: u32 = 32;

/// The V# of an input-assembler slot, as the binder writes it in [`Bindings::vertex_buffers`] from
/// `IASetVertexBuffers` (all zero for a slot that has none): `address`, `stride` in its STRIDE field, `size` bytes as
/// NUM_RECORDS with OOB_SELECT 3, the identity DST_SEL and no format. A translated vertex program's fetch reads an
/// element of the input layout at byte `index * stride + AlignedByteOffset` (the index being `SV_VertexID` for
/// per-vertex data, `start_instance + SV_InstanceID / step rate` for per-instance) as a typed load in the element's
/// format with that byte offset in a VGPR, so an element past `size` reads 0 as D3D's does.
pub fn vertex_buffer(address: u64, size: u32, stride: u32) -> [u32; 4] {
    let sel = 4 | 5 << 3 | 6 << 6 | 7 << 9;
    [address as u32, (address >> 32) as u32 & 0xFFFF | (stride & 0x3FFF) << 16, size, sel | 1 << 24 | 3 << 28]
}

/// The rate of the clock `s_memtime` reads: the Series S GPU's, which `GetGpuHardwareConfigurationX` reports.
pub const CLOCK_HZ: u64 = 1_565_000_000;
/// The rate of the reference clock `s_memrealtime` reads: GFX10's 100 MHz reference.
pub const REALTIME_HZ: u64 = 100_000_000;
/// The [`CLOCK_HZ`] ticks each `s_memtime` or `s_memrealtime` a wave runs adds to [`Bindings::clock`], about the time
/// a host GPU takes for one turn of a loop that reads the clock. D3D12 gives shaders no clock, so a wave's clock is
/// the clock as its draw or dispatch was recorded, advanced by the reads it has made: it never goes backwards, and a
/// loop that waits for it to pass a value ends after a number of turns in proportion to the wait.
pub const CLOCK_STEP: u64 = 64;

/// The clock now, in [`CLOCK_HZ`] ticks since the process first read it: what the binder puts in [`Bindings::clock`].
pub fn clock() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let nanos = START.get_or_init(std::time::Instant::now).elapsed().as_nanos();
    (nanos * u128::from(CLOCK_HZ) / 1_000_000_000) as u64
}

/// Bytes per descriptor in a console CBV/SRV/UAV heap, and in a sampler heap (types 1 and 4).
pub const RESOURCE_STRIDE: u32 = 32;
pub const SAMPLER_STRIDE: u32 = 16;
/// How far above a host sampler its twin without a depth comparison is: a sample with no comparison reads
/// `SamplerDescriptorHeap[s + PLAIN_SAMPLERS]` for the sampler at `s`, since the console applies an S#'s comparison only
/// to the `_c` samples and a host comparison sampler takes only comparison samples. Half the host's sampler heap.
pub const PLAIN_SAMPLERS: u32 = 1024;

/// [`Bindings::known_runs`] entries a draw or dispatch has: one per V# place a pipeline knows a run for, over all its
/// stages.
pub const KNOWN_RUNS: u32 = 8;

/// One entry of [`Bindings::known_runs`]: what the directory holds for the run covering one V#'s range, when the list's
/// work runs (the host checks each one recorded as the list is submitted and rewrites it in place; a range that is no
/// longer one run gets the null pair). The range is the one the V#'s OOB_SELECT bounds an access to without its SGPR
/// offset or index stride: `[base, base + records)` for OOB_SELECT 3 (raw), `[base, base + records * stride)` for 0
/// (structured, offset within the stride); other modes, a range of no bytes or one past the 47-bit address space have none
/// (a range over more than one block is in no run, so the host finds none for it).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KnownRun {
    /// `ResourceDescriptorHeap` index of the run's raw read view.
    pub srv: u32,
    /// Its raw write view, or [`directory::NONE`] where the run can't be written by a shader.
    pub uav: u32,
    /// The run's first page's offset in both views less that page's address, the low 32 bits: address `a` in the run
    /// is at byte `(a as u32).wrapping_add(delta)` (views hold at most 4 GiB, so the wrap is exact).
    pub delta: u32,
    /// Zero: keeps each entry on a 16-byte row.
    pub reserved: u32,
}

impl KnownRun {
    /// The range a known run must cover for the V# `words`, `(base, bytes)` as [`KnownRun`] says; `None` for a mode
    /// with none, a range of no bytes, or one that passes the 47-bit address space.
    pub fn range(words: [u32; 4]) -> Option<(u64, u64)> {
        let base = u64::from(words[0]) | u64::from(words[1] & 0xFFFF) << 32;
        let (stride, records) = (u64::from(words[1] >> 16 & 0x3FFF), u64::from(words[2]));
        let bytes = match words[3] >> 28 & 3 {
            3 => records,
            0 => records * stride,
            _ => return None,
        };
        (bytes > 0 && base + bytes <= 1 << 47).then_some((base, bytes))
    }
}

/// [`Bindings::typed_views`] entries a draw or dispatch has: one per V# place a pipeline reads through a typed view, over
/// all its stages.
pub const TYPED_VIEWS: u32 = 8;

/// One entry of [`Bindings::typed_views`]: a typed buffer UAV over the range of one V# ([`TypedView::range`]), in the
/// host format of the V#'s, element `i` its record `i`. Reads past `elements` give 0 and writes there are dropped, as
/// D3D defines it, which is the V#'s own check for OOB_SELECT 0 and 1 on an access by index alone (the index below
/// NUM_RECORDS). A view the host can no longer make (its range left one run at the submit) is the null view.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TypedView {
    /// `ResourceDescriptorHeap` index of the typed UAV.
    pub uav: u32,
    /// Its elements: the V#'s NUM_RECORDS.
    pub elements: u32,
    /// Zero: keeps each entry on a 16-byte row.
    pub reserved: [u32; 2],
}

impl TypedView {
    /// The range a typed view of the V# `words` covers, `(base, bytes)`, where one can stand for it: OOB_SELECT 0 or 1, a
    /// format [`TypedView::holds`] takes, records of exactly its element's bytes from a base that's a multiple of them,
    /// and a range of some bytes inside the 47-bit address space.
    pub fn range(words: [u32; 4]) -> Option<(u64, u64)> {
        let format = words[3] >> 12 & 0x7F;
        let element = u64::from(crate::translate::formats::element_bytes(format).filter(|_| Self::holds(format))?);
        let base = u64::from(words[0]) | u64::from(words[1] & 0xFFFF) << 32;
        let (stride, records) = (u64::from(words[1] >> 16 & 0x3FFF), u64::from(words[2]));
        let bytes = records * stride;
        (words[3] >> 28 & 3 <= 1 && stride == element && base.is_multiple_of(element) && bytes > 0 && base + bytes <= 1 << 47)
            .then_some((base, bytes))
    }

    /// Whether a typed UAV holds GFX10 buffer format `format` as the console reads and writes it: one, two or four
    /// channels of 8, 16 or 32 bits (not three, which the host takes no typed UAVs of, nor the packed 10- and 11-bit
    /// layouts), UNORM, SNORM, UINT, SINT or FLOAT.
    pub fn holds(format: u32) -> bool {
        use crate::translate::formats::{FLOAT, SINT, SNORM, UINT, UNORM, format as of};
        of(format).is_some_and(|(layout, nf)| matches!(layout, 1..=5 | 10..=12 | 14) && matches!(nf, UNORM | SNORM | UINT | SINT | FLOAT))
    }
}

/// The contents of `b1`, as dwords in this order.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bindings {
    /// `ResourceDescriptorHeap` index of the directory's top level, a `StructuredBuffer<uint>` of
    /// [`directory::TOP_ENTRIES`] block numbers, one per 4 GiB of address, [`directory::NONE`] where nothing is mapped.
    pub directory_top: u32,
    /// `ResourceDescriptorHeap` index of the directory's blocks, a `StructuredBuffer<uint4>` of [`directory::Entry`],
    /// [`directory::BLOCK_PAGES`] entries per block.
    pub directory: u32,
    /// `ResourceDescriptorHeap` index of the sampler remap, a `StructuredBuffer<uint>` of `SamplerDescriptorHeap`
    /// indices.
    pub sampler_remap: u32,
    /// `ResourceDescriptorHeap` index of the null raw write view: [`Bindings::null_view`]'s write view, and the write
    /// view of every resource remap entry whose slot has none.
    pub null_write_view: u32,
    /// `ResourceDescriptorHeap` index of the resource remap, a `StructuredBuffer<uint2>` with one entry per console
    /// CBV/SRV/UAV slot of every registered shader-visible heap and every other table a list bound: the
    /// `ResourceDescriptorHeap` indices of the slot's read view and of its write view.
    pub resource_remap: u32,
    /// Per root slot `k` holding a descriptor table or a heap (SM 6.6's dynamic resources: a resource or sampler heap
    /// root parameter), then per constant a program reads a table's address from ([`ConstantTable::entry`]): the index of its first entry in its remap (`remap base of its heap + (address - heap start) /
    /// stride`, a heap's address being its start), the resource remap for CBV/SRV/UAVs and the sampler remap for
    /// samplers; [`UNRESOLVED`] otherwise.
    pub tables: [u32; TABLES],
    /// A draw's `StartInstanceLocation` (`SV_InstanceID` starts at 0 whatever it is); 0 for a dispatch.
    pub start_instance: u32,
    /// The GPU clock in [`CLOCK_HZ`] ticks as the draw or dispatch was recorded ([`CLOCK_STEP`]).
    pub clock: u64,
    /// A draw's `StartVertexLocation` or `BaseVertexLocation`, which the console adds to the vertex index a vertex
    /// program gets and D3D leaves out of `SV_VertexID`; 0 for a dispatch.
    pub first_vertex: i32,
    /// `ResourceDescriptorHeap` index of a null raw read view, its null write view at [`Bindings::null_write_view`]:
    /// what a memory access the directory doesn't map, or a lane that doesn't take part, reads 0 from and writes
    /// nothing through, so it needs no branch.
    pub null_view: u32,
    /// Zero: keeps [`Bindings::vertex_buffers`] on a 16-byte row.
    pub reserved: [u32; 2],
    /// A draw's [`VERTEX_BUFFER_SLOTS`] V#s, one per input-assembler slot ([`vertex_buffer`]), each in a 16-byte row of
    /// `b1` so a fetch reads one with a single constant-buffer load; all zero for a dispatch.
    pub vertex_buffers: [[u32; 4]; VERTEX_BUFFER_SLOTS as usize],
    /// The draw's or dispatch's [`KnownRun`]s, each in a 16-byte row; unused entries zero.
    pub known_runs: [KnownRun; KNOWN_RUNS as usize],
    /// The draw's or dispatch's [`TypedView`]s, each in a 16-byte row; unused entries zero.
    pub typed_views: [TypedView; TYPED_VIEWS as usize],
}

impl Bindings {
    /// The dword where [`Bindings::tables`] starts.
    pub const TABLES_DWORD: u32 = 5;
    /// The dword of [`Bindings::start_instance`], then [`Bindings::clock`]'s two (low, then high), then
    /// [`Bindings::first_vertex`], [`Bindings::null_view`], and where [`Bindings::vertex_buffers`] starts, at the next
    /// 16-byte row.
    pub const START_INSTANCE_DWORD: u32 = Self::TABLES_DWORD + TABLES as u32;
    pub const CLOCK_DWORD: u32 = Self::START_INSTANCE_DWORD + 1;
    pub const FIRST_VERTEX_DWORD: u32 = Self::CLOCK_DWORD + 2;
    pub const NULL_VIEW_DWORD: u32 = Self::FIRST_VERTEX_DWORD + 1;
    pub const VERTEX_BUFFERS_DWORD: u32 = (Self::NULL_VIEW_DWORD + 1).next_multiple_of(4);
    pub const KNOWN_RUNS_DWORD: u32 = Self::VERTEX_BUFFERS_DWORD + 4 * VERTEX_BUFFER_SLOTS;
    pub const TYPED_VIEWS_DWORD: u32 = Self::KNOWN_RUNS_DWORD + 4 * KNOWN_RUNS;
    pub const DWORDS: u32 = Self::TYPED_VIEWS_DWORD + 4 * TYPED_VIEWS;

    pub fn dwords(&self) -> [u32; Self::DWORDS as usize] {
        let mut out = [0; Self::DWORDS as usize];
        let head = [self.directory_top, self.directory, self.sampler_remap, self.null_write_view, self.resource_remap];
        out[..Self::TABLES_DWORD as usize].copy_from_slice(&head);
        out[Self::TABLES_DWORD as usize..Self::START_INSTANCE_DWORD as usize].copy_from_slice(&self.tables);
        out[Self::START_INSTANCE_DWORD as usize] = self.start_instance;
        out[Self::CLOCK_DWORD as usize] = self.clock as u32;
        out[Self::CLOCK_DWORD as usize + 1] = (self.clock >> 32) as u32;
        out[Self::FIRST_VERTEX_DWORD as usize] = self.first_vertex as u32;
        out[Self::NULL_VIEW_DWORD as usize] = self.null_view;
        out[Self::VERTEX_BUFFERS_DWORD as usize..Self::KNOWN_RUNS_DWORD as usize].copy_from_slice(self.vertex_buffers.as_flattened());
        for (k, r) in self.known_runs.iter().enumerate() {
            let at = Self::KNOWN_RUNS_DWORD as usize + 4 * k;
            out[at..at + 4].copy_from_slice(&[r.srv, r.uav, r.delta, r.reserved]);
        }
        for (k, v) in self.typed_views.iter().enumerate() {
            let at = Self::TYPED_VIEWS_DWORD as usize + 4 * k;
            out[at..at + 4].copy_from_slice(&[v.uav, v.elements, v.reserved[0], v.reserved[1]]);
        }
        out
    }
}

/// The DXGI formats the host device takes typed UAVs of, and those of them it can also load through a typed UAV,
/// asked once per device by the gpu crate. A translated `image_load` from an image the program also stores to loads
/// through the write view in whatever format the T# names, which is only known as it runs (`Translated::uav_loads`):
/// such a pipeline is refused by name on a host that can't load every format a console image's view can have that it
/// takes typed UAVs of ([`UavFormats::loads_all`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UavFormats {
    uav: [u64; 4],
    load: [u64; 4],
}

impl UavFormats {
    /// DXGI format values this covers (every one the host defines is below it); any other has no typed UAVs.
    pub const FORMATS: u32 = 256;

    /// From the host's answer for each format: whether it takes typed UAVs, and whether it loads through them.
    pub fn new(mut support: impl FnMut(u32) -> (bool, bool)) -> UavFormats {
        let mut out = UavFormats::default();
        for format in 1..Self::FORMATS {
            let (uav, load) = support(format);
            let bit = 1 << (format % 64);
            if uav {
                out.uav[format as usize / 64] |= bit;
                if load {
                    out.load[format as usize / 64] |= bit;
                }
            }
        }
        out
    }

    /// Whether the host takes typed UAVs of `format`: typed stores work, and the view can be made.
    pub fn typed_uav(&self, format: u32) -> bool {
        Self::has(&self.uav, format)
    }

    /// Whether the host loads `format` through a typed UAV.
    pub fn typed_load(&self, format: u32) -> bool {
        Self::has(&self.load, format)
    }

    /// Whether the host loads through a typed UAV every format in `formats` that it takes typed UAVs of.
    pub fn loads_all(&self, mut formats: impl Iterator<Item = u32>) -> bool {
        formats.all(|f| !self.typed_uav(f) || self.typed_load(f))
    }

    fn has(set: &[u64; 4], format: u32) -> bool {
        format < Self::FORMATS && set[format as usize / 64] & (1 << (format % 64)) != 0
    }
}

pub mod directory {
    //! The title's GPU address space (47 bits) as the shader reaches it, in two levels. The top level has one block
    //! number per 4 GiB of address; a block has one [`Entry`] per [`PAGE_BYTES`] page of those 4 GiB, naming the raw views
    //! (`ByteAddressBuffer` and `RWByteAddressBuffer`) in `ResourceDescriptorHeap` that cover the page and where the page
    //! starts in them. An address at or past 2^47 (`a >> TOP_SHIFT` of [`TOP_ENTRIES`] or more) is unmapped, and the
    //! shader tests that before it reads the top level, whose out-of-range reads would give block 0. Byte `a` of title
    //! memory otherwise: `b = top[a >> TOP_SHIFT]`, [`NONE`] for unmapped; else
    //! `e = blocks[b * BLOCK_PAGES + ((a >> PAGE_SHIFT) & (BLOCK_PAGES - 1))]`, and the byte is at
    //! `e.offset + (a & (PAGE_BYTES - 1))` of `e.srv` or `e.uav`. A page with a write view (`e.uav` not [`NONE`]) is
    //! read through it too: a dispatch that may write the page keeps it in UNORDERED_ACCESS, where a read through an SRV
    //! is invalid D3D12. A view spans at most 4 GiB, the reach of its 32-bit offsets.

    pub const PAGE_SHIFT: u32 = 16;
    pub const PAGE_BYTES: u64 = 1 << PAGE_SHIFT;
    /// Address bits a top-level entry covers, and the top level's length (the 47-bit address space).
    pub const TOP_SHIFT: u32 = 32;
    pub const TOP_ENTRIES: u32 = 1 << 15;
    /// Entries per block: the pages of one top-level entry.
    pub const BLOCK_PAGES: u32 = 1 << (TOP_SHIFT - PAGE_SHIFT);
    /// No block (in the top level), or no view (in an entry): reads give 0 and writes are dropped.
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
        /// How many pages after this one continue it: each with the same `srv` and `uav`, its `offset` a page past the
        /// one before. 0 when the next page doesn't, and never past the end of the page's block, so an access that
        /// stays within `run` pages of this one reads no other entry. The host keeps it exact up to a cap of its own
        /// (a page further into a longer run counts only that many) as pages are mapped, unmapped and mapped again,
        /// shortening the runs of the pages before them, and copies a page's entry to the GPU only after the entries of
        /// the pages its run names.
        pub run: u32,
    }

    impl Entry {
        pub const UNMAPPED: Entry = Entry { srv: NONE, uav: NONE, offset: 0, run: 0 };
    }

    /// A title GPU address's top-level index and its page in that block, or `None` past the 47-bit address space.
    pub fn split(address: u64) -> Option<(u32, u32)> {
        let top = address >> TOP_SHIFT;
        (top < u64::from(TOP_ENTRIES)).then_some((top as u32, ((address >> PAGE_SHIFT) as u32) & (BLOCK_PAGES - 1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uav_formats_hold_the_hosts_answer_per_format() {
        let f = UavFormats::new(|v| (v % 2 == 1 || v == 200, v % 3 == 0));
        assert!(f.typed_uav(41) && f.typed_uav(200) && f.typed_uav(255));
        assert!(!f.typed_uav(0) && !f.typed_uav(40) && !f.typed_uav(256) && !f.typed_uav(u32::MAX));
        assert!(f.typed_load(3) && f.typed_load(129));
        assert!(!f.typed_load(6), "a load needs the UAV itself");
        assert!(!f.typed_load(5) && !f.typed_load(300));
        assert!(!f.loads_all(1..UavFormats::FORMATS));
        assert!(f.loads_all([3, 9, 6, 2].into_iter()), "6 has no UAVs, 2 neither");
        assert!(!f.loads_all([3, 5].into_iter()));
    }

    #[test]
    fn layouts_are_the_dwords_the_shader_reads() {
        assert_eq!(size_of::<Bindings>(), Bindings::DWORDS as usize * 4, "every dword in its field's place");
        assert_eq!(std::mem::offset_of!(Bindings, clock), Bindings::CLOCK_DWORD as usize * 4);
        assert_eq!(
            (Bindings::START_INSTANCE_DWORD, Bindings::CLOCK_DWORD, Bindings::FIRST_VERTEX_DWORD, Bindings::VERTEX_BUFFERS_DWORD),
            (133, 134, 136, 140)
        );
        assert_eq!((Bindings::KNOWN_RUNS_DWORD, Bindings::TYPED_VIEWS_DWORD, Bindings::DWORDS), (268, 300, 332));
        assert_eq!(
            (std::mem::offset_of!(Bindings, first_vertex), std::mem::offset_of!(Bindings, vertex_buffers)),
            (Bindings::FIRST_VERTEX_DWORD as usize * 4, Bindings::VERTEX_BUFFERS_DWORD as usize * 4)
        );
        assert_eq!(std::mem::offset_of!(Bindings, known_runs), Bindings::KNOWN_RUNS_DWORD as usize * 4);
        assert_eq!(std::mem::offset_of!(Bindings, typed_views), Bindings::TYPED_VIEWS_DWORD as usize * 4);
        assert_eq!(size_of::<directory::Entry>(), 16);
        let mut tables = [UNRESOLVED; TABLES];
        tables[3] = 77;
        let mut b = Bindings {
            directory_top: 1,
            directory: 2,
            sampler_remap: 3,
            null_write_view: 4,
            resource_remap: 5,
            tables,
            start_instance: 9,
            clock: 0x1234_5678_9ABC_DEF0,
            first_vertex: -3,
            null_view: 6,
            reserved: [0; 2],
            vertex_buffers: [[0; 4]; VERTEX_BUFFER_SLOTS as usize],
            known_runs: Default::default(),
            typed_views: Default::default(),
        };
        b.vertex_buffers[31] = vertex_buffer(0x1_2345_6780, 4096, 24);
        b.known_runs[7] = KnownRun { srv: 10, uav: 11, delta: 0xFFFF_0000, reserved: 0 };
        b.typed_views[0] = TypedView { uav: 12, elements: 99, reserved: [0; 2] };
        let d = b.dwords();
        assert_eq!(d[..5], [1, 2, 3, 4, 5]);
        assert_eq!(d[(Bindings::TABLES_DWORD + 3) as usize], 77);
        assert_eq!(d[Bindings::TABLES_DWORD as usize], UNRESOLVED);
        assert_eq!(
            d[Bindings::START_INSTANCE_DWORD as usize..Bindings::VERTEX_BUFFERS_DWORD as usize],
            [9, 0x9ABC_DEF0, 0x1234_5678, -3i32 as u32, 6, 0, 0]
        );
        assert_eq!(d[264..268], [0x2345_6780, 24 << 16 | 1, 4096, 0x3100_0FAC]);
        assert_eq!(d[268..296], [0; 28]);
        assert_eq!(d[296..300], [10, 11, 0xFFFF_0000, 0]);
        assert_eq!(d[300..304], [12, 99, 0, 0]);
        assert_eq!(d[304..], [0; 28]);
        assert_eq!(vertex_buffer(0x1_2345_6780, 4096, 24), [0x2345_6780, 24 << 16 | 1, 4096, 0x3100_0FAC]);
    }

    #[test]
    fn a_known_run_covers_the_range_the_vsharps_mode_bounds() {
        let v = |stride: u32, records: u32, oob: u32| [0x2345_6780, 0x1 | stride << 16, records, 0xFAC | oob << 28];
        assert_eq!(KnownRun::range(v(12, 100, 3)), Some((0x1_2345_6780, 100)), "raw: the records are bytes");
        assert_eq!(KnownRun::range(v(12, 100, 0)), Some((0x1_2345_6780, 1200)), "structured: records of a stride");
        assert_eq!(KnownRun::range(v(12, 100, 1)), None, "the offset unchecked");
        assert_eq!(KnownRun::range(v(12, 100, 2)), None, "unchecked");
        assert_eq!(KnownRun::range(v(0, 100, 0)), None, "no bytes");
        assert_eq!(KnownRun::range([0xFFFF_FFF0, 0x7FFF, 32, 3 << 28]), None, "past the address space");
    }

    #[test]
    fn a_typed_view_stands_for_an_indexed_vsharp_of_a_format_a_typed_uav_holds() {
        let v = |base: u32, stride: u32, format: u32, oob: u32| [base, 0x1 | stride << 16, 100, format << 12 | oob << 28];
        assert_eq!(TypedView::range(v(0x2345_6780, 4, 22, 0)), Some((0x1_2345_6780, 400)), "32 FLOAT, structured");
        assert_eq!(TypedView::range(v(0x2345_6780, 16, 77, 1)), Some((0x1_2345_6780, 1600)), "32_32_32_32 FLOAT, index only");
        assert_eq!(TypedView::range(v(0x2345_6782, 2, 7, 0)), Some((0x1_2345_6782, 200)), "16 UNORM at a 2-byte base");
        assert_eq!(TypedView::range(v(0x2345_6780, 4, 22, 3)), None, "raw: the index is unchecked");
        assert_eq!(TypedView::range(v(0x2345_6780, 4, 22, 2)), None, "unchecked");
        assert_eq!(TypedView::range(v(0x2345_6780, 8, 22, 0)), None, "a stride past the element");
        assert_eq!(TypedView::range(v(0x2345_6782, 4, 22, 0)), None, "a base inside an element");
        assert_eq!(TypedView::range(v(0x2345_6780, 12, 74, 0)), None, "32_32_32: no typed UAV");
        assert_eq!(TypedView::range(v(0x2345_6780, 4, 1, 0)), None, "8 UNORM is one byte");
        assert_eq!(TypedView::range(v(0x2345_6780, 1, 3, 0)), None, "USCALED");
        assert_eq!(TypedView::range(v(0x2345_6780, 4, 0, 0)), None, "no format");
        let held: Vec<u32> = (0..=crate::translate::formats::LAST + 1).filter(|&f| TypedView::holds(f)).collect();
        assert_eq!(held.len(), 4 + 5 + 4 + 3 + 5 + 4 + 3 + 5 + 3, "every format of the 8-, 16- and 32-bit layouts but the scaled");
    }

    #[test]
    fn an_address_splits_into_its_4_gib_block_and_64_kib_page() {
        use directory::*;
        assert_eq!(BLOCK_PAGES, 65_536);
        assert_eq!(split(0x1_2345_6789), Some((1, 0x2345)));
        assert_eq!(split(0x7FFF_FFFF_FFFF), Some((TOP_ENTRIES - 1, BLOCK_PAGES - 1)));
        assert_eq!(split(0x8000_0000_0000), None);
        assert_eq!(split(0xFFFF), Some((0, 0)));
    }
}
