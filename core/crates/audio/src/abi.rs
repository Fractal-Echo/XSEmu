//! The console's audio ABI as values: the APU heap's flags and errors, the audio coprocessor's
//! (ACP) commands, messages and errors, each command's data size, the SHAPE context sizes, and
//! the XMA context's fields with the update mask bit that names each. Checked against the
//! console's headers by a probe that printed sizes, offsets and values, never their text.

pub const S_OK: i32 = 0;
pub const E_NOTIMPL: i32 = 0x8000_4001_u32 as i32;
pub const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
pub const E_OUTOFMEMORY: i32 = 0x8007_000E_u32 as i32;

/// `ApuAlloc`'s flags: one of the two heaps.
pub const ALLOC_CACHED: u32 = 1;
pub const ALLOC_NONCACHED: u32 = 2;

/// The APU heap's errors (facility 0xACA).
pub const APU_E_HEAP_ALREADY_ALLOCATED: i32 = 0x8ACA_0001_u32 as i32;
pub const APU_E_HEAP_NOT_ALLOCATED: i32 = 0x8ACA_0002_u32 as i32;

/// The coprocessor's errors (facility 0xAC8) that the Core returns.
pub const ACP_E_ALREADY_ALLOCATED: i32 = 0x8AC8_0001_u32 as i32;
pub const ACP_E_NOT_ALLOCATED: i32 = 0x8AC8_0002_u32 as i32;
pub const ACP_E_QUEUE_FULL: i32 = 0x8AC8_0003_u32 as i32;
pub const ACP_E_ALREADY_CONNECTED: i32 = 0x8AC8_0009_u32 as i32;
pub const ACP_E_NOT_CONNECTED: i32 = 0x8AC8_000A_u32 as i32;
pub const ACP_E_INVALID_XMA_CONTEXT: i32 = 0x8AC8_000C_u32 as i32;
pub const ACP_E_STILL_CONNECTED: i32 = 0x8AC8_0010_u32 as i32;
pub const ACP_E_INVALID_COMMAND_TYPE: i32 = 0x8AC8_0011_u32 as i32;

/// The heap made when an APU or ACP function comes before `ApuCreateHeap` (64 MiB cached and
/// "about 1 MB" non-cached, enough for the most contexts of every kind), and the non-cached size
/// `ApuCreateHeap` takes for 0. The Core's non-cached default is 1.25 MiB: the most contexts of
/// every kind take 1,130,496 bytes.
pub const DEFAULT_CACHED: u32 = 64 << 20;
pub const DEFAULT_NONCACHED: u32 = 1280 << 10;

/// `SubmitCommand`'s audio frame: as soon as possible, or at the start of the next frame.
pub const FRAME_ASAP: u32 = u32::MAX;
pub const FRAME_NEXT: u32 = 0;

/// One audio frame: 128 samples at 48 kHz.
pub const SAMPLE_RATE: u32 = 48_000;
pub const FRAME_SAMPLES: u32 = 128;

/// The coprocessor's commands, in the console's numbering (1 to 27).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Command {
    LoadShapeFlowgraph = 1,
    RegisterMessage,
    UnregisterMessage,
    StartFlowgraph,
    EnableXmaContext,
    EnableXmaContexts,
    DisableXmaContext,
    DisableXmaContexts,
    UpdateSrcContext,
    UpdateEqCompContext,
    UpdateFiltVolContext,
    UpdateDmaContext,
    UpdatePcmContext,
    UpdateXmaContext,
    IncrementDmaWritePointer,
    IncrementDmaReadPointer,
    IncrementPcmWritePointer,
    IncrementXmaWriteBufferOffsetRead,
    UpdateXmaReadBuffer,
    UpdateAllContexts,
    UpdateSrcContexts,
    UpdateEqCompContexts,
    UpdateFiltVolContexts,
    UpdateDmaReadContexts,
    UpdateDmaWriteContexts,
    UpdatePcmContexts,
    UpdateXmaContexts,
}

impl Command {
    pub const ALL: [Command; 27] = [
        Command::LoadShapeFlowgraph,
        Command::RegisterMessage,
        Command::UnregisterMessage,
        Command::StartFlowgraph,
        Command::EnableXmaContext,
        Command::EnableXmaContexts,
        Command::DisableXmaContext,
        Command::DisableXmaContexts,
        Command::UpdateSrcContext,
        Command::UpdateEqCompContext,
        Command::UpdateFiltVolContext,
        Command::UpdateDmaContext,
        Command::UpdatePcmContext,
        Command::UpdateXmaContext,
        Command::IncrementDmaWritePointer,
        Command::IncrementDmaReadPointer,
        Command::IncrementPcmWritePointer,
        Command::IncrementXmaWriteBufferOffsetRead,
        Command::UpdateXmaReadBuffer,
        Command::UpdateAllContexts,
        Command::UpdateSrcContexts,
        Command::UpdateEqCompContexts,
        Command::UpdateFiltVolContexts,
        Command::UpdateDmaReadContexts,
        Command::UpdateDmaWriteContexts,
        Command::UpdatePcmContexts,
        Command::UpdateXmaContexts,
    ];

