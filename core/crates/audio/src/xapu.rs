//! \`xapu\`, the console's audio decoder: Opus packets in, float PCM out, and its sample-rate
//! converter (Opus decoded then converted, or the title's float PCM converted) at a pitch that
//! ramps toward each command's target.
//!
//! A title connects for one kind of processing and gets a block of memory for its packets and
//! output (the base data, the only memory the decoder reads or writes). It queues commands per
//! stream (activate, process, notify, reset, deactivate) and dequeues one result per command. The
//! Core's thread \`audio.xapu\` carries the commands out in the order they were queued, so a
//! result is pending until its command has run, as on the hardware.
//!
//! The behaviour follows VIctory-NVIDIA's \`crates/victory-hle/src/modules/apu.rs\` at tag
//! \`v2026.11.29.04\` (GPL-3.0), written for XSEmu on 2026-12-02 against the console's layouts.
//! Opus is decoded by \`opus-pure\` (BSD-3-Clause). The converter reads between neighbouring input
//! frames (linear), not with the hardware's filter.

use std::alloc::Layout;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use opus_pure::OpusDecoder;
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::abi::{E_INVALIDARG, E_OUTOFMEMORY, S_OK};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub const QUEUE_FULL: i32 = 0x8AC8_1000_u32 as i32;
/// No result yet: titles poll until there is one.
pub const PENDING_RESULTS: i32 = 0x8AC8_1001_u32 as i32;
pub const INVALID_COMMAND: i32 = 0x8AC8_1002_u32 as i32;
pub const INVALID_STREAM_INDEX: i32 = 0x8AC8_1003_u32 as i32;
pub const ALREADY_ACTIVE: i32 = 0x8AC8_1005_u32 as i32;
pub const BAD_OPUS_PACKET: i32 = 0x8AC8_1008_u32 as i32;

/// \`XApuProcessType\`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    DecodeOpus = 1,
    DecodeConvertOpus = 2,
    ConvertPcm = 3,
}

/// \`XApuCommandType\`.
const ACTIVATE: u32 = 1;
const DEACTIVATE: u32 = 2;
const PROCESS: u32 = 3;
const NOTIFY: u32 = 4;
const RESET: u32 = 5;

/// \`XApuCommandOptions\`: signal the result-ready event when the command has run; give out the
/// converted frames there are without waiting for a whole output; (with a reset) the decoder only.
const SIGNAL_ON_COMPLETION: u32 = 1;
const FLUSH: u32 = 2;
const DECODER_ONLY: u32 = 4;

/// \`XApuConnectOptions\`.
const DEINTERLEAVED_INPUT: u32 = 2;
const DEINTERLEAVED_OUTPUT: u32 = 4;
const RESULT_READY_EVENT: u32 = 8;

/// \`XApuStateOptions\`.
const OUTPUT_READY: u32 = 1;
const NEED_MORE_INPUT: u32 = 2;
const MORE_OUTPUT_AVAILABLE: u32 = 4;

/// The longest Opus packet at 48 kHz (120 ms).
const MAX_FRAMES: usize = 5760;
/// The pitches the converter takes (1/8 to 8).
const PITCHES: std::ops::RangeInclusive<f32> = 0.125..=8.0;

/// \`XApuConnectInputParameters\`.
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct ConnectInput {
    pub process_type: u32,
    pub max_streams: u32,
    pub max_commands_per_stream: u32,
    pub base_data_length: u32,
    pub max_frames_per_output: u32,
    pub options: u32,
}

/// \`XApuConnectOutputParameters\`.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct ConnectOutput {
    pub base_data: *mut u8,
    pub result_ready_event: *mut c_void,
}

/// \`XApuCommandId\`: what every command starts with, and what its result echoes.
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct CommandId {
    pub kind: u32,
    pub stream: u32,
    pub sequence: u32,
    pub options: u32,
    pub context: u64,
}

/// \`XApuDecodeConvertActivateCommand\`.
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct Activate {
    pub id: CommandId,
    pub channels: u32,
    pub initialize_data_length: u32,
    pub initialize_data: u64,
    pub start_pitch: f32,
    pub processing_buffer_length: u32,
    pub processing_buffer: u64,
}

/// \`XApuDecodeConvertCommand\`.
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct Process {
    pub id: CommandId,
    pub pitch_ramp_rate: f32,
    pub target_pitch: f32,
    pub first_frame: u32,
    pub frame_count: u32,
    pub input_length: u32,
    pub input: u64,
    pub max_output_length: u32,
    pub output: u64,
}

/// \`XApuResult\`.
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct ApuResult {
    pub id: CommandId,
    pub state: u32,
    pub state_data: u64,
    pub total_execution_time: u64,
    pub error: i32,
    pub output_frames: u32,
    pub output_length: u32,
    pub output: u64,
    pub current_pitch: f32,
    pub input_length: u32,
    pub input: u64,
}

const _: () = assert!(size_of::<ConnectInput>() == 24);
const _: () = assert!(size_of::<ConnectOutput>() == 16);
const _: () = assert!(size_of::<CommandId>() == 24);
const _: () = assert!(size_of::<Activate>() == 56);
const _: () = assert!(size_of::<Process>() == 64);
const _: () = assert!(size_of::<ApuResult>() == 80);

/// A queued command, copied when it is queued: the title's copy is often on its stack.
#[derive(Clone, Copy)]
enum Command {
    Activate(Activate),
    Process(Process),
    Other(CommandId),
}

impl Command {
    fn id(&self) -> CommandId {
        match self {
            Command::Activate(a) => a.id,
            Command::Process(p) => p.id,
            Command::Other(id) => *id,
        }
    }
}

/// The result-ready event, on Windows.
struct Event(*mut c_void);

impl Event {
    fn new(wanted: bool) -> Result<Event, i32> {
        #[cfg(windows)]
        if wanted {
            use windows::Win32::System::Threading::CreateEventW;
            use windows::core::PCWSTR;
            // SAFETY: an unnamed auto-reset event.
            let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.map_err(|_| E_OUTOFMEMORY)?;
            return Ok(Event(event.0));
        }
        let _ = wanted;
        Ok(Event(std::ptr::null_mut()))
    }

