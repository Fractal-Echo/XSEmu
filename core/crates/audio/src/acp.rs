//! The audio coprocessor (ACP): `AcpHalCreate` hands out an `IAcpHal` whose six methods connect
//! a command queue and a message queue, take commands, and give back messages. The Core's
//! coprocessor runs on its own thread, `audio.acp`, on the console's audio clock: a frame of 128
//! samples at 48 kHz. Each frame it posts `AUDIO_FRAME_START` and runs the commands due by then
//! in the order they came (`ASAP` at once, `NEXT_FRAME` at the next frame, any other value at that
//! frame); a finished command sets its notification word and, with a non-zero id, posts
//! `COMMAND_COMPLETED`. Commands for what the Core doesn't do yet stop the title by name when
//! they are submitted. The queues take their room from the APU heap's cached part, as the
//! console's do (the Core's slots: 128 bytes a command, 28 a message).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use crate::abi::{
    ACP_E_ALREADY_CONNECTED, ACP_E_INVALID_COMMAND_TYPE, ACP_E_NOT_CONNECTED, ACP_E_QUEUE_FULL, ALLOC_CACHED, Command, E_INVALIDARG,
    E_OUTOFMEMORY, FRAME_ASAP, FRAME_NEXT, FRAME_SAMPLES, Kind, MSG_AUDIO_FRAME_START, MSG_COMMAND_COMPLETED, MSG_DISCONNECTED, MSG_ERROR,
    MSG_MASK, Message, S_OK, SAMPLE_RATE, xma,
};
use crate::{heap, shape, voices};

/// The XMA contexts the enable and disable commands' bit field covers.
const XMA_CONTEXTS: u32 = 512;
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes of the Core's command slot: the largest command's data (112) and its header.
const COMMAND_SLOT: u32 = 128;
const MESSAGE_SLOT: u32 = size_of::<Message>() as u32;

const NANOS_PER_FRAME: u64 = 1_000_000_000 * FRAME_SAMPLES as u64 / SAMPLE_RATE as u64;

/// A command waiting for its frame, its data copied when it was submitted.
#[derive(Clone, Copy, Debug)]
struct Pending {
    command: Command,
    id: u64,
    due: u64,
    data: [u32; 28],
    notification: u32,
}

/// One connection's queues and what it registered for.
#[derive(Default)]
struct Queues {
    connected: bool,
    mask: u32,
    commands: VecDeque<Pending>,
    command_room: usize,
    messages: VecDeque<Message>,
    message_room: usize,
    /// Messages lost to a full queue since the last one queued.
    dropped: u32,
    /// The queues' room in the APU heap.
    memory: Vec<*mut u8>,
}

// SAFETY: the heap blocks are only handed back to the heap.
unsafe impl Send for Queues {}

impl Queues {
    /// Queues a registered message; a full queue drops it and counts it in the next one.
    fn post(&mut self, kind: u32, data: [u32; 4]) {
        if self.mask & kind == 0 {
            return;
        }
        if self.messages.len() >= self.message_room {
            self.dropped = self.dropped.saturating_add(1);
            STATS.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let message = Message { kind, dropped: std::mem::take(&mut self.dropped), usec: engine().usec(), data };
        self.messages.push_back(message);
        STATS.messages.fetch_add(1, Ordering::Relaxed);
    }

    fn free_memory(&mut self) {
        if let Some(heap) = heap::existing() {
            self.memory.drain(..).for_each(|p| _ = heap.free(p));
        }
    }
}

struct Client {
    queues: Mutex<Queues>,
}

impl Client {
    fn frame_start(&self, frame: u64) {
        let mut q = lock(&self.queues);
        if q.connected {
            q.post(MSG_AUDIO_FRAME_START, [frame as u32, 0, 0, 0]);
        }
    }