    pub fn from_u32(v: u32) -> Option<Command> {
        Command::ALL.get(usize::try_from(v).ok()?.checked_sub(1)?).copied()
    }

    /// Bytes of the command's data structure (0: it takes none).
    pub fn data_bytes(self) -> usize {
        use Command::*;
        match self {
            LoadShapeFlowgraph => 16,
            RegisterMessage | UnregisterMessage => 4,
            StartFlowgraph => 0,
            EnableXmaContext | DisableXmaContext => 4,
            EnableXmaContexts | DisableXmaContexts => 64,
            UpdateSrcContext | UpdateEqCompContext | UpdateFiltVolContext | UpdateDmaContext | UpdatePcmContext | UpdateXmaContext => 12,
            IncrementDmaWritePointer | IncrementDmaReadPointer | IncrementPcmWritePointer | IncrementXmaWriteBufferOffsetRead => 8,
            UpdateXmaReadBuffer => 24,
            UpdateAllContexts => 112,
            UpdateSrcContexts
            | UpdateEqCompContexts
            | UpdateFiltVolContexts
            | UpdateDmaReadContexts
            | UpdateDmaWriteContexts
            | UpdatePcmContexts
            | UpdateXmaContexts => 16,
        }
    }

    pub fn name(self) -> &'static str {
        use Command::*;
        match self {
            LoadShapeFlowgraph => "LOAD_SHAPE_FLOWGRAPH",
            RegisterMessage => "REGISTER_MESSAGE",
            UnregisterMessage => "UNREGISTER_MESSAGE",
            StartFlowgraph => "START_FLOWGRAPH",
            EnableXmaContext => "ENABLE_XMA_CONTEXT",
            EnableXmaContexts => "ENABLE_XMA_CONTEXTS",
            DisableXmaContext => "DISABLE_XMA_CONTEXT",
            DisableXmaContexts => "DISABLE_XMA_CONTEXTS",
            UpdateSrcContext => "UPDATE_SRC_CONTEXT",
            UpdateEqCompContext => "UPDATE_EQCOMP_CONTEXT",
            UpdateFiltVolContext => "UPDATE_FILTVOL_CONTEXT",
            UpdateDmaContext => "UPDATE_DMA_CONTEXT",
            UpdatePcmContext => "UPDATE_PCM_CONTEXT",
            UpdateXmaContext => "UPDATE_XMA_CONTEXT",
            IncrementDmaWritePointer => "INCREMENT_DMA_WRITE_POINTER",
            IncrementDmaReadPointer => "INCREMENT_DMA_READ_POINTER",
            IncrementPcmWritePointer => "INCREMENT_PCM_WRITE_POINTER",
            IncrementXmaWriteBufferOffsetRead => "INCREMENT_XMA_WRITE_BUFFER_OFFSET_READ",
            UpdateXmaReadBuffer => "UPDATE_XMA_READ_BUFFER",
            UpdateAllContexts => "UPDATE_ALL_CONTEXTS",
            UpdateSrcContexts => "UPDATE_SRC_CONTEXTS",
            UpdateEqCompContexts => "UPDATE_EQCOMP_CONTEXTS",
            UpdateFiltVolContexts => "UPDATE_FILTVOL_CONTEXTS",
            UpdateDmaReadContexts => "UPDATE_DMA_READ_CONTEXTS",
            UpdateDmaWriteContexts => "UPDATE_DMA_WRITE_CONTEXTS",
            UpdatePcmContexts => "UPDATE_PCM_CONTEXTS",
            UpdateXmaContexts => "UPDATE_XMA_CONTEXTS",
        }
    }
}

/// Message types, a bit each, as titles register for them.
pub const MSG_AUDIO_FRAME_START: u32 = 0x01;
pub const MSG_FLOWGRAPH_COMPLETED: u32 = 0x02;
pub const MSG_SRC_BLOCKED: u32 = 0x04;
pub const MSG_DMA_BLOCKED: u32 = 0x08;
pub const MSG_COMMAND_COMPLETED: u32 = 0x10;
pub const MSG_FLOWGRAPH_TERMINATED: u32 = 0x20;
pub const MSG_ERROR: u32 = 0x40;
pub const MSG_DISCONNECTED: u32 = 0x80;
pub const MSG_MASK: u32 = 0xff;

