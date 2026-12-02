//! The console's DirectStorage ABI as values (`xcrdapi.dll`, the GDK's `dstorage_xs.h`): the
//! interface IDs, each interface's methods in slot order, the structures a title passes and
//! receives with their sizes and offsets, the request options' bit fields and the errors. The
//! console's DirectStorage is its own API, not the PC's `dstorage.dll`: other interfaces, other
//! request layout, BCPack and swizzling in the request.

/// A COM interface ID, laid out as Windows lays out a `GUID`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl Guid {
    /// Reads the registry form `XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX`.
    pub const fn parse(s: &str) -> Guid {
        let b = s.as_bytes();
        assert!(b.len() == 36 && b[8] == b'-' && b[13] == b'-' && b[18] == b'-' && b[23] == b'-');
        let mut data4 = [0u8; 8];
        let mut i = 0;
        while i < 8 {
            let at = if i < 2 { 19 + i * 2 } else { 24 + (i - 2) * 2 };
            data4[i] = hex(b, at, 2) as u8;
            i += 1;
        }
        Guid { data1: hex(b, 0, 8) as u32, data2: hex(b, 9, 4) as u16, data3: hex(b, 14, 4) as u16, data4 }
    }
}

const fn hex(b: &[u8], at: usize, len: usize) -> u64 {
    let mut v = 0u64;
    let mut i = 0;
    while i < len {
        let c = b[at + i];
        let d = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            _ => panic!("not a hex digit"),
        };
        v = v << 4 | d as u64;
        i += 1;
    }
    v
}

/// An interface: its ID, the interface it extends, and its own methods in slot order.
pub struct Interface {
    pub name: &'static str,
    pub iid: Guid,
    pub base: Option<&'static Interface>,
    pub methods: &'static [&'static str],
}

impl Interface {
    /// The slot of `method` in the interface's table, counting `IUnknown`'s three and the bases'.
    pub const fn slot(&self, method: &str) -> usize {
        let mut i = 0;
        while i < self.methods.len() {
            if eq(self.methods[i], method) {
                return self.first() + i;
            }
            i += 1;
        }
        match self.base {
            Some(base) => base.slot(method),
            None => panic!("no such method"),
        }
    }

    /// The slot of the interface's first own method.
    const fn first(&self) -> usize {
        match self.base {
            Some(base) => base.slots(),
            None => 3,
        }
    }

    /// The number of slots in the interface's table.
    pub const fn slots(&self) -> usize {
        self.first() + self.methods.len()
    }

    /// Whether `iid` names this interface or one it extends.
    pub fn is_or_extends(&self, iid: &Guid) -> bool {
        *iid == self.iid || self.base.is_some_and(|b| b.is_or_extends(iid))
    }
}

const fn eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

pub const IUNKNOWN: Guid = Guid::parse("00000000-0000-0000-C000-000000000046");

pub const FACTORY: Interface = Interface {
    name: "IDStorageFactoryX",
    iid: Guid::parse("fb3b54ac-bf82-463a-b777-73195837864d"),
    base: None,
    methods: &["CreateQueue", "OpenFile", "CreateStatusArray", "SetCpuAffinity", "SetDebugFlags", "SetStagingBufferSize"],
};

pub const FACTORY1: Interface = Interface {
    name: "IDStorageFactoryX1",
    iid: Guid::parse("c74c2a5b-1e43-46a5-a224-9116358e1118"),
    base: Some(&FACTORY),
    methods: &["GetStats"],
};

pub const FACTORY2: Interface = Interface {
    name: "IDStorageFactoryX2",
    iid: Guid::parse("62959d11-d45f-4884-a0a3-f7862ea243ae"),
    base: Some(&FACTORY1),
    methods: &["CreateQueue1"],
};

pub const FILE: Interface = Interface {
    name: "IDStorageFileX",
    iid: Guid::parse("43704f9f-27c6-4a9f-8815-d16527894df4"),
    base: None,
    methods: &["Close", "GetHandle"],
};

pub const STATUS_ARRAY: Interface = Interface {
    name: "IDStorageStatusArrayX",
    iid: Guid::parse("cd66d752-2786-44f7-9070-e2a6fdad3f1b"),
    base: None,
    methods: &["IsComplete", "GetHResult"],
};

pub const QUEUE: Interface = Interface {
    name: "IDStorageQueueX",
    iid: Guid::parse("a3f6649a-8c2c-4b3a-8b6e-10186a04b9bc"),
    base: None,
    methods: &[
        "EnqueueRequest",
        "EnqueueStatus",
        "EnqueueSignal",
        "Submit",
        "CancelRequestsWithTag",
        "Close",
        "GetErrorEvent",
        "RetrieveErrorRecord",
        "Query",
    ],
};