    fn set(&self) {
        #[cfg(windows)]
        if !self.0.is_null() {
            // SAFETY: the connection's own event, open until it is dropped.
            let _ = unsafe { windows::Win32::System::Threading::SetEvent(windows::Win32::Foundation::HANDLE(self.0)) };
        }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        #[cfg(windows)]
        if !self.0.is_null() {
            // SAFETY: the connection's own event, closed once.
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(windows::Win32::Foundation::HANDLE(self.0)) };
        }
    }
}

/// The base data: zeroed, charged to the audio owner, freed when the connection goes.
struct Base {
    ptr: *mut u8,
    layout: Layout,
}

impl Base {
    fn new(len: u32) -> Option<Base> {
        let layout = Layout::from_size_align(len as usize, 64).ok()?;
        let _scope = owner_scope(Owner::Audio);
        // SAFETY: a non-zero size, checked by the caller.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        (!ptr.is_null()).then_some(Base { ptr, layout })
    }

    /// \`len\` bytes at the title's address \`at\`, when they are inside the base data.
    fn bytes(&self, at: u64, len: u32) -> Option<*mut u8> {
        if len == 0 {
            return Some(self.ptr);
        }
        let start = (at as usize).checked_sub(self.ptr as usize)?;
        (start.checked_add(len as usize)? <= self.layout.size()).then_some(self.ptr.wrapping_add(start))
    }
}

impl Drop for Base {
    fn drop(&mut self) {
        // SAFETY: allocated in \`new\` with this layout.
        unsafe { std::alloc::dealloc(self.ptr, self.layout) };
    }
}

/// The title's side: commands waiting to run and results waiting to be taken.
struct Queue {
    pending: VecDeque<Command>,
    results: VecDeque<ApuResult>,
    /// Commands per stream queued and not yet dequeued.
    queued: Vec<u32>,
    commands: u32,
    dequeued: u32,
}

pub struct Connection {
    kind: Kind,
    options: u32,
    per_stream: u32,
    /// Frames in each converted output (converting kinds).
    chunk: usize,
    base: Base,
    event: Event,
    queue: Mutex<Queue>,
    /// Touched by \`audio.xapu\` only, and held while it runs a command.
    streams: Mutex<Vec<Option<Stream>>>,
}

// SAFETY: the raw pointers are the connection's own memory and event, which live as long as it.
unsafe impl Send for Connection {}
// SAFETY: as above; the state is behind mutexes.
unsafe impl Sync for Connection {}

static CONNECTIONS: Mutex<Vec<Arc<Connection>>> = Mutex::new(Vec::new());

fn find(handle: *mut c_void) -> Option<Arc<Connection>> {
    lock(&CONNECTIONS).iter().find(|c| Arc::as_ptr(c) as *mut c_void == handle).cloned()
}

/// What the decoder did, for the overlay and the log.
pub struct Stats {
    pub connections: AtomicU32,
    pub streams: AtomicU32,
    pub packets: AtomicU64,
    pub bad_packets: AtomicU64,
    pub frames: AtomicU64,
    /// Commands whose buffers weren't inside their connection's base data.
    pub refused: AtomicU64,
    pub nanos: AtomicU64,
}

pub static STATS: Stats = Stats {
    connections: AtomicU32::new(0),
    streams: AtomicU32::new(0),
    packets: AtomicU64::new(0),
    bad_packets: AtomicU64::new(0),
    frames: AtomicU64::new(0),
    refused: AtomicU64::new(0),
    nanos: AtomicU64::new(0),
};

/// \`XApuConnect\`.
pub(crate) extern "system" fn connect(input: *const ConnectInput, output: *mut ConnectOutput, handle: *mut *mut c_void) -> i32 {
    if input.is_null() || output.is_null() || handle.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title's parameters.
    let input = unsafe { input.read_unaligned() };
    let (streams, per_stream, length, chunk) =
        (input.max_streams, input.max_commands_per_stream, input.base_data_length, input.max_frames_per_output);
    if !(1..=500).contains(&streams) || !(1..=16).contains(&per_stream) || length == 0 {
        return E_INVALIDARG;
    }
    // Converted outputs come in one of these sizes; decoding alone has none.
    let kind = match (input.process_type, chunk) {
        (1, 0) => Kind::DecodeOpus,
        (2, 256 | 480 | 512 | 960 | 1024) => Kind::DecodeConvertOpus,
        (3, 256 | 480 | 512 | 960 | 1024) => Kind::ConvertPcm,
        _ => return E_INVALIDARG,
    };
    let _scope = owner_scope(Owner::Audio);
    let Some(base) = Base::new(length) else {
        return E_OUTOFMEMORY;
    };
    let event = match Event::new(input.options & RESULT_READY_EVENT != 0) {
        Ok(e) => e,
        Err(e) => return e,
    };
    let connection = Arc::new(Connection {
        kind,
        options: input.options,
        per_stream,
        chunk: chunk as usize,
        base,
        event,
        queue: Mutex::new(Queue {
            pending: VecDeque::new(),
            results: VecDeque::new(),
            queued: vec![0; streams as usize],
            commands: 0,
            dequeued: 0,
        }),
        streams: Mutex::new((0..streams).map(|_| None).collect()),
    });
    // SAFETY: checked non-null.
    unsafe {
        output.write_unaligned(ConnectOutput { base_data: connection.base.ptr, result_ready_event: connection.event.0 });
        handle.write_unaligned(Arc::as_ptr(&connection) as *mut c_void);
    }
    lock(&CONNECTIONS).push(connection);
    STATS.connections.fetch_add(1, Ordering::Relaxed);
    S_OK
}

/// \`XApuDisconnect\`: its commands not yet run are dropped; its memory goes once the one running
/// has finished.
pub(crate) extern "system" fn disconnect(handle: *mut c_void) -> i32 {
    let connection = {
        let mut all = lock(&CONNECTIONS);
        let Some(at) = all.iter().position(|c| Arc::as_ptr(c) as *mut c_void == handle) else {
            return E_INVALIDARG;
        };
        all.swap_remove(at)
    };
    lock(&connection.queue).pending.clear();
    let active = lock(&connection.streams).iter().filter(|s| s.is_some()).count();
    STATS.streams.fetch_sub(active as u32, Ordering::Relaxed);
    STATS.connections.fetch_sub(1, Ordering::Relaxed);
    S_OK
}