    /// Runs the commands due by `frame`, in the order they came.
    fn run(&self, frame: u64) {
        loop {
            let mut q = lock(&self.queues);
            if q.commands.front().is_none_or(|p| p.due > frame) {
                return;
            }
            let p = q.commands.pop_front().unwrap_or_else(|| unreachable!());
            let result = execute(&p, &mut q);
            STATS.commands.fetch_add(1, Ordering::Relaxed);
            // The notification word is set before the completion can be seen and before a
            // disconnect, which takes the same lock, can return: a title that frees the word once
            // it sees either never has it written after.
            if p.notification != 0
                && let Some(word) = heap::existing().and_then(|h| h.bytes(p.notification, 4))
            {
                // SAFETY: a word in the heap, which the title reads as volatile.
                unsafe { word.cast::<u32>().write_volatile(1) };
            }
            match result {
                Ok(()) if p.id != 0 => {
                    q.post(MSG_COMMAND_COMPLETED, [p.command as u32, p.id as u32, (p.id >> 32) as u32, frame as u32]);
                }
                Ok(()) => {}
                Err((code, extra)) => {
                    STATS.errors.fetch_add(1, Ordering::Relaxed);
                    q.post(MSG_ERROR, [code as u32, extra, 0, 0]);
                }
            }
        }
    }
}

/// A command's data as words.
fn word(p: &Pending, i: usize) -> u32 {
    p.data[i]
}

/// What a command does to the coprocessor's state and SHAPE's contexts. The console's errors are
/// returned with their additional data, for an `ERROR` message.
fn execute(p: &Pending, q: &mut Queues) -> Result<(), (i32, u32)> {
    use Command::*;
    match p.command {
        RegisterMessage => q.mask |= word(p, 0) & MSG_MASK,
        UnregisterMessage => q.mask &= !(word(p, 0) & MSG_MASK),
        UpdateXmaContext => {
            let (index, mask, data) = (word(p, 0), word(p, 1), word(p, 2));
            let target = xma_context(index)?;
            let source = read_words::<{ xma::WORDS }>(data).ok_or((E_INVALIDARG, index))?;
            voices::updating(index, || {
                for (bit, field) in xma::UPDATES {
                    if mask & bit != 0 {
                        target.set_field(field, field.get(&source));
                    }
                }
            });
        }
        UpdateXmaReadBuffer => {
            let (index, buffer, size, change_size, change_address, address) =
                (word(p, 0), word(p, 1), word(p, 2), word(p, 3), word(p, 4), word(p, 5));
            let target = xma_context(index)?;
            let (size_field, ptr_field) = match buffer {
                0 => (xma::SIZE_READ0, xma::PTR_READ0),
                1 => (xma::SIZE_READ1, xma::PTR_READ1),
                _ => return Err((E_INVALIDARG, index)),
            };
            voices::updating(index, || {
                if change_size != 0 {
                    target.set_field(size_field, size);
                }
                if change_address != 0 {
                    target.set_field(ptr_field, address);
                }
            });
        }
        IncrementXmaWriteBufferOffsetRead => {
            let (index, increment) = (word(p, 0), word(p, 1));
            voices::advance_read(xma_context(index)?, index, increment);
        }
        EnableXmaContext => {
            xma_context(word(p, 0))?;
            voices::enable(word(p, 0));
        }
        DisableXmaContext => {
            xma_context(word(p, 0))?;
            voices::disable(word(p, 0));
        }
        EnableXmaContexts | DisableXmaContexts => {
            let count = shape::count(Kind::Xma);
            for index in (0..XMA_CONTEXTS).filter(|i| p.data[*i as usize / 32] & 1 << (i % 32) != 0) {
                if index >= count {
                    return Err((crate::abi::ACP_E_INVALID_XMA_CONTEXT, index));
                }
                match p.command {
                    EnableXmaContexts => voices::enable(index),
                    _ => voices::disable(index),
                }
            }
        }
        UpdateXmaContexts => update_xma_entries(word(p, 0), word(p, 1), word(p, 2), word(p, 3))?,
        UpdateAllContexts => update_xma_entries(word(p, 6), word(p, 13), word(p, 20), word(p, 27))?,
        // Refused when submitted (`unimplemented`), so never queued.
        _ => return Err((crate::abi::E_NOTIMPL, p.command as u32)),
    }
    Ok(())
}

fn xma_context(index: u32) -> Result<shape::Context, (i32, u32)> {
    shape::context(Kind::Xma, index).ok_or((crate::abi::ACP_E_INVALID_XMA_CONTEXT, index))
}

fn read_words<const N: usize>(apu: u32) -> Option<[u32; N]> {
    let ptr = heap::existing()?.bytes(apu, N * 4)?;
    // SAFETY: inside the heap; read word by word as the title may be writing it.
    Some(std::array::from_fn(|i| unsafe { ptr.cast::<u32>().add(i).read_unaligned() }))
}

/// The XMA context update entries, direct (`indices` none) or through 16-bit indices.
fn update_xma_entries(count: u32, entries: u32, index_count: u32, indices: u32) -> Result<(), (i32, u32)> {
    let heap = heap::existing().ok_or((E_INVALIDARG, 0))?;
    let picks: Vec<u32> = if index_count == 0 {
        (0..count).collect()
    } else {
        let at = heap.bytes(indices, index_count as usize * 2).ok_or((E_INVALIDARG, indices))?;
        // SAFETY: inside the heap.
        (0..index_count as usize).map(|i| u32::from(unsafe { at.cast::<u16>().add(i).read_unaligned() })).collect()
    };
    for pick in picks {
        if pick >= count {
            return Err((E_INVALIDARG, pick));
        }
        let at = entries.checked_add(pick * xma::ENTRY_BYTES as u32).ok_or((E_INVALIDARG, pick))?;
        let e = read_words::<5>(at).ok_or((E_INVALIDARG, at))?;
        let target = xma_context(e[0])?;
        voices::updating(e[0], || {
            target.set_field(xma::PTR_READ0, e[1]);
            target.set_field(xma::PTR_READ1, e[2]);
            target.set_field(xma::SIZE_READ0, e[3] & 0xffff);
            target.set_field(xma::SIZE_READ1, e[3] >> 16);
            target.set_field(xma::WRITE_BUFFER_OFFSET_READ, e[4] & 0xffff);
            target.set_field(xma::VALID_BUFFER, target.field(xma::VALID_BUFFER) | (e[4] >> 16));
        });
    }
    Ok(())
}

/// What the Core's coprocessor doesn't do yet, by the command and its data: the name it stops
/// the title with.
fn not_yet(command: Command, data: &[u32; 28]) -> Option<String> {
    use Command::*;
    let name = |what: &str| Some(format!("acphal IAcpHal::SubmitCommand({}{what})", command.name()));
    match command {
        RegisterMessage
        | UnregisterMessage
        | UpdateXmaContext
        | UpdateXmaReadBuffer
        | IncrementXmaWriteBufferOffsetRead
        | UpdateXmaContexts
        | EnableXmaContext
        | EnableXmaContexts
        | DisableXmaContext
        | DisableXmaContexts => None,
        UpdateAllContexts => {
            let kinds: Vec<&str> = ["SRC", "EQ/Comp", "Filt/Vol", "DMA read", "DMA write", "PCM"]
                .into_iter()
                .enumerate()
                .filter(|&(i, _)| data[i] != 0)
                .map(|(_, k)| k)
                .collect();
            if kinds.is_empty() { None } else { name(&format!(" with {} entries", kinds.join(", "))) }
        }
        _ => name(""),
    }
}

/// The interface object: its method table, then the Core's connection.
#[repr(C)]
pub struct Acp {
    methods: &'static Methods,
    client: Arc<Client>,
}

#[repr(C)]
struct Methods {
    connect: extern "system" fn(*mut Acp, u32, u32) -> i32,
    disconnect: extern "system" fn(*mut Acp) -> i32,
    submit: extern "system" fn(*mut Acp, u32, u64, u32, *const u32, u32) -> i32,
    pop_message: extern "system" fn(*mut Acp, *mut Message) -> bool,
    message_count: extern "system" fn(*mut Acp) -> u32,
    release: extern "system" fn(*mut Acp),
}

static METHODS: Methods = Methods { connect, disconnect, submit, pop_message, message_count, release };

fn client(this: *mut Acp) -> &'static Client {
    // SAFETY: title code calls methods on an object `AcpHalCreate` made, which lives until
    // `Release`.
    unsafe { &(*this).client }
}

