//! One request, checked the way the console checks it, then planned: where its bytes come from and
//! what happens to them on the way to the destination. What the Core can't do yet is refused by
//! name, never guessed: BCPack without the format's tables (and BC2, always), swizzling and a
//! source in physical pages fail the request with `E_NOTIMPL`, and each kind is counted
//! ([`Refusals`]) for the log and the overlay. A destination in physical pages is written through
//! the Core's addresses of them (`xsemu_memory::core_view`).

use std::sync::atomic::{AtomicU64, Ordering};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::abi::{BCPACK_MODES, E_NOTIMPL, MAX_DESTINATION_SIZE, Options, Request, SOURCE_FILE, SOURCE_MEMORY, SWIZZLE_MODES, error};

/// Where a planned request's bytes come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The request's file, from this offset.
    File { offset: u64 },
    /// Title memory, at this address.
    Memory { address: u64 },
}

/// What happens to the bytes between the source and the destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transform {
    Copy,
    /// An RFC 1950 (zlib) stream, inflated on the CPU.
    Zlib,
    /// BCPack in this mode (1 to 7 for BC1 to BC7), unpacked on the CPU.
    Bcpack {
        mode: u8,
    },
    /// zlib, inflated to `intermediate` bytes, then BCPack in this mode.
    ZlibBcpack {
        mode: u8,
        intermediate: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub source: Source,
    pub source_size: u32,
    pub transform: Transform,
    /// The destination's address, or with `destination_page_offset` its array of physical pages.
    pub destination: u64,
    pub destination_size: u32,
    /// For a destination in physical pages, where in the first page it starts.
    pub destination_page_offset: Option<u32>,
}

/// The file read a request makes: `len` bytes from `start`, its own bytes `head` bytes in. With
/// `unit` > 1 (an unbuffered file, its sector size) the read starts and ends on whole units, so it
/// lands in a staging buffer unless it can go `direct`ly into the destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileRead {
    pub start: u64,
    pub len: u32,
    pub head: u32,
    /// Into the destination, with no staging buffer: a plain copy whose offset, size and
    /// destination all sit on whole units.
    pub direct: bool,
}

impl Plan {
    /// The read of `size` bytes at `offset` for this plan through a file read in whole `unit`s (a
    /// power of two); `None` when the units take it past 4 GiB.
    pub fn file_read(&self, offset: u64, unit: u64) -> Option<FileRead> {
        let start = offset & !(unit - 1);
        let head = offset - start;
        let len = (head + u64::from(self.source_size)).next_multiple_of(unit);
        let on_units = |v: u64| v.is_multiple_of(unit);
        let direct = self.transform == Transform::Copy
            && head == 0
            && on_units(len)
            && len == u64::from(self.source_size)
            && on_units(self.destination);
        Some(FileRead { start, len: u32::try_from(len).ok()?, head: head as u32, direct })
    }
}

/// Why a request doesn't run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fails {
    /// It breaks the console's rules: the console's error for it.
    Invalid(i32),
    /// It asks for what the Core doesn't do yet: the kinds it asks for.
    Refused(Refused),
}

impl Fails {
    pub fn hresult(self) -> i32 {
        match self {
            Fails::Invalid(e) => e,
            Fails::Refused(_) => E_NOTIMPL,
        }
    }
}

/// The kinds of request the Core refuses, by index: BCPack BC1 to BC7, the four swizzle modes,
/// then a source of physical pages.
pub const REFUSED_KINDS: usize = BCPACK_MODES.len() + SWIZZLE_MODES.len() + 1;
const SOURCE_PAGES: usize = BCPACK_MODES.len() + SWIZZLE_MODES.len();

/// The refused kinds one request asks for, as a set of bits by index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused(u32);

impl Refused {
    pub fn kinds(self) -> impl Iterator<Item = usize> {
        (0..REFUSED_KINDS).filter(move |k| self.0 >> k & 1 != 0)
    }
}