/// \`XApuEnqueueCommand\`: \`total\`, when given, gets the connection's commands so far.
pub(crate) extern "system" fn enqueue(handle: *mut c_void, command: *const CommandId, total: *mut u32) -> i32 {
    let Some(connection) = find(handle).filter(|_| !command.is_null()) else {
        return E_INVALIDARG;
    };
    // SAFETY: checked non-null; every command starts with its id.
    let id = unsafe { command.read_unaligned() };
    // SAFETY: the command is the structure its type names.
    let command = match id.kind {
        ACTIVATE => Command::Activate(unsafe { command.cast::<Activate>().read_unaligned() }),
        PROCESS => Command::Process(unsafe { command.cast::<Process>().read_unaligned() }),
        DEACTIVATE | NOTIFY | RESET => Command::Other(id),
        _ => return INVALID_COMMAND,
    };
    let _scope = owner_scope(Owner::Audio);
    let mut queue = lock(&connection.queue);
    let Some(queued) = queue.queued.get_mut(id.stream as usize) else {
        return INVALID_STREAM_INDEX;
    };
    if *queued >= connection.per_stream {
        return QUEUE_FULL;
    }
    *queued += 1;
    queue.commands = queue.commands.wrapping_add(1);
    queue.pending.push_back(command);
    if !total.is_null() {
        // SAFETY: an optional out parameter.
        unsafe { total.write_unaligned(queue.commands) };
    }
    drop(queue);
    wake();
    S_OK
}

/// \`XApuDequeueResult\`: the oldest result, or \`PENDING_RESULTS\` while there is none.
pub(crate) extern "system" fn dequeue(handle: *mut c_void, out: *mut ApuResult) -> i32 {
    let Some(connection) = find(handle).filter(|_| !out.is_null()) else {
        return E_INVALIDARG;
    };
    let mut queue = lock(&connection.queue);
    let Some(result) = queue.results.pop_front() else {
        return PENDING_RESULTS;
    };
    if let Some(queued) = queue.queued.get_mut(result.id.stream as usize) {
        *queued -= 1;
    }
    queue.dequeued = queue.dequeued.wrapping_add(1);
    // SAFETY: checked non-null; room for one result.
    unsafe { out.write_unaligned(result) };
    S_OK
}

/// \`XApuGetResultCount\`: the results ready; \`total\`, when given, gets the results dequeued so far.
pub(crate) extern "system" fn result_count(handle: *mut c_void, total: *mut u32) -> u32 {
    let Some(connection) = find(handle) else {
        return 0;
    };
    let queue = lock(&connection.queue);
    if !total.is_null() {
        // SAFETY: an optional out parameter.
        unsafe { total.write_unaligned(queue.dequeued) };
    }
    queue.results.len() as u32
}

/// Starts \`audio.xapu\` on the first command, and has it run what is queued.
fn wake() {
    static THREAD: OnceLock<std::thread::Thread> = OnceLock::new();
    THREAD
        .get_or_init(|| {
            xsemu_telemetry::thread::spawn("audio.xapu", xsemu_telemetry::thread::Role::Audio, || {
                let _scope = owner_scope(Owner::Audio);
                loop {
                    run_queued();
                    std::thread::park();
                }
            })
            .map(|h| h.thread().clone())
            .unwrap_or_else(|e| panic!("the audio decoder's thread didn't start: {e}"))
        })
        .unpark();
}

/// Runs every connection's queued commands, oldest first.
fn run_queued() {
    loop {
        let live: Vec<Arc<Connection>> = lock(&CONNECTIONS).clone();
        let mut ran = false;
        for connection in live {
            let mut streams = lock(&connection.streams);
            loop {
                let next = lock(&connection.queue).pending.pop_front();
                let Some(command) = next else {
                    break;
                };
                ran = true;
                let start = Instant::now();
                let result = connection.run(&mut streams, command);
                STATS.nanos.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
                lock(&connection.queue).results.push_back(result);
                if result.id.options & SIGNAL_ON_COMPLETION != 0 {
                    connection.event.set();
                }
            }
        }
        if !ran {
            return;
        }
    }
}

impl Connection {
    fn run(&self, streams: &mut [Option<Stream>], command: Command) -> ApuResult {
        let id = command.id();
        let mut result = ApuResult { id, current_pitch: 1.0, ..ApuResult::default() };
        let slot = &mut streams[id.stream as usize];
        match command {
            Command::Activate(a) => {
                result.error = match slot {
                    Some(_) => ALREADY_ACTIVE,
                    None => match Stream::new(self.kind, a.channels, a.start_pitch) {
                        Some(s) => {
                            *slot = Some(s);
                            STATS.streams.fetch_add(1, Ordering::Relaxed);
                            S_OK
                        }
                        None => E_INVALIDARG,
                    },
                };
            }
            Command::Process(p) => match slot {
                Some(s) => s.process(self, &p, &mut result),
                None => result.error = INVALID_STREAM_INDEX,
            },
            Command::Other(id) => match id.kind {
                DEACTIVATE => {
                    if slot.take().is_some() {
                        STATS.streams.fetch_sub(1, Ordering::Relaxed);
                    }
                }
                RESET => {
                    if let Some(s) = slot {
                        s.reset(id.options & DECODER_ONLY != 0);
                    }
                }
                _ => {}
            },
        }
        result
    }
}

/// An active stream: its Opus decoder (decoding kinds) and its converter (converting kinds).
struct Stream {
    channels: usize,
    decoder: Option<OpusDecoder>,
    converter: Option<Converter>,
    /// One packet's frames, decoded.
    scratch: Vec<f32>,
}

impl Stream {
    fn new(kind: Kind, channels: u32, start_pitch: f32) -> Option<Stream> {
        if !(1..=2).contains(&channels) {
            return None;
        }
        let channels = channels as usize;
        let decoder = match kind {
            Kind::ConvertPcm => None,
            _ => Some(OpusDecoder::new(48_000, channels).ok()?),
        };
        let converter = (kind != Kind::DecodeOpus).then(|| Converter::new(channels, start_pitch));
        let scratch = if decoder.is_some() { vec![0.0; MAX_FRAMES * channels] } else { Vec::new() };
        Some(Stream { channels, decoder, converter, scratch })
    }

    /// Back to as activated: the decoder and the converter, or the decoder only.
    fn reset(&mut self, decoder_only: bool) {
        if let Some(d) = &mut self.decoder {
            let _ = d.reset_state();
        }
        if let Some(c) = &mut self.converter
            && !decoder_only
        {
            c.reset();
        }
    }