/// `ACP_MESSAGE`: the type, messages dropped before it for a full queue, a time in microseconds,
/// and 16 bytes that depend on the type (4-byte packed: a command's 64-bit id sits at byte 4).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Message {
    pub kind: u32,
    pub dropped: u32,
    pub usec: u32,
    pub data: [u32; 4],
}

/// `ApuHeapState`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapState {
    pub bytes_free: u32,
    pub bytes_allocated: u32,
    pub bytes_lost: u32,
    pub largest_free_block: u32,
    pub allocations: u32,
}

/// The SHAPE context kinds, in the order of `SHAPE_CONTEXTS`' counts, arrays and addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Src,
    EqComp,
    FiltVol,
    Dma,
    Xma,
    Pcm,
}

impl Kind {
    pub const ALL: [Kind; 6] = [Kind::Src, Kind::EqComp, Kind::FiltVol, Kind::Dma, Kind::Xma, Kind::Pcm];

    /// The most contexts of this kind.
    pub fn max(self) -> u32 {
        match self {
            Kind::Xma => 512,
            Kind::Pcm => 3584,
            _ => 4096,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Src => "SRC",
            Kind::EqComp => "EQ/Comp",
            Kind::FiltVol => "Filt/Vol",
            Kind::Dma => "DMA",
            Kind::Xma => "XMA",
            Kind::Pcm => "PCM",
        }
    }

    /// Bytes of one context.
    pub fn context_bytes(self) -> usize {
        match self {
            Kind::Src => 32,
            Kind::EqComp => 160,
            Kind::FiltVol => 32,
            Kind::Dma => 16,
            Kind::Xma => 64,
            Kind::Pcm => 32,
        }
    }
}

/// `SHAPE_CONTEXTS`: the counts the title asks for, then the arrays and their APU addresses the
/// allocation fills in.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ShapeContexts {
    pub counts: [u32; 6],
    pub arrays: [*mut u8; 6],
    pub apu: [u32; 6],
}

/// A bit field in a context's 32-bit words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field {
    pub word: usize,
    pub shift: u32,
    pub bits: u32,
}

impl Field {
    const fn new(word: usize, shift: u32, bits: u32) -> Field {
        Field { word, shift, bits }
    }

    pub fn mask(self) -> u32 {
        if self.bits == 32 { u32::MAX } else { ((1u32 << self.bits) - 1) << self.shift }
    }

    pub fn get(self, words: &[u32]) -> u32 {
        (words[self.word] & self.mask()) >> self.shift
    }

    pub fn set(self, words: &mut [u32], value: u32) {
        let mask = self.mask();
        words[self.word] = (words[self.word] & !mask) | ((value << self.shift) & mask);
    }
}

/// `SHAPE_XMA_CONTEXT` (64 bytes, 16 words).
pub mod xma {
    use super::Field;

    pub const WORDS: usize = 16;
    pub const SIZE_READ0: Field = Field::new(0, 0, 12);
    pub const NUM_LOOPS: Field = Field::new(0, 12, 8);
    pub const VALID_BUFFER: Field = Field::new(0, 20, 2);
    pub const VALID_BUFFER0: Field = Field::new(0, 20, 1);
    pub const VALID_BUFFER1: Field = Field::new(0, 21, 1);
    pub const SIZE_WRITE: Field = Field::new(0, 22, 5);
    pub const OFFSET_WRITE: Field = Field::new(0, 27, 5);
    pub const SIZE_READ1: Field = Field::new(1, 0, 12);
    pub const LOOP_SUBFRAME_END: Field = Field::new(1, 12, 2);
    pub const LOOP_SUBFRAME_SKIP: Field = Field::new(1, 17, 3);
    pub const NUM_SUBFRAMES_TO_DECODE: Field = Field::new(1, 20, 4);
    pub const NUM_SUBFRAMES_TO_SKIP: Field = Field::new(1, 24, 3);
    pub const SAMPLE_RATE: Field = Field::new(1, 27, 2);
    pub const NUM_CHANNELS: Field = Field::new(1, 29, 1);
    pub const VALID_WRITE: Field = Field::new(1, 31, 1);
    pub const OFFSET_READ: Field = Field::new(2, 0, 26);
    pub const ERROR_STATUS: Field = Field::new(2, 26, 5);
    pub const ERROR_SET: Field = Field::new(2, 31, 1);
    pub const LOOP_START_OFFSET: Field = Field::new(3, 0, 26);
    pub const PARSER_ERROR_STATUS: Field = Field::new(3, 26, 5);
    pub const PARSER_ERROR_SET: Field = Field::new(3, 31, 1);
    pub const LOOP_END_OFFSET: Field = Field::new(4, 0, 26);
    pub const PACKET_METADATA: Field = Field::new(4, 26, 5);
    pub const CURRENT_BUFFER: Field = Field::new(4, 31, 1);
    pub const PTR_READ0: Field = Field::new(5, 0, 32);
    pub const PTR_READ1: Field = Field::new(6, 0, 32);
    pub const PTR_WRITE: Field = Field::new(7, 0, 32);
    pub const PTR_OVERLAP_ADD: Field = Field::new(8, 0, 32);
    pub const WRITE_BUFFER_OFFSET_READ: Field = Field::new(9, 0, 5);