/// The name of a refused kind.
pub fn refused_name(kind: usize) -> String {
    match kind {
        k if k < BCPACK_MODES.len() => format!("BCPack {}", BCPACK_MODES[k]),
        k if k < SOURCE_PAGES => format!("swizzle {}", SWIZZLE_MODES[k - BCPACK_MODES.len()]),
        _ => "source in physical pages".into(),
    }
}

/// Checks `r` for a queue whose requests read from `queue_source` and plans it. `bcpack` holds
/// the BCPack modes the Core unpacks, bit `m - 1` for mode `m`.
pub fn plan(r: &Request, queue_source: u64, bcpack: u8) -> Result<Plan, Fails> {
    let o = Options::decode(r.options);
    let invalid = |e| Err(Fails::Invalid(e));
    if o.reserved != 0 {
        return invalid(error::RESERVED_FIELDS);
    }
    if usize::from(o.bcpack) > BCPACK_MODES.len() {
        return invalid(error::INVALID_BCPACK_MODE);
    }
    if usize::from(o.swizzle) > SWIZZLE_MODES.len() {
        return invalid(error::INVALID_SWIZZLE_MODE);
    }
    let source = if o.source_memory { SOURCE_MEMORY } else { SOURCE_FILE };
    if source != queue_source || (o.source_pages && !o.source_memory) {
        return invalid(error::INVALID_SOURCE_TYPE);
    }
    if r.destination_size > MAX_DESTINATION_SIZE {
        return invalid(error::REQUEST_TOO_LARGE);
    }
    let decompresses = o.zlib || o.bcpack != 0;
    let sized = if decompresses { r.destination_size > r.source_size } else { r.destination_size == r.source_size };
    if !sized {
        return invalid(error::INVALID_DESTINATION_SIZE);
    }
    if (r.intermediate_size != 0) != (o.zlib && o.bcpack != 0) || r.intermediate_size >= r.destination_size {
        return invalid(error::INVALID_INTERMEDIATE_SIZE);
    }
    if r.destination == 0 || (o.source_memory && r.source == 0) {
        return invalid(error::ACCESS_VIOLATION);
    }
    let mut refused = 0u32;
    if o.bcpack != 0 && bcpack >> (o.bcpack - 1) & 1 == 0 {
        refused |= 1 << (o.bcpack - 1);
    }
    if o.swizzle != 0 {
        refused |= 1 << (BCPACK_MODES.len() + usize::from(o.swizzle) - 1);
    }
    if o.source_pages {
        refused |= 1 << SOURCE_PAGES;
    }
    if refused != 0 {
        return Err(Fails::Refused(Refused(refused)));
    }
    Ok(Plan {
        source: if o.source_memory { Source::Memory { address: r.source } } else { Source::File { offset: r.file_offset } },
        source_size: r.source_size,
        transform: match (o.zlib, o.bcpack) {
            (false, 0) => Transform::Copy,
            (true, 0) => Transform::Zlib,
            (false, mode) => Transform::Bcpack { mode },
            (true, mode) => Transform::ZlibBcpack { mode, intermediate: r.intermediate_size },
        },
        destination: r.destination,
        destination_size: r.destination_size,
        destination_page_offset: o.destination_pages.then_some(r.destination_page_offset as u32 & 0xffff),
    })
}

/// How many requests asked for each refused kind.
pub struct Refusals([AtomicU64; REFUSED_KINDS]);

impl Refusals {
    pub const fn new() -> Refusals {
        Refusals([const { AtomicU64::new(0) }; REFUSED_KINDS])
    }