extern "system" fn connect(this: *mut Acp, commands: u32, messages: u32) -> i32 {
    let _scope = owner_scope(Owner::Audio);
    if commands == 0 {
        return E_INVALIDARG;
    }
    let heap = match heap::heap() {
        Ok(heap) => heap,
        Err(e) => return e,
    };
    let mut q = lock(&client(this).queues);
    if q.connected {
        return ACP_E_ALREADY_CONNECTED;
    }
    let mut memory = Vec::new();
    for bytes in [commands.saturating_mul(COMMAND_SLOT), messages.saturating_mul(MESSAGE_SLOT)] {
        if bytes == 0 {
            continue;
        }
        match heap.alloc(bytes, 16, ALLOC_CACHED) {
            Ok((ptr, _)) => memory.push(ptr),
            Err(_) => {
                memory.into_iter().for_each(|p| _ = heap.free(p));
                return E_OUTOFMEMORY;
            }
        }
    }
    *q = Queues { connected: true, command_room: commands as usize, message_room: messages as usize, memory, ..Queues::default() };
    CONNECTED.fetch_add(1, Ordering::SeqCst);
    engine();
    S_OK
}

fn disconnect_queues(q: &mut Queues) -> i32 {
    let _scope = owner_scope(Owner::Audio);
    if !q.connected {
        return ACP_E_NOT_CONNECTED;
    }
    q.commands.clear();
    q.post(MSG_DISCONNECTED, [0; 4]);
    q.connected = false;
    q.free_memory();
    CONNECTED.fetch_sub(1, Ordering::SeqCst);
    S_OK
}