pub const QUEUE1: Interface = Interface {
    name: "IDStorageQueueX1",
    iid: Guid::parse("3c02cb0c-c050-4195-99a1-a1ce94ba33c5"),
    base: Some(&QUEUE),
    methods: &["EnqueueSetEvent"],
};

pub const QUEUE2: Interface = Interface {
    name: "IDStorageQueueX2",
    iid: Guid::parse("3af5c948-6297-426c-bffc-8f18959fb87b"),
    base: Some(&QUEUE1),
    methods: &["Query1"],
};

pub const S_OK: i32 = 0;
pub const E_NOTIMPL: i32 = 0x8000_4001_u32 as i32;
pub const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
pub const E_POINTER: i32 = 0x8000_4003_u32 as i32;
pub const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
pub const E_OUTOFMEMORY: i32 = 0x8007_000E_u32 as i32;
pub const E_PENDING: i32 = 0x8000_000A_u32 as i32;

/// The console's DirectStorage errors (facility 2340, `dstorageerr.h`): the code is `0x8924_0000 | n`.
pub mod error {
    const fn e(n: u32) -> i32 {
        (0x8924_0000 | n) as i32
    }
    pub const INVALID_QUEUE_CAPACITY: i32 = e(0x03);
    pub const END_OF_FILE: i32 = e(0x07);
    pub const REQUEST_TOO_LARGE: i32 = e(0x08);
    pub const ACCESS_VIOLATION: i32 = e(0x09);
    pub const UNSUPPORTED_FILE: i32 = e(0x0A);
    pub const FILE_NOT_OPEN: i32 = e(0x0B);
    pub const RESERVED_FIELDS: i32 = e(0x0C);
    pub const INVALID_BCPACK_MODE: i32 = e(0x0D);
    pub const INVALID_SWIZZLE_MODE: i32 = e(0x0E);
    pub const INVALID_DESTINATION_SIZE: i32 = e(0x0F);
    pub const QUEUE_CLOSED: i32 = e(0x10);
    pub const INVALID_QUEUE_PRIORITY: i32 = e(0x13);
    pub const INDEX_BOUND: i32 = e(0x15);
    pub const INVALID_FILE_OFFSET: i32 = e(0x1A);
    pub const INVALID_SOURCE_TYPE: i32 = e(0x1B);
    pub const INVALID_INTERMEDIATE_SIZE: i32 = e(0x1C);
    pub const INVALID_STAGING_BUFFER_SIZE: i32 = e(0x20);
    pub const INVALID_FENCE: i32 = e(0x22);
    pub const INVALID_STATUS_ARRAY: i32 = e(0x23);
    pub const DECOMPRESSION_ERROR: i32 = e(0x30);
    pub const ZLIB_BAD_HEADER: i32 = e(0x31);
    pub const ZLIB_BAD_DATA: i32 = e(0x32);
    pub const ZLIB_PARITY_FAIL: i32 = e(0x33);
}

/// A queue holds at least this many entries and at most `MAX_QUEUE_CAPACITY`.
pub const MIN_QUEUE_CAPACITY: u16 = 0x80;
pub const MAX_QUEUE_CAPACITY: u16 = 0x2000;
/// The most bytes one request writes.
pub const MAX_DESTINATION_SIZE: u32 = 0x200_0000;
/// The longest request name an error record keeps, with its NUL.
pub const MAX_REQUEST_NAME: usize = 64;
/// The longest file name an error record keeps, with its NUL (`MAX_PATH`).
pub const MAX_PATH: usize = 260;

/// A queue's priority (`DSTORAGE_PRIORITY`): low -1, normal 0, high 1, realtime 2.
pub const PRIORITY_LOW: i8 = -1;
pub const PRIORITY_REALTIME: i8 = 2;
pub const PRIORITY_COUNT: usize = 4;

/// Where a queue's requests read from (`DSTORAGE_REQUEST_SOURCE_TYPE`).
pub const SOURCE_FILE: u64 = 0;
pub const SOURCE_MEMORY: u64 = 1;

/// Valid staging buffer sizes: 0, or 16 to 32 MiB in 4 MiB steps.
pub fn staging_size_valid(size: u32) -> bool {
    const MIB: u32 = 1 << 20;
    size == 0 || ((16 * MIB..=32 * MIB).contains(&size) && size.is_multiple_of(4 * MIB))
}

/// `DSTORAGE_QUEUE_DESC`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct QueueDesc {
    pub source_type: u64,
    pub capacity: u16,
    pub priority: i8,
    pub name: *const u8,
}