    fn process(&mut self, connection: &Connection, p: &Process, result: &mut ApuResult) {
        (result.input, result.input_length, result.output) = (p.input, p.input_length, p.output);
        let (Some(input), Some(output)) =
            (connection.base.bytes(p.input, p.input_length), connection.base.bytes(p.output, p.max_output_length))
        else {
            STATS.refused.fetch_add(1, Ordering::Relaxed);
            result.error = E_INVALIDARG;
            return;
        };
        if self.decoder.is_some() && self.converter.is_none() && p.input_length == 0 {
            result.error = E_INVALIDARG;
            return;
        }
        // The input is read whole before the output is made: a title may give overlapping ranges.
        // SAFETY: inside the base data, checked above.
        let input = unsafe { std::slice::from_raw_parts(input, p.input_length as usize) };
        let deinterleaved_input = connection.options & DEINTERLEAVED_INPUT != 0;
        let frames = match frames(self.decoder.as_mut(), &mut self.scratch, self.channels, deinterleaved_input, p, input) {
            Ok(f) => f,
            Err(e) => {
                result.error = e;
                return;
            }
        };
        // SAFETY: inside the base data, checked above, and no other slice of it is alive; written
        // as bytes, as it need not be aligned.
        let output = unsafe { std::slice::from_raw_parts_mut(output, p.max_output_length as usize) };
        let channels = self.channels;
        let deinterleaved = connection.options & DEINTERLEAVED_OUTPUT != 0 && channels == 2;
        let Some(converter) = &mut self.converter else {
            let count = (frames.len() / channels).min(output.len() / (4 * channels));
            write(output, &frames[..count * channels], count, if deinterleaved { Some(count) } else { None });
            STATS.frames.fetch_add(count as u64, Ordering::Relaxed);
            result.output_frames = count as u32;
            result.output_length = (count * channels * 4) as u32;
            return;
        };
        let unconverted_before = converter.input.len() / channels;
        converter.input.extend_from_slice(frames);
        let used = converter.run(p.target_pitch, p.pitch_ramp_rate);
        let used_here = used.min(unconverted_before + frames.len() / channels);

        let chunk = connection.chunk;
        let ready = converter.output.len() / channels;
        let flush = p.id.options & FLUSH != 0;
        let mut give = if ready >= chunk {
            chunk
        } else if flush {
            ready
        } else {
            0
        };
        // A deinterleaved output has its second channel at \`chunk\`.
        let room = output.len() / 4;
        give = give.min(if deinterleaved { room.saturating_sub(chunk).min(chunk) } else { room / channels });
        write(output, &converter.output[..give * channels], give, if deinterleaved { Some(chunk) } else { None });
        converter.output.drain(..give * channels);
        STATS.frames.fetch_add(give as u64, Ordering::Relaxed);
        let left = converter.output.len() / channels;
        result.output_frames = give as u32;
        result.output_length = match (give, deinterleaved) {
            (0, _) => 0,
            (_, true) => ((chunk + give) * 4) as u32,
            _ => (give * channels * 4) as u32,
        };
        result.current_pitch = converter.pitch;
        result.state = (u32::from(give > 0) * OUTPUT_READY) | if left >= chunk { MORE_OUTPUT_AVAILABLE } else { NEED_MORE_INPUT };
        // As u16s: converted frames kept, input frames converted by this command, (unused), input
        // frames kept unconverted.
        let kept = (converter.input.len() / channels) as u64;
        result.state_data = (left as u64).min(0xffff) | (used_here as u64).min(0xffff) << 16 | kept.min(0xffff) << 48;
    }
}

/// The command's frames, decoded or read into \`scratch\` (so the input is read whole before the
/// output is made: a title may give overlapping ranges): its Opus packet decoded, from
/// \`first_frame\` on and at most \`frame_count\` of them, or the title's float PCM, interleaved.
fn frames<'a>(
    decoder: Option<&mut OpusDecoder>,
    scratch: &'a mut Vec<f32>,
    channels: usize,
    deinterleaved_input: bool,
    p: &Process,
    input: &[u8],
) -> Result<&'a [f32], i32> {
    if input.is_empty() {
        return Ok(&[]);
    }
    let Some(decoder) = decoder else {
        let samples = input.as_chunks::<4>().0;
        let count = samples.len() / channels;
        scratch.clear();
        if deinterleaved_input && channels == 2 {
            scratch.extend((0..count).flat_map(|i| [f32::from_le_bytes(samples[i]), f32::from_le_bytes(samples[count + i])]));
        } else {
            scratch.extend(samples[..count * channels].iter().map(|b| f32::from_le_bytes(*b)));
        }
        return Ok(scratch);
    };
    STATS.packets.fetch_add(1, Ordering::Relaxed);
    let decoded = decoder.decode(input, MAX_FRAMES, scratch).map_err(|_| {
        STATS.bad_packets.fetch_add(1, Ordering::Relaxed);
        BAD_OPUS_PACKET
    })?;
    let first = (p.first_frame as usize).min(decoded);
    let count = (decoded - first).min(p.frame_count as usize);
    Ok(&scratch[first * channels..(first + count) * channels])
}

/// Writes \`count\` interleaved frames as little-endian floats: interleaved, or with the second
/// channel starting \`second\` floats in.
fn write(output: &mut [u8], frames: &[f32], count: usize, second: Option<usize>) {
    let out = output.as_chunks_mut::<4>().0;
    match second {
        Some(at) => {
            for (i, frame) in frames.as_chunks::<2>().0.iter().take(count).enumerate() {
                out[i] = frame[0].to_le_bytes();
                out[at + i] = frame[1].to_le_bytes();
            }
        }
        None => {
            for (dst, s) in out.iter_mut().zip(frames) {
                *dst = s.to_le_bytes();
            }
        }
    }
}

/// A stream's sample-rate converter: \`pitch\` input frames per output frame, read between
/// neighbouring input frames, the pitch moving toward each command's target by its ramp rate per
/// output frame.
struct Converter {
    channels: usize,
    start_pitch: f32,
    pitch: f32,
    /// Input frames not used up yet (interleaved), and where in them the next output frame is read.
    input: Vec<f32>,
    pos: f64,
    /// Converted frames not given out yet (interleaved).
    output: Vec<f32>,
}

impl Converter {
    fn new(channels: usize, start_pitch: f32) -> Converter {
        let start_pitch = if start_pitch.is_finite() { start_pitch.clamp(*PITCHES.start(), *PITCHES.end()) } else { 1.0 };
        Converter { channels, start_pitch, pitch: start_pitch, input: Vec::new(), pos: 0.0, output: Vec::new() }
    }