extern "system" fn disconnect(this: *mut Acp) -> i32 {
    disconnect_queues(&mut lock(&client(this).queues))
}

extern "system" fn submit(this: *mut Acp, command: u32, id: u64, frame: u32, data: *const u32, notification: u32) -> i32 {
    let _scope = owner_scope(Owner::Audio);
    let Some(command) = Command::from_u32(command) else {
        return ACP_E_INVALID_COMMAND_TYPE;
    };
    let bytes = command.data_bytes();
    if bytes > 0 && data.is_null() {
        return E_INVALIDARG;
    }
    let mut copied = [0u32; 28];
    // SAFETY: the title passes the command's data structure, of this many bytes.
    unsafe { std::ptr::copy_nonoverlapping(data.cast::<u8>(), copied.as_mut_ptr().cast::<u8>(), bytes) };
    if let Some(name) = not_yet(command, &copied) {
        return crate::unimplemented(&name);
    }
    let mut q = lock(&client(this).queues);
    if !q.connected {
        return ACP_E_NOT_CONNECTED;
    }
    if q.commands.len() >= q.command_room {
        return ACP_E_QUEUE_FULL;
    }
    let now = engine().frame();
    let due = match frame {
        FRAME_ASAP => 0,
        FRAME_NEXT => now + 1,
        f => u64::from(f),
    };
    q.commands.push_back(Pending { command, id, due, data: copied, notification });
    drop(q);
    engine().wake();
    S_OK
}

extern "system" fn pop_message(this: *mut Acp, out: *mut Message) -> bool {
    let Some(message) = lock(&client(this).queues).messages.pop_front() else {
        return false;
    };
    if !out.is_null() {
        // SAFETY: the title passes room for one message.
        unsafe { out.write_unaligned(message) };
    }
    true
}