/// `DSTORAGE_QUEUE_DESC1`: the first form with the queue's options (bit 0: auto submit disabled).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct QueueDesc1 {
    pub desc: QueueDesc,
    pub options: u64,
}

/// `DSTORAGE_QUEUE_INFO`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct QueueInfo {
    pub desc: QueueDesc,
    pub empty_slots: u16,
    pub until_auto_submit: u16,
}

/// `DSTORAGE_QUEUE_INFO1`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct QueueInfo1 {
    pub desc: QueueDesc1,
    pub empty_slots: u16,
    pub until_auto_submit: u16,
}

pub const AUTO_SUBMIT_DISABLED: u64 = 1;

/// `DSTORAGE_REQUEST`. The destination is an address, or with `DestinationIsPhysicalPages` an
/// array of physical page numbers and an offset into the first; the source is a file and an
/// offset, an address, or physical pages likewise.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Request {
    pub options: u64,
    pub destination: u64,
    /// The offset into the first destination page: its low 16 bits.
    pub destination_page_offset: u64,
    pub destination_size: u32,
    /// The file object, the source address or the source page array.
    pub source: u64,
    /// The file offset, or the source page offset (its low 16 bits).
    pub file_offset: u64,
    pub source_size: u32,
    /// The size of the BCPack data between zlib and BCPack, when a request has both.
    pub intermediate_size: u32,
    pub cancellation_tag: u64,
    pub name: *const u8,
}

/// `DSTORAGE_COMMAND_TYPE`.
pub const COMMAND_REQUEST: i32 = 0;
pub const COMMAND_STATUS: i32 = 1;
pub const COMMAND_SIGNAL: i32 = 2;
pub const COMMAND_EVENT: i32 = 3;

/// The failed request in an error record.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FailedRequest {
    pub options: u64,
    pub destination: u64,
    pub destination_size: u32,
    pub filename: [u16; MAX_PATH],
    pub file_offset: u64,
    pub source: u64,
    pub source_size: u32,
    pub cancellation_tag: u64,
    pub name: [u8; MAX_REQUEST_NAME],
}

/// The parameters of the failed command, by its type.
#[repr(C)]
#[derive(Clone, Copy)]
pub union FailedCommand {
    pub request: FailedRequest,
    /// A status array and index, a fence and value, or an event: two words.
    pub other: [u64; 2],
}

/// The first failed command in an error record.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FirstFailure {
    pub hresult: i32,
    pub command_type: i32,
    pub command: FailedCommand,
}

/// `DSTORAGE_ERROR_RECORD`: the failures since the last record, and the first of them.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ErrorRecord {
    pub failure_count: u32,
    pub first: FirstFailure,
}

/// `DSTORAGE_PRIORITY_STATS`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PriorityStats {
    pub current_queues: u32,
    pub max_queues: u32,
    pub cumulative_queues: u32,
    pub total_status: u32,
    pub total_fences: u32,
    pub pending_requests: u32,
    pub total_requests: u32,
    pub total_source_bytes: u64,
    pub total_destination_bytes: u64,
}

/// `DSTORAGE_STATS`: per priority (low, normal, high, realtime), then the whole system's.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub priority: [PriorityStats; PRIORITY_COUNT],
    pub current_open_disks: u8,
    pub max_open_disks: u8,
    pub cumulative_open_disks: u32,
    pub pending_storage_requests: u32,
    pub total_storage_requests: u32,
    pub storage_retries: u32,
    pub storage_errors: u32,
    pub pending_decompression_requests: u32,
    pub total_decompression_requests: u32,
    pub decompression_errors: u32,
    pub staging_buffer_stalls: u32,
    pub current_open_files: u32,
    pub max_open_files: u32,
    pub cumulative_open_files: u32,
    pub current_title_memory: u32,
    pub max_title_memory: u32,
    pub error_count: u32,
}

const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<QueueDesc>() == 24 && size_of::<QueueDesc1>() == 32);
    assert!(size_of::<QueueInfo>() == 32 && offset_of!(QueueInfo, empty_slots) == 24);
    assert!(size_of::<QueueInfo1>() == 40 && offset_of!(QueueInfo1, empty_slots) == 32);
    assert!(size_of::<Request>() == 72);
    assert!(offset_of!(Request, destination_size) == 24 && offset_of!(Request, source) == 32 && offset_of!(Request, file_offset) == 40);
    assert!(offset_of!(Request, source_size) == 48 && offset_of!(Request, cancellation_tag) == 56 && offset_of!(Request, name) == 64);
    assert!(offset_of!(ErrorRecord, first) == 8 && offset_of!(FirstFailure, command) == 8);
    assert!(offset_of!(FailedRequest, filename) == 20 && offset_of!(FailedRequest, file_offset) == 544);
    assert!(offset_of!(FailedRequest, name) == 576 && size_of::<ErrorRecord>() == 656);
    assert!(size_of::<PriorityStats>() == 48 && size_of::<Stats>() == 256 && offset_of!(Stats, cumulative_open_disks) == 196);
};