    pub fn count(&self, refused: Refused) {
        for k in refused.kinds() {
            self.0[k].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Each kind asked for at least once, with its count, in index order.
    pub fn counts(&self) -> Vec<(String, u64)> {
        let _scope = owner_scope(Owner::Storage);
        (0..REFUSED_KINDS)
            .filter_map(|k| match self.0[k].load(Ordering::Relaxed) {
                0 => None,
                n => Some((refused_name(k), n)),
            })
            .collect()
    }
}

impl Default for Refusals {
    fn default() -> Refusals {
        Refusals::new()
    }
}

#[cfg(test)]
mod read_tests {
    use super::*;

    fn copy(destination: u64, source_size: u32, transform: Transform) -> Plan {
        Plan {
            source: Source::File { offset: 0 },
            source_size,
            transform,
            destination,
            destination_size: source_size,
            destination_page_offset: None,
        }
    }

    #[test]
    fn a_buffered_read_is_the_request_itself_and_a_copy_goes_straight_in() {
        let r = copy(0x1003, 77, Transform::Copy).file_read(0x5005, 1).unwrap();
        assert_eq!(r, FileRead { start: 0x5005, len: 77, head: 0, direct: true });
        let r = copy(0x1003, 77, Transform::Zlib).file_read(0x5005, 1).unwrap();
        assert!(!r.direct, "zlib lands in staging to be inflated");
    }

    #[test]
    fn an_unbuffered_read_covers_whole_sectors_and_goes_direct_only_when_all_three_are_aligned() {
        let unit = 4096;
        let r = copy(0x10_0000, 100, Transform::Copy).file_read(0x2010, unit).unwrap();
        assert_eq!(r, FileRead { start: 0x2000, len: 4096, head: 0x10, direct: false });
        let r = copy(0x10_0000, 4090, Transform::Copy).file_read(0x2010, unit).unwrap();
        assert_eq!((r.start, r.len, r.head), (0x2000, 8192, 0x10), "crossing a sector boundary takes both sectors");
        assert!(copy(0x10_0000, 8192, Transform::Copy).file_read(0x4000, unit).unwrap().direct);
        assert!(!copy(0x10_0010, 8192, Transform::Copy).file_read(0x4000, unit).unwrap().direct, "destination off a sector");
        assert!(!copy(0x10_0000, 8000, Transform::Copy).file_read(0x4000, unit).unwrap().direct, "size off a sector");
        assert!(!copy(0x10_0000, 8192, Transform::Zlib).file_read(0x4000, unit).unwrap().direct);
    }

    #[test]
    fn a_read_the_units_take_past_4_gib_is_refused() {
        assert_eq!(copy(0, u32::MAX, Transform::Copy).file_read(0x10, 4096), None);
        assert!(copy(0, u32::MAX, Transform::Copy).file_read(0x10, 1).is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(size: u32) -> Request {
        Request {
            options: 0,
            destination: 0x1000,
            destination_page_offset: 0,
            destination_size: size,
            source: 0x2000,
            file_offset: 64,
            source_size: size,
            intermediate_size: 0,
            cancellation_tag: 0,
            name: std::ptr::null(),
        }
    }

    #[test]
    fn a_plain_file_read_copies() {
        let p = plan(&file(4096), SOURCE_FILE, 0).unwrap();
        assert_eq!(
            (p.source, p.transform, p.destination, p.destination_size),
            (Source::File { offset: 64 }, Transform::Copy, 0x1000, 4096)
        );
    }

    #[test]
    fn zlib_inflates_into_a_larger_destination() {
        let r = Request { options: 1, destination_size: 8192, ..file(4096) };
        assert_eq!(plan(&r, SOURCE_FILE, 0).unwrap().transform, Transform::Zlib);
        let same = Request { options: 1, ..file(4096) };
        assert_eq!(plan(&same, SOURCE_FILE, 0), Err(Fails::Invalid(error::INVALID_DESTINATION_SIZE)));
    }

    #[test]
    fn bcpack_unpacks_in_the_modes_the_core_has_tables_for() {
        let bc7 = Request { options: 7 << 1, destination_size: 64, ..file(16) };
        assert_eq!(plan(&bc7, SOURCE_FILE, 0b111_1101).unwrap().transform, Transform::Bcpack { mode: 7 });
        let both = Request { options: 1 | 7 << 1, destination_size: 64, intermediate_size: 32, ..file(16) };
        assert_eq!(plan(&both, SOURCE_FILE, 0b111_1101).unwrap().transform, Transform::ZlibBcpack { mode: 7, intermediate: 32 });
        let bc2 = Request { options: 2 << 1, ..bc7 };
        assert!(matches!(plan(&bc2, SOURCE_FILE, 0b111_1101), Err(Fails::Refused(_))), "a mode it has no tables for");
        assert!(matches!(plan(&bc7, SOURCE_FILE, 0), Err(Fails::Refused(_))), "no tables");
    }

    #[test]
    fn a_memory_request_needs_a_memory_queue() {
        let r = Request { options: 1 << 22, ..file(16) };
        assert_eq!(plan(&r, SOURCE_FILE, 0), Err(Fails::Invalid(error::INVALID_SOURCE_TYPE)));
        assert_eq!(plan(&r, SOURCE_MEMORY, 0).unwrap().source, Source::Memory { address: 0x2000 });
        assert_eq!(plan(&file(16), SOURCE_MEMORY, 0), Err(Fails::Invalid(error::INVALID_SOURCE_TYPE)));
    }

    #[test]
    fn broken_rules_get_the_consoles_errors() {
        let cases = [
            (Request { options: 1 << 30, ..file(16) }, error::RESERVED_FIELDS),
            (Request { options: 8 << 1, destination_size: 32, ..file(16) }, error::INVALID_BCPACK_MODE),
            (Request { options: 5 << 5, ..file(16) }, error::INVALID_SWIZZLE_MODE),
            (Request { destination_size: 16, source_size: 17, ..file(16) }, error::INVALID_DESTINATION_SIZE),
            (file(MAX_DESTINATION_SIZE + 1), error::REQUEST_TOO_LARGE),
            (Request { intermediate_size: 4, ..file(16) }, error::INVALID_INTERMEDIATE_SIZE),
            (
                Request { options: 1 | 7 << 1, destination_size: 64, intermediate_size: u32::MAX, ..file(16) },
                error::INVALID_INTERMEDIATE_SIZE,
            ),
            (Request { options: 1 | 7 << 1, destination_size: 64, ..file(16) }, error::INVALID_INTERMEDIATE_SIZE),
            (Request { destination: 0, ..file(16) }, error::ACCESS_VIOLATION),
        ];
        for (r, e) in cases {
            assert_eq!(plan(&r, SOURCE_FILE, 0), Err(Fails::Invalid(e)), "{:#x}", r.options);
        }
    }

    #[test]
    fn what_the_core_lacks_is_refused_by_name_and_counted() {
        let r = Request { options: 1 | 7 << 1 | 2 << 5, destination_size: 64, intermediate_size: 32, ..file(16) };
        let Err(Fails::Refused(refused)) = plan(&r, SOURCE_FILE, 0) else { panic!("refused") };
        assert_eq!(Fails::Refused(refused).hresult(), E_NOTIMPL);
        let paged = Request { options: 1 << 22 | 1 << 23, ..file(16) };
        let Err(Fails::Refused(pages)) = plan(&paged, SOURCE_MEMORY, 0) else { panic!("refused") };
        let counts = Refusals::new();
        counts.count(refused);
        counts.count(refused);
        counts.count(pages);
        let names: Vec<_> = counts.counts();
        assert_eq!(names, [("BCPack BC7".to_owned(), 2), ("swizzle 4K+4K+24K".to_owned(), 2), ("source in physical pages".to_owned(), 1)]);
    }

    #[test]
    fn a_destination_in_physical_pages_is_planned_with_its_offset() {
        let r = Request { options: 1 << 21, destination_page_offset: 0x1_2340, ..file(16) };
        let p = plan(&r, SOURCE_FILE, 0).unwrap();
        assert_eq!((p.destination, p.destination_page_offset), (0x1000, Some(0x2340)), "the page array and the low 16 bits");
        assert_eq!(plan(&file(16), SOURCE_FILE, 0).unwrap().destination_page_offset, None);
    }
}