extern "system" fn message_count(this: *mut Acp) -> u32 {
    lock(&client(this).queues).messages.len() as u32
}

extern "system" fn release(this: *mut Acp) {
    let _scope = owner_scope(Owner::Audio);
    // SAFETY: made by `create` with `Box::into_raw`; the title releases it once.
    let acp = unsafe { Box::from_raw(this) };
    let mut q = lock(&acp.client.queues);
    if q.connected {
        disconnect_queues(&mut q);
    }
}

/// `AcpHalCreate(out)`.
pub(crate) extern "system" fn create(out: *mut *mut Acp) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let _scope = owner_scope(Owner::Audio);
    let client = Arc::new(Client { queues: Mutex::new(Queues::default()) });
    lock(&engine().clients).push(Arc::downgrade(&client));
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(Box::new(Acp { methods: &METHODS, client }))) };
    S_OK
}

static CONNECTED: AtomicU32 = AtomicU32::new(0);

/// Connections open now.
pub fn connected() -> u32 {
    CONNECTED.load(Ordering::SeqCst)
}

/// The coprocessor's clock and the connections it serves.
struct Engine {
    start: Instant,
    frame: AtomicU64,
    clients: Mutex<Vec<Weak<Client>>>,
    thread: OnceLock<std::thread::Thread>,
}

impl Engine {
    fn usec(&self) -> u32 {
        self.start.elapsed().as_micros() as u32
    }

    fn frame(&self) -> u64 {
        self.frame.load(Ordering::Acquire)
    }

    fn wake(&self) {
        if let Some(t) = self.thread.get() {
            t.unpark();
        }
    }

    fn clients(&self) -> Vec<Arc<Client>> {
        let mut clients = lock(&self.clients);
        clients.retain(|c| c.strong_count() > 0);
        clients.iter().filter_map(Weak::upgrade).collect()
    }

    /// One pass: the frames that started since the last, then the commands due.
    fn pass(&self) {
        let elapsed = self.start.elapsed().as_nanos() as u64 / NANOS_PER_FRAME;
        let clients = self.clients();
        while self.frame() < elapsed {
            let frame = self.frame.fetch_add(1, Ordering::AcqRel) + 1;
            clients.iter().for_each(|c| c.frame_start(frame));
        }
        let frame = self.frame();
        clients.iter().for_each(|c| c.run(frame));
    }

    fn until_next_frame(&self) -> Duration {
        let next = Duration::from_nanos((self.frame() + 1) * NANOS_PER_FRAME);
        next.saturating_sub(self.start.elapsed())
    }
}

fn engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    let made = ENGINE.get_or_init(|| Engine {
        start: Instant::now(),
        frame: AtomicU64::new(0),
        clients: Mutex::new(Vec::new()),
        thread: OnceLock::new(),
    });
    made.thread.get_or_init(|| {
        xsemu_telemetry::thread::spawn("audio.acp", xsemu_telemetry::thread::Role::Audio, || {
            let _scope = owner_scope(Owner::Audio);
            let e = engine();
            loop {
                e.pass();
                std::thread::park_timeout(e.until_next_frame());
            }
        })
        .map(|h| h.thread().clone())
        .unwrap_or_else(|e| panic!("the audio coprocessor's thread didn't start: {e}"))
    });
    made
}

/// What the coprocessor did, for the overlay and the log.
pub struct Stats {
    pub commands: AtomicU64,
    pub messages: AtomicU64,
    pub dropped: AtomicU64,
    pub errors: AtomicU64,
}

pub static STATS: Stats =
    Stats { commands: AtomicU64::new(0), messages: AtomicU64::new(0), dropped: AtomicU64::new(0), errors: AtomicU64::new(0) };

#[cfg(test)]
mod tests {
    use super::*;

    fn call<R>(acp: *mut Acp, f: impl FnOnce(&Methods) -> R) -> R {
        // SAFETY: an object `create` made.
        f(unsafe { (*acp).methods })
    }