    /// `UPDATE_XMA_CONTEXT`'s mask: each bit copies one field from the title's context data.
    pub const UPDATES: [(u32, Field); 25] = [
        (0x0000_0001, SIZE_READ0),
        (0x0000_0002, SIZE_READ1),
        (0x0000_0004, NUM_LOOPS),
        (0x0000_0008, VALID_BUFFER),
        (0x0000_0010, VALID_BUFFER0),
        (0x0000_0020, VALID_BUFFER1),
        (0x0000_0040, SIZE_WRITE),
        (0x0000_0080, LOOP_SUBFRAME_END),
        (0x0000_0100, LOOP_SUBFRAME_SKIP),
        (0x0000_0200, NUM_SUBFRAMES_TO_DECODE),
        (0x0000_0400, NUM_SUBFRAMES_TO_SKIP),
        (0x0000_0800, SAMPLE_RATE),
        (0x0000_1000, NUM_CHANNELS),
        (0x0000_2000, VALID_WRITE),
        (0x0000_4000, OFFSET_READ),
        (0x0000_8000, LOOP_START_OFFSET),
        (0x0001_0000, LOOP_END_OFFSET),
        (0x0002_0000, PACKET_METADATA),
        (0x0004_0000, CURRENT_BUFFER),
        (0x0008_0000, PTR_READ0),
        (0x0010_0000, PTR_READ1),
        (0x0020_0000, PTR_WRITE),
        (0x0040_0000, PTR_OVERLAP_ADD),
        (0x0080_0000, WRITE_BUFFER_OFFSET_READ),
        (0x0100_0000, OFFSET_WRITE),
    ];

    /// `ACP_COMMAND_UPDATE_XMA_CONTEXT_ENTRY`'s bytes: the index, both read pointers, both read
    /// sizes (u16), the write buffer's read offset (u16) and valid bits OR'd in (u16).
    pub const ENTRY_BYTES: usize = 20;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_match_the_console() {
        assert_eq!(size_of::<Message>(), 28);
        assert_eq!(size_of::<HeapState>(), 20);
        assert_eq!(size_of::<ShapeContexts>(), 96);
        assert_eq!(std::mem::offset_of!(ShapeContexts, arrays), 24);
        assert_eq!(std::mem::offset_of!(ShapeContexts, apu), 72);
        assert_eq!(Kind::ALL.map(Kind::context_bytes), [32, 160, 32, 16, 64, 32]);
        let most: usize = Kind::ALL.iter().map(|k| k.max() as usize * k.context_bytes()).sum();
        assert_eq!(most, 1_130_496);
        assert!(most + 6 * 256 <= DEFAULT_NONCACHED as usize);
    }

    #[test]
    fn commands_are_numbered_like_the_console() {
        for (i, c) in Command::ALL.iter().enumerate() {
            assert_eq!(*c as u32, i as u32 + 1);
            assert_eq!(Command::from_u32(i as u32 + 1), Some(*c));
        }
        assert_eq!(Command::from_u32(0), None);
        assert_eq!(Command::from_u32(28), None);
        assert_eq!(Command::UpdateXmaReadBuffer as u32, 19);
        assert_eq!(Command::UpdateAllContexts.data_bytes(), 112);
    }

    #[test]
    fn xma_fields_cover_their_words_without_overlap() {
        let mut used = [0u32; xma::WORDS];
        for (_, f) in xma::UPDATES {
            if f == xma::VALID_BUFFER0 || f == xma::VALID_BUFFER1 {
                continue;
            }
            assert_eq!(used[f.word] & f.mask(), 0, "{f:?}");
            used[f.word] |= f.mask();
        }
        let mut words = [0u32; xma::WORDS];
        xma::OFFSET_WRITE.set(&mut words, 31);
        xma::SIZE_WRITE.set(&mut words, 5);
        assert_eq!(words[0], 31 << 27 | 5 << 22);
        assert_eq!(xma::OFFSET_WRITE.get(&words), 31);
        xma::PTR_WRITE.set(&mut words, 0xdead_beef);
        assert_eq!(words[7], 0xdead_beef);
    }
}