    fn reset(&mut self) {
        *self = Converter::new(self.channels, self.start_pitch);
    }

    /// Converts as far as the input reaches (an output frame needs the input frame after its
    /// position); the input frames used up.
    fn run(&mut self, target: f32, ramp: f32) -> usize {
        let channels = self.channels;
        let frames = self.input.len() / channels;
        let target = if target.is_finite() { target.clamp(*PITCHES.start(), *PITCHES.end()) } else { self.pitch };
        let ramp = ramp.abs();
        if ramp == 0.0 {
            // No ramp: the target from this command's first frame.
            self.pitch = target;
        }
        let input = &self.input;
        let (mut pos, mut pitch) = (self.pos, self.pitch);
        if (pos as usize) + 1 < frames {
            let ahead = ((frames - 1) as f64 - pos) / f64::from(pitch.min(target)).max(f64::from(*PITCHES.start()));
            self.output.reserve((ahead as usize + 2) * channels);
        }
        let next = |pitch: f32| {
            if ramp == 0.0 {
                target
            } else if pitch < target {
                (pitch + ramp).min(target)
            } else {
                (pitch - ramp).max(target)
            }
        };
        match channels {
            1 => loop {
                let i = pos as usize;
                if i + 1 >= frames {
                    break;
                }
                let t = (pos - i as f64) as f32;
                let (a, b) = (input[i], input[i + 1]);
                self.output.push(a + (b - a) * t);
                pos += f64::from(pitch);
                pitch = next(pitch);
            },
            2 => loop {
                let i = pos as usize;
                if i + 1 >= frames {
                    break;
                }
                let t = (pos - i as f64) as f32;
                let [a0, a1, b0, b1] = input[2 * i..2 * i + 4] else { unreachable!() };
                self.output.extend_from_slice(&[a0 + (b0 - a0) * t, a1 + (b1 - a1) * t]);
                pos += f64::from(pitch);
                pitch = next(pitch);
            },
            _ => loop {
                let i = pos as usize;
                if i + 1 >= frames {
                    break;
                }
                let t = (pos - i as f64) as f32;
                for c in 0..channels {
                    let (a, b) = (input[i * channels + c], input[(i + 1) * channels + c]);
                    self.output.push(a + (b - a) * t);
                }
                pos += f64::from(pitch);
                pitch = next(pitch);
            },
        }
        (self.pos, self.pitch) = (pos, pitch);
        let used = (self.pos as usize).min(frames);
        self.input.drain(..used * channels);
        self.pos -= used as f64;
        used
    }
}

/// The decoder's line for the overlay and the log; none until a title connects.
pub fn status() -> Option<String> {
    let s = &STATS;
    let packets = s.packets.load(Ordering::Relaxed);
    let connections = s.connections.load(Ordering::Relaxed);
    (connections > 0 || packets > 0).then(|| {
        format!(
            "Audio decoder: {connections} connected, {} streams, {packets} Opus packets ({} bad), {} frames out, {} refused, {:.1} ms decoding",
            s.streams.load(Ordering::Relaxed),
            s.bad_packets.load(Ordering::Relaxed),
            s.frames.load(Ordering::Relaxed),
            s.refused.load(Ordering::Relaxed),
            s.nanos.load(Ordering::Relaxed) as f64 / 1e6
        )
    })
}

#[cfg(test)]
mod tests {
    use std::mem::offset_of;
    use std::time::Duration;

    use opus_pure::{Application, OpusEncoder};

    use super::*;

    fn id(kind: u32, stream: u32) -> CommandId {
        CommandId { kind, stream, sequence: 7, options: 0, context: 0x1234 }
    }

    fn connect_with(process_type: u32, streams: u32, per_stream: u32, chunk: u32, options: u32) -> (*mut c_void, *mut u8) {
        let input = ConnectInput {
            process_type,
            max_streams: streams,
            max_commands_per_stream: per_stream,
            base_data_length: 0x4_0000,
            max_frames_per_output: chunk,
            options,
        };
        let mut output = ConnectOutput { base_data: std::ptr::null_mut(), result_ready_event: std::ptr::null_mut() };
        let mut handle = std::ptr::null_mut();
        assert_eq!(connect(&input, &mut output, &mut handle), S_OK);
        (handle, output.base_data)
    }