    fn wait_for(acp: *mut Acp, kind: u32) -> Message {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut m = Message::default();
        while Instant::now() < deadline {
            if (call(acp, |t| t.pop_message))(acp, &mut m) && m.kind == kind {
                return m;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("no message of kind {kind:#x}");
    }

    #[test]
    fn a_connection_runs_commands_and_reports_them() {
        crate::shape::tests::arrays();
        let mut acp = std::ptr::null_mut();
        assert_eq!(create(&mut acp), S_OK);
        let submit = call(acp, |t| t.submit);
        assert_eq!(submit(acp, Command::RegisterMessage as u32, 0, FRAME_ASAP, &MSG_MASK, 0), ACP_E_NOT_CONNECTED);
        assert_eq!((call(acp, |t| t.connect))(acp, 0, 4), E_INVALIDARG);
        assert_eq!((call(acp, |t| t.connect))(acp, 2, 64), S_OK);
        assert_eq!((call(acp, |t| t.connect))(acp, 2, 64), ACP_E_ALREADY_CONNECTED);
        assert!(connected() >= 1);
        assert_eq!(submit(acp, 0, 0, FRAME_ASAP, std::ptr::null(), 0), ACP_E_INVALID_COMMAND_TYPE);
        assert_eq!(submit(acp, Command::RegisterMessage as u32, 0, FRAME_ASAP, std::ptr::null(), 0), E_INVALIDARG);

        let heap = heap::heap().unwrap();
        let (note, note_apu) = heap.alloc(4, 4, crate::abi::ALLOC_NONCACHED).unwrap();
        let mask = MSG_COMMAND_COMPLETED | MSG_AUDIO_FRAME_START | MSG_DISCONNECTED | MSG_ERROR;
        assert_eq!(submit(acp, Command::RegisterMessage as u32, 0x1_0000_0007, FRAME_ASAP, &mask, note_apu), S_OK);
        let done = wait_for(acp, MSG_COMMAND_COMPLETED);
        assert_eq!(done.data[..3], [Command::RegisterMessage as u32, 7, 1]);
        // SAFETY: the notification word.
        assert_eq!(unsafe { note.cast::<u32>().read_volatile() }, 1);
        let frame = wait_for(acp, MSG_AUDIO_FRAME_START);
        assert!(frame.data[0] > 0);

        // An XMA context update copies only the fields its mask names.
        let (data, data_apu) = heap.alloc(64, 64, crate::abi::ALLOC_CACHED).unwrap();
        let mut words = [0u32; xma::WORDS];
        xma::PTR_READ0.set(&mut words, 0x1234_5000);
        xma::SIZE_WRITE.set(&mut words, 7);
        xma::NUM_LOOPS.set(&mut words, 3);
        // SAFETY: a 64-byte block.
        unsafe { std::ptr::copy_nonoverlapping(words.as_ptr(), data.cast::<u32>(), xma::WORDS) };
        let update = [2u32, 0x0008_0000 | 0x40, data_apu];
        assert_eq!(submit(acp, Command::UpdateXmaContext as u32, 9, FRAME_NEXT, update.as_ptr(), 0), S_OK);
        assert_eq!(wait_for(acp, MSG_COMMAND_COMPLETED).data[1], 9);
        let c = shape::context(Kind::Xma, 2).unwrap();
        assert_eq!((c.field(xma::PTR_READ0), c.field(xma::SIZE_WRITE), c.field(xma::NUM_LOOPS)), (0x1234_5000, 7, 0));

        // The write buffer's read offset goes round its ring.
        let increment = [2u32, 12];
        assert_eq!(submit(acp, Command::IncrementXmaWriteBufferOffsetRead as u32, 10, FRAME_ASAP, increment.as_ptr(), 0), S_OK);
        wait_for(acp, MSG_COMMAND_COMPLETED);
        assert_eq!(c.field(xma::WRITE_BUFFER_OFFSET_READ), 5);

        // A context that doesn't exist is an error message, not a stop.
        let bad = [99u32, 1, 0];
        assert_eq!(submit(acp, Command::UpdateXmaReadBuffer as u32, 0, FRAME_ASAP, bad.as_ptr(), 0), S_OK);
        assert_eq!(wait_for(acp, MSG_ERROR).data[..2], [crate::abi::ACP_E_INVALID_XMA_CONTEXT as u32, 99]);

        assert_eq!((call(acp, |t| t.disconnect))(acp), S_OK);
        wait_for(acp, MSG_DISCONNECTED);
        assert_eq!((call(acp, |t| t.disconnect))(acp), ACP_E_NOT_CONNECTED);
        (call(acp, |t| t.release))(acp);
    }

    #[test]
    fn entries_update_contexts_directly_and_through_indices() {
        crate::shape::tests::arrays();
        let heap = heap::heap().unwrap();
        let (entries, entries_apu) = heap.alloc(40, 4, crate::abi::ALLOC_CACHED).unwrap();
        let rows: [[u32; 5]; 2] = [[4, 0xa000, 0xb000, 3 | 4 << 16, 6 | 1 << 16], [5, 0xc000, 0, 1, 2 << 16]];
        // SAFETY: a 40-byte block.
        unsafe { std::ptr::copy_nonoverlapping(rows.as_ptr().cast::<u32>(), entries.cast::<u32>(), 10) };
        let c4 = shape::context(Kind::Xma, 4).unwrap();
        c4.set_field(xma::VALID_BUFFER, 2);
        update_xma_entries(2, entries_apu, 0, 0).unwrap();
        assert_eq!(
            [xma::PTR_READ0, xma::PTR_READ1, xma::SIZE_READ0, xma::SIZE_READ1, xma::WRITE_BUFFER_OFFSET_READ, xma::VALID_BUFFER]
                .map(|f| c4.field(f)),
            [0xa000, 0xb000, 3, 4, 6, 3]
        );
        let (indices, indices_apu) = heap.alloc(4, 4, crate::abi::ALLOC_CACHED).unwrap();
        // SAFETY: a 4-byte block: one index, 1.
        unsafe { indices.cast::<u16>().write(1) };
        update_xma_entries(2, entries_apu, 1, indices_apu).unwrap();
        assert_eq!(shape::context(Kind::Xma, 5).unwrap().field(xma::PTR_READ0), 0xc000);
        assert_eq!(update_xma_entries(1, entries_apu, 1, indices_apu), Err((E_INVALIDARG, 1)));
    }

    #[test]
    fn a_command_the_core_does_not_do_yet_goes_to_the_trap_by_name() {
        static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
        fn hook(name: &str) -> i32 {
            lock(&SEEN).push(name.to_owned());
            crate::abi::E_NOTIMPL
        }
        crate::set_trap_hook(Some(hook));
        let mut acp = std::ptr::null_mut();
        assert_eq!(create(&mut acp), S_OK);
        let r = (call(acp, |t| t.submit))(acp, Command::LoadShapeFlowgraph as u32, 0, FRAME_ASAP, [0u32; 4].as_ptr(), 0);
        crate::set_trap_hook(None);
        (call(acp, |t| t.release))(acp);
        assert_eq!(r, crate::abi::E_NOTIMPL);
        assert_eq!(*lock(&SEEN), ["acphal IAcpHal::SubmitCommand(LOAD_SHAPE_FLOWGRAPH)"]);
    }

    #[test]
    fn update_all_contexts_names_the_kinds_it_cannot_update() {
        let mut data = [0u32; 28];
        assert_eq!(not_yet(Command::UpdateAllContexts, &data), None);
        data[0] = 1;
        data[5] = 2;
        assert_eq!(
            not_yet(Command::UpdateAllContexts, &data).as_deref(),
            Some("acphal IAcpHal::SubmitCommand(UPDATE_ALL_CONTEXTS with SRC, PCM entries)")
        );
        assert!(not_yet(Command::LoadShapeFlowgraph, &data).is_some());
    }
}