/// A request's options (`DSTORAGE_REQUEST_OPTIONS`), one 64-bit word of bit fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// Bit 0: inflate an RFC 1950 (zlib) stream.
    pub zlib: bool,
    /// Bits 1-4: the BCPack mode, 0 for none, 1 to 7 for BC1 to BC7.
    pub bcpack: u8,
    /// Bits 5-20: the swizzle mode, 0 for none.
    pub swizzle: u16,
    /// Bit 21: the destination is an array of physical pages.
    pub destination_pages: bool,
    /// Bit 22: the source is memory, not a file.
    pub source_memory: bool,
    /// Bit 23: a memory source is an array of physical pages.
    pub source_pages: bool,
    /// Bits 24-63, which must be 0.
    pub reserved: u64,
}

impl Options {
    pub fn decode(word: u64) -> Options {
        Options {
            zlib: word & 1 != 0,
            bcpack: (word >> 1 & 0xF) as u8,
            swizzle: (word >> 5 & 0xFFFF) as u16,
            destination_pages: word >> 21 & 1 != 0,
            source_memory: word >> 22 & 1 != 0,
            source_pages: word >> 23 & 1 != 0,
            reserved: word >> 24,
        }
    }
}

/// The BCPack modes, by value (1 to 7).
pub const BCPACK_MODES: [&str; 7] = ["BC1", "BC2", "BC3", "BC4", "BC5", "BC6H", "BC7"];

/// The swizzle modes, by value (1 to 4): the interleave of the output.
pub const SWIZZLE_MODES: [&str; 4] = ["4K+4K+8K", "4K+4K+24K", "4K+12K+4K+4K+8K", "4K+12K+4K+12K"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interface_ids_parse() {
        let g = FACTORY.iid;
        assert_eq!((g.data1, g.data2, g.data3), (0xfb3b54ac, 0xbf82, 0x463a));
        assert_eq!(g.data4, [0xb7, 0x77, 0x73, 0x19, 0x58, 0x37, 0x86, 0x4d]);
    }

    #[test]
    fn extended_interfaces_continue_their_bases_slots() {
        assert_eq!(FACTORY.slot("CreateQueue"), 3);
        assert_eq!(FACTORY.slot("SetStagingBufferSize"), 8);
        assert_eq!(FACTORY2.slot("GetStats"), 9);
        assert_eq!(FACTORY2.slot("CreateQueue1"), 10);
        assert_eq!(FACTORY2.slots(), 11);
        assert_eq!(QUEUE.slot("Query"), 11);
        assert_eq!(QUEUE2.slot("EnqueueSetEvent"), 12);
        assert_eq!((QUEUE2.slot("Query1"), QUEUE2.slots()), (13, 14));
        assert_eq!((FILE.slots(), STATUS_ARRAY.slots()), (5, 5));
        assert!(QUEUE2.is_or_extends(&QUEUE.iid) && QUEUE2.is_or_extends(&QUEUE1.iid) && !QUEUE.is_or_extends(&QUEUE1.iid));
    }

    #[test]
    fn options_unpack_their_bit_fields() {
        let word = 1 | 7 << 1 | 3 << 5 | 1 << 21 | 1 << 22 | 1 << 23;
        let o = Options::decode(word);
        assert_eq!(
            (o.zlib, o.bcpack, o.swizzle, o.destination_pages, o.source_memory, o.source_pages, o.reserved),
            (true, 7, 3, true, true, true, 0)
        );
        assert_eq!(Options::decode(1 << 24).reserved, 1);
        assert_eq!(Options::decode(0), Options::decode(0));
        assert_eq!(Options::decode(0xFFFF << 5).swizzle, 0xFFFF);
    }

    #[test]
    fn errors_carry_the_console_facility() {
        assert_eq!(error::END_OF_FILE as u32, 0x8924_0007);
        assert_eq!(error::ZLIB_PARITY_FAIL as u32, 0x8924_0033);
    }

    #[test]
    fn staging_sizes_are_zero_or_16_to_32_mib_in_4_mib_steps() {
        assert!(staging_size_valid(0) && staging_size_valid(16 << 20) && staging_size_valid(32 << 20));
        assert!(!staging_size_valid(12 << 20) && !staging_size_valid(18 << 20) && !staging_size_valid(36 << 20));
    }
}