    /// The next result, once the decoder's thread has made it.
    fn next(handle: *mut c_void) -> ApuResult {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut result = ApuResult::default();
        loop {
            match dequeue(handle, &mut result) {
                S_OK => return result,
                PENDING_RESULTS => assert!(Instant::now() < deadline, "no result"),
                e => panic!("{e:#x}"),
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn run<T>(handle: *mut c_void, command: &T) -> ApuResult {
        assert_eq!(enqueue(handle, (command as *const T).cast(), std::ptr::null_mut()), S_OK);
        next(handle)
    }

    fn activate(stream: u32, channels: u32, pitch: f32) -> Activate {
        Activate { id: id(ACTIVATE, stream), channels, start_pitch: pitch, ..Activate::default() }
    }

    fn process(stream: u32, input: *const u8, input_length: usize, output: *mut u8, max_output_length: usize) -> Process {
        Process {
            id: id(PROCESS, stream),
            target_pitch: 1.0,
            frame_count: u32::MAX,
            input_length: input_length as u32,
            input: input as u64,
            max_output_length: max_output_length as u32,
            output: output as u64,
            ..Process::default()
        }
    }

    /// One 20 ms Opus packet of a tone: 440 Hz left, 880 Hz right in stereo.
    fn packet(channels: usize) -> Vec<u8> {
        let tone: Vec<f32> = (0..960 * channels)
            .map(|i| {
                let phase = (i / channels) as f32 * std::f32::consts::TAU / 48_000.0;
                if i % channels == 0 { (phase * 440.0).sin() * 0.5 } else { (phase * 880.0).sin() * 0.25 }
            })
            .collect();
        let mut encoder = OpusEncoder::new(48_000, channels, Application::Audio).unwrap();
        let mut packet = [0u8; 1500];
        let n = encoder.encode(&tone, 960, &mut packet).unwrap();
        packet[..n].to_vec()
    }

    fn put(base: *mut u8, at: usize, bytes: &[u8]) -> *mut u8 {
        // SAFETY: inside the base data in these tests.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), base.add(at), bytes.len()) };
        base.wrapping_add(at)
    }

    fn floats(at: *const u8, n: usize) -> Vec<f32> {
        // SAFETY: inside the base data in these tests.
        let bytes = unsafe { std::slice::from_raw_parts(at, n * 4) };
        bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect()
    }

    /// Packets of a busy signal (chords and noise), as an encoder at its defaults makes them.
    fn busy_packets(channels: usize, count: usize) -> Vec<Vec<u8>> {
        let mut encoder = OpusEncoder::new(48_000, channels, Application::Audio).unwrap();
        let mut seed = 0x2545_f491_u32;
        let mut packet = [0u8; 1500];
        (0..count)
            .map(|p| {
                let pcm: Vec<f32> = (0..960 * channels)
                    .map(|i| {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        let t = (p * 960 + i / channels) as f32 / 48_000.0;
                        let c = (i % channels) as f32;
                        let tones = [220.0, 277.2, 329.6, 659.3, 1318.5]
                            .iter()
                            .map(|f| (t * f * (1.0 + c * 0.01) * std::f32::consts::TAU).sin())
                            .sum::<f32>();
                        tones * 0.08 + (seed as f32 / u32::MAX as f32 - 0.5) * 0.1
                    })
                    .collect();
                let n = encoder.encode(&pcm, 960, &mut packet).unwrap();
                packet[..n].to_vec()
            })
            .collect()
    }

    /// Release benchmark of a 20 ms packet: the decoder alone, then the whole command, decoded and
    /// decoded then converted:
    /// `cargo test --release -p xsemu-audio opus_throughput -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore = "benchmark"]
    fn opus_throughput() {
        for channels in [1usize, 2] {
            let packets = busy_packets(channels, 250);
            let bytes = packets.iter().map(Vec::len).sum::<usize>() / packets.len();
            let best = |f: &mut dyn FnMut()| {
                let mut best = f64::MAX;
                for _ in 0..20 {
                    let started = Instant::now();
                    f();
                    best = best.min(started.elapsed().as_secs_f64() * 1e6 / packets.len() as f64);
                }
                best
            };
            let mut decoder = OpusDecoder::new(48_000, channels).unwrap();
            let mut pcm = vec![0f32; MAX_FRAMES * channels];
            let alone = best(&mut || {
                for p in &packets {
                    std::hint::black_box(decoder.decode(p, MAX_FRAMES, &mut pcm).unwrap());
                }
            });
            let mut whole = Vec::new();
            for (process_type, chunk, pitch) in [(1, 0, 1.0), (2, 512, 1.0), (2, 512, 0.93)] {
                let (handle, base) = connect_with(process_type, 1, 4, chunk, 0);
                let connection = find(handle).unwrap();
                let kind = if process_type == 1 { Kind::DecodeOpus } else { Kind::DecodeConvertOpus };
                let mut stream = Stream::new(kind, channels as u32, pitch).unwrap();
                let input = base;
                let output = base.wrapping_add(0x1_0000);
                let mut command = process(0, input, 0, output, 960 * 2 * 8);
                command.target_pitch = pitch;
                whole.push(best(&mut || {
                    for p in &packets {
                        put(base, 0, p);
                        command.input_length = p.len() as u32;
                        let mut result = ApuResult::default();
                        stream.process(&connection, &command, &mut result);
                        // Whole outputs taken as a title takes them, with no more input.
                        let mut drain = command;
                        drain.input_length = 0;
                        while result.state & MORE_OUTPUT_AVAILABLE != 0 {
                            stream.process(&connection, &drain, &mut result);
                        }
                        std::hint::black_box(result);
                    }
                }));
                drop(connection);
                assert_eq!(disconnect(handle), S_OK);
            }
            println!(
                "opus {channels} ch, {bytes} bytes a packet: decoder {alone:.2} us, decode {:.2} us, decode+convert {:.2} us, at pitch 0.93 {:.2} us a packet",
                whole[0], whole[1], whole[2]
            );
        }
    }

    #[test]
    fn layouts_match_the_console() {
        assert_eq!(
            [offset_of!(ConnectInput, max_streams), offset_of!(ConnectInput, base_data_length), offset_of!(ConnectInput, options)],
            [4, 12, 20]
        );
        assert_eq!(offset_of!(ConnectOutput, result_ready_event), 8);
        assert_eq!([offset_of!(CommandId, stream), offset_of!(CommandId, options), offset_of!(CommandId, context)], [4, 12, 16]);
        assert_eq!(
            [
                offset_of!(Activate, channels),
                offset_of!(Activate, initialize_data),
                offset_of!(Activate, start_pitch),
                offset_of!(Activate, processing_buffer)
            ],
            [24, 32, 40, 48]
        );
        assert_eq!(
            [
                offset_of!(Process, pitch_ramp_rate),
                offset_of!(Process, first_frame),
                offset_of!(Process, input_length),
                offset_of!(Process, input),
                offset_of!(Process, max_output_length),
                offset_of!(Process, output)
            ],
            [24, 32, 40, 44, 52, 56]
        );
        assert_eq!(
            [
                offset_of!(ApuResult, state),
                offset_of!(ApuResult, state_data),
                offset_of!(ApuResult, total_execution_time),
                offset_of!(ApuResult, error),
                offset_of!(ApuResult, output_frames),
                offset_of!(ApuResult, output),
                offset_of!(ApuResult, current_pitch),
                offset_of!(ApuResult, input)
            ],
            [24, 28, 36, 44, 48, 56, 64, 72]
        );
    }

    #[test]
    fn the_converter_follows_its_pitch() {
        // Pitch 1: the input as it is (behind by the one frame it needs).
        let mut c = Converter::new(1, 1.0);
        c.input.extend((0..100).map(|i| i as f32));
        assert_eq!(c.run(1.0, 0.0), 99);
        assert_eq!(c.output.to_vec(), (0..99).map(|i| i as f32).collect::<Vec<_>>());
        // Pitch 2: every other frame; half as many.
        let mut c = Converter::new(2, 2.0);
        c.input.extend((0..200).flat_map(|i| [i as f32, -(i as f32)]));
        c.run(2.0, 0.0);
        assert_eq!(c.output.len() / 2, 100);
        assert_eq!((c.output[2], c.output[3]), (2.0, -2.0));
        // Pitch 0.5: between frames, twice as many.
        let mut c = Converter::new(1, 0.5);
        c.input.extend([0.0, 1.0, 2.0]);
        c.run(0.5, 0.0);
        assert_eq!(c.output.to_vec(), [0.0, 0.5, 1.0, 1.5]);
        // A ramp moves the pitch by its rate per output frame, up to the target.
        let mut c = Converter::new(1, 1.0);
        c.input.extend(std::iter::repeat_n(0.0, 50));
        c.run(1.5, 0.01);
        assert!((c.pitch - 1.4).abs() < 0.02 || c.pitch == 1.5, "{}", c.pitch);
        c.input.extend(std::iter::repeat_n(0.0, 500));
        c.run(1.5, 0.01);
        assert_eq!(c.pitch, 1.5);
        // Without a ramp, a target other than the stream's pitch holds from the first frame:
        // activated at 2, 257 frames at 1 are 256 out.
        let mut c = Converter::new(1, 2.0);
        c.input.extend((0..257).map(|i| i as f32));
        c.run(1.0, 0.0);
        assert_eq!(c.output.to_vec(), (0..256).map(|i| i as f32).collect::<Vec<_>>());
        // Pitches outside 1/8 to 8 are taken to the nearest.
        assert_eq!(Converter::new(1, 20.0).pitch, 8.0);
    }

    /// Float PCM converted at pitch 1 comes out in whole outputs of the connection's size, the
    /// rest kept; \`Flush\` gives out what there is.
    #[test]
    fn pcm_converts_in_whole_outputs() {
        let bad = ConnectInput {
            process_type: 3,
            max_streams: 1,
            max_commands_per_stream: 1,
            base_data_length: 0x1000,
            max_frames_per_output: 300,
            options: 0,
        };
        let mut out = ConnectOutput { base_data: std::ptr::null_mut(), result_ready_event: std::ptr::null_mut() };
        let mut h = std::ptr::null_mut();
        assert_eq!(connect(&bad, &mut out, &mut h), E_INVALIDARG, "a converting kind needs an output size");

        for deinterleaved in [false, true] {
            let (handle, base) = connect_with(3, 2, 4, 256, if deinterleaved { DEINTERLEAVED_OUTPUT } else { 0 });
            assert_eq!({ run(handle, &activate(0, 2, 1.0)).error }, S_OK);
            // 200 stereo frames: left counts up, right down.
            let samples: Vec<u8> = (0..200).flat_map(|i| [i as f32, -(i as f32)]).flat_map(f32::to_le_bytes).collect();
            let input = put(base, 0, &samples);
            let output = base.wrapping_add(0x1_0000);
            let mut command = process(0, input, samples.len(), output, 256 * 2 * 4);
            // 199 converted: less than an output, kept.
            let first = run(handle, &command);
            let (error, given, state, data) = (first.error, first.output_frames, first.state, first.state_data);
            assert_eq!((error, given, state & NEED_MORE_INPUT), (S_OK, 0, NEED_MORE_INPUT));
            assert_eq!(data & 0xffff, 199, "converted and kept");
            // 399 converted: one output of 256 frames, 143 kept.
            let second = run(handle, &command);
            let (given, state, data) = (second.output_frames, second.state, second.state_data);
            assert_eq!((given, state & OUTPUT_READY), (256, OUTPUT_READY));
            assert_eq!(data & 0xffff, 143);
            let pcm = floats(output, 512);
            let frame = |i: usize| if deinterleaved { (pcm[i], pcm[256 + i]) } else { (pcm[2 * i], pcm[2 * i + 1]) };
            for i in [0, 1, 199, 200, 255] {
                assert_eq!(frame(i), ((i % 200) as f32, -((i % 200) as f32)), "frame {i}");
            }
            // Flush: the 143 kept at once, with no input.
            command.id.options = FLUSH;
            (command.input, command.input_length) = (0, 0);
            assert_eq!({ run(handle, &command).output_frames }, 143);
            assert_eq!(disconnect(handle), S_OK);
        }
    }

    /// Opus decoded and converted at pitch 2: half the frames, in outputs.
    #[test]
    fn decoded_opus_converts_at_its_pitch() {
        let packet = packet(1);
        let (handle, base) = connect_with(2, 2, 4, 480, 0);
        assert_eq!({ run(handle, &activate(1, 1, 2.0)).error }, S_OK);
        let input = put(base, 0, &packet);
        let mut command = process(1, input, packet.len(), base.wrapping_add(0x1_0000), 480 * 4);
        command.target_pitch = 2.0;
        // 960 frames at pitch 2: 480 out, one whole output.
        let result = run(handle, &command);
        let (error, frames, pitch) = (result.error, result.output_frames, result.current_pitch);
        assert_eq!((error, frames, pitch), (S_OK, 480, 2.0));
        assert_eq!(disconnect(handle), S_OK);
    }

    /// As a title drives it: 256 streams, two commands each, results polled for.
    #[test]
    fn decodes_opus_as_a_title_drives_it() {
        let (handle, base) = connect_with(1, 256, 2, 0, 1);
        let packet = packet(2);
        let input = put(base, 0, &packet);
        let output = base.wrapping_add(0x1_4000);
        let start = activate(3, 2, 1.0);
        assert_eq!(enqueue(handle, (&raw const start).cast(), std::ptr::null_mut()), S_OK);
        let mut command = process(3, input, packet.len(), output, 960 * 8);
        command.frame_count = 960;
        let mut total = 0;
        assert_eq!(enqueue(handle, (&raw const command).cast(), &mut total), S_OK);
        assert_eq!(total, 2);
        // Two commands queued for stream 3 and not dequeued: its queue is full.
        assert_eq!(enqueue(handle, (&raw const command).cast(), &mut total), QUEUE_FULL);

        let first = next(handle);
        let (kind, error, context) = (first.id.kind, first.error, first.id.context);
        assert_eq!((kind, error, context), (ACTIVATE, S_OK, 0x1234));
        let decoded = next(handle);
        let (kind, error, frames, length) = (decoded.id.kind, decoded.error, decoded.output_frames, decoded.output_length);
        assert_eq!((kind, error, frames, length), (PROCESS, S_OK, 960, 960 * 8));
        let pcm = floats(output, 1920);
        let energy: f32 = pcm.iter().map(|s| s * s).sum::<f32>() / 1920.0;
        assert!(energy > 0.01, "decoded a tone, energy {energy}");
        let mut result = ApuResult::default();
        assert_eq!(dequeue(handle, &mut result), PENDING_RESULTS);
        let mut dequeued = 0;
        assert_eq!(result_count(handle, &mut dequeued), 0);
        assert_eq!(dequeued, 2);

        // The title's pre-skip: frames before \`first_frame\` are left out.
        command.first_frame = 312;
        assert_eq!({ run(handle, &command).output_frames }, 960 - 312);
        // A process on a stream never activated fails in its result.
        command.id.stream = 4;
        assert_eq!({ run(handle, &command).error }, INVALID_STREAM_INDEX);
        assert_eq!(disconnect(handle), S_OK);
    }

    #[test]
    fn refuses_what_the_hardware_refuses() {
        let (handle, base) = connect_with(1, 4, 4, 0, 0);
        let bad_kind = id(9, 0);
        assert_eq!(enqueue(handle, &bad_kind, std::ptr::null_mut()), INVALID_COMMAND);
        let past = id(NOTIFY, 4);
        assert_eq!(enqueue(handle, &past, std::ptr::null_mut()), INVALID_STREAM_INDEX);
        assert_eq!(enqueue(std::ptr::dangling_mut(), &past, std::ptr::null_mut()), E_INVALIDARG);
        for channels in [0, 3, u32::MAX] {
            assert_eq!({ run(handle, &activate(0, channels, 1.0)).error }, E_INVALIDARG, "{channels} channels");
        }
        assert_eq!({ run(handle, &activate(0, 1, 1.0)).error }, S_OK);
        assert_eq!({ run(handle, &activate(0, 1, 1.0)).error }, ALREADY_ACTIVE);
        // Buffers outside the base data aren't read or written.
        let outside = [0u8; 64];
        let command = process(0, outside.as_ptr(), outside.len(), base, 64);
        let refused = STATS.refused.load(Ordering::Relaxed);
        assert_eq!({ run(handle, &command).error }, E_INVALIDARG);
        assert!(STATS.refused.load(Ordering::Relaxed) > refused);
        let garbage = put(base, 0, &[0xff; 3]);
        let command = process(0, garbage, 3, base.wrapping_add(0x1000), 64);
        assert_eq!({ run(handle, &command).error }, BAD_OPUS_PACKET);
        // Deactivated, the stream can be activated again.
        assert_eq!({ run(handle, &id(DEACTIVATE, 0)).error }, S_OK);
        assert_eq!({ run(handle, &activate(0, 1, 1.0)).error }, S_OK);
        assert_eq!(disconnect(handle), S_OK);
        assert_eq!(disconnect(handle), E_INVALIDARG);
        assert_eq!(result_count(handle, std::ptr::null_mut()), 0);
    }

    #[test]
    fn decodes_into_unaligned_output_interleaved_and_deinterleaved() {
        let packet = packet(2);
        for deinterleaved in [false, true] {
            let (handle, base) = connect_with(1, 4, 4, 0, if deinterleaved { DEINTERLEAVED_OUTPUT } else { 0 });
            // Two identical stereo decoders, so aligned and unaligned outputs match bit for bit.
            for stream in [0, 1] {
                assert_eq!({ run(handle, &activate(stream, 2, 1.0)).error }, S_OK);
            }
            let input = put(base, 0, &packet);
            let aligned = base.wrapping_add(0x1_0000);
            let unaligned = base.wrapping_add(0x2_0001);
            for (stream, output, frames) in [(0, aligned, 960), (1, unaligned, 960), (1, base.wrapping_add(0x3_0003), 0)] {
                let mut command = process(stream, input, packet.len(), output, 960 * 8);
                command.frame_count = frames;
                let r = run(handle, &command);
                let (error, given, length) = (r.error, r.output_frames, r.output_length);
                assert_eq!((error, given, length), (S_OK, frames, frames * 8));
            }
            // SAFETY: both outputs are inside the base data and hold 960 stereo frames.
            let (a, u) = unsafe { (std::slice::from_raw_parts(aligned, 960 * 8), std::slice::from_raw_parts(unaligned, 960 * 8)) };
            assert_eq!(a, u, "deinterleaved {deinterleaved}");
            let pcm = floats(unaligned, 1920);
            // Left is the louder tone: deinterleaved, it is the first half.
            let (left, right): (Vec<f32>, Vec<f32>) = if deinterleaved {
                (pcm[..960].to_vec(), pcm[960..].to_vec())
            } else {
                pcm.as_chunks::<2>().0.iter().map(|f| (f[0], f[1])).unzip()
            };
            let energy = |s: &[f32]| s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32;
            assert!(energy(&left) > 2.0 * energy(&right) && energy(&right) > 0.005, "{} {}", energy(&left), energy(&right));
            assert_eq!(disconnect(handle), S_OK);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_command_that_asks_sets_the_result_ready_event() {
        use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows::Win32::System::Threading::WaitForSingleObject;
        let input = ConnectInput {
            process_type: 1,
            max_streams: 1,
            max_commands_per_stream: 4,
            base_data_length: 0x1000,
            options: RESULT_READY_EVENT,
            ..ConnectInput::default()
        };
        let mut output = ConnectOutput { base_data: std::ptr::null_mut(), result_ready_event: std::ptr::null_mut() };
        let mut handle = std::ptr::null_mut();
        assert_eq!(connect(&input, &mut output, &mut handle), S_OK);
        let event = HANDLE(output.result_ready_event);
        assert!(!event.is_invalid() && !event.0.is_null());
        // SAFETY: the connection's event, open until it disconnects.
        let wait = |ms| unsafe { WaitForSingleObject(event, ms) };
        let quiet = id(NOTIFY, 0);
        run(handle, &quiet);
        assert_eq!(wait(50), WAIT_TIMEOUT, "no command asked");
        let asks = CommandId { options: SIGNAL_ON_COMPLETION, ..quiet };
        assert_eq!(enqueue(handle, &asks, std::ptr::null_mut()), S_OK);
        assert_eq!(wait(5000), WAIT_OBJECT_0);
        assert_eq!({ next(handle).id.options }, SIGNAL_ON_COMPLETION);
        assert_eq!(disconnect(handle), S_OK);
    }

    #[test]
    fn a_disconnect_drops_what_has_not_run() {
        let (handle, _) = connect_with(1, 1, 16, 0, 0);
        for _ in 0..16 {
            assert_eq!(enqueue(handle, &id(NOTIFY, 0), std::ptr::null_mut()), S_OK);
        }
        assert_eq!(disconnect(handle), S_OK);
        let mut result = ApuResult::default();
        assert_eq!(dequeue(handle, &mut result), E_INVALIDARG);
    }
}
