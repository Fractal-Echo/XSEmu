//! SHAPE's XMA decoder: each enabled XMA context is a voice that the Core's thread `audio.xma`
//! decodes from its input buffers into its output ring, the way the console's hardware does.
//!
//! A context names up to two input buffers of 2 KiB packets (pointers, sizes in packets, a valid
//! bit each, the current one, and the read position in bits), a ring of 256-byte blocks of 16-bit
//! PCM (its pointer and size in blocks, the block the hardware writes next, the block the title
//! reads next, and "valid write", which the hardware clears when the ring is full and the title's
//! read offset increment sets again), loops (count, start and end in bits, the subframes kept of
//! the last frame and skipped of the first), the subframes to skip at the start, the sample rate
//! and the channels. Running out of input sets the error status "read buffer invalid".
//!
//! The overlap buffer is how one voice's consecutive contexts go on from each other: the title
//! hands the next context the buffer the last one used, or a copy. Where the console keeps the
//! decoder's overlap there, the Core writes a tag and an id and keeps the decoder's carried state
//! itself, by that id, so the next context resumes from it instead of from a cold decoder.
//!
//! The behaviour follows VIctory-NVIDIA's `crates/victory-hle/src/modules/audio.rs` at tag
//! `v2026.11.29.04` (GPL-3.0), written for XSEmu on 2026-12-02 against the console's context
//! layout; the overlap buffer keeps an id instead of the carried samples, which don't fit in it.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::abi::{Kind, xma as f};
use crate::shape::{self, Context};
use crate::{heap, xma};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

const BLOCK_BYTES: usize = 256;
const SAMPLES_PER_BLOCK: usize = BLOCK_BYTES / 2;
/// Error status: the current read buffer isn't valid (the input ran out).
const READ_BUFFER_INVALID: u32 = 4;
const CONTEXTS: usize = 512;

struct Voice {
    decoder: Option<xma::Decoder>,
    pcm: VecDeque<i16>,
    /// One frame's samples as decoded, kept for the next frame.
    frame: Vec<i16>,
    /// Samples per channel still to drop (the start's or a loop's subframes to skip).
    skip: usize,
    ended: bool,
}

static VOICES: [Mutex<Option<Voice>>; CONTEXTS] = [const { Mutex::new(None) }; CONTEXTS];
/// Which contexts have a voice, a bit each, so a pass visits only those: set after a voice is
/// made, cleared after it is taken.
static ENABLED: [AtomicU64; CONTEXTS / 64] = [const { AtomicU64::new(0) }; CONTEXTS / 64];

fn mark(index: usize, enabled: bool) {
    let bit = 1u64 << (index % 64);
    if enabled {
        ENABLED[index / 64].fetch_or(bit, Ordering::Release);
    } else {
        ENABLED[index / 64].fetch_and(!bit, Ordering::Release);
    }
}

/// The context's sample rate.
fn rate(c: Context) -> u32 {
    [24_000, 32_000, 44_100, 48_000][c.field(f::SAMPLE_RATE) as usize]
}

fn channels(c: Context) -> usize {
    1 + c.field(f::NUM_CHANNELS) as usize
}

fn bytes<'a>(apu: u32, len: usize) -> Option<&'a mut [u8]> {
    let ptr = heap::existing()?.bytes(apu, len)?;
    // SAFETY: inside the heap, which the title and the hardware share as on the console.
    Some(unsafe { std::slice::from_raw_parts_mut(ptr, len) })
}

/// Decoder states carried from one context to the next, by the id in the overlap buffer.
struct Carries {
    next: u32,
    kept: BTreeMap<u32, (usize, xma::Carry)>,
    order: VecDeque<u32>,
}

static CARRIES: Mutex<Carries> = Mutex::new(Carries { next: 1, kept: BTreeMap::new(), order: VecDeque::new() });
const CARRY_TAG: [u8; 4] = *b"XSO1";
/// Carries kept at once; the oldest goes first.
const CARRIES_KEPT: usize = 1024;

fn save_carry(c: Context, decoder: &xma::Decoder) -> bool {
    let Some(buffer) = bytes(c.field(f::PTR_OVERLAP_ADD), 8).filter(|_| c.field(f::PTR_OVERLAP_ADD) != 0) else {
        return false;
    };
    let mut carries = lock(&CARRIES);
    let id = carries.next;
    carries.next = carries.next.wrapping_add(1).max(1);
    carries.kept.insert(id, (decoder.channels(), decoder.carry()));
    carries.order.push_back(id);
    while carries.order.len() > CARRIES_KEPT {
        let old = carries.order.pop_front().unwrap_or_default();
        carries.kept.remove(&old);
    }
    buffer[..4].copy_from_slice(&CARRY_TAG);
    buffer[4..8].copy_from_slice(&id.to_le_bytes());
    true
}

fn resume_carry(c: Context) -> Option<xma::Decoder> {
    let address = c.field(f::PTR_OVERLAP_ADD);
    let buffer = bytes(address, 8).filter(|_| address != 0)?;
    if buffer[..4] != CARRY_TAG {
        return None;
    }
    let id = u32::from_le_bytes([buffer[4], buffer[5], buffer[6], buffer[7]]);
    buffer[..4].fill(0);
    let (kept_channels, carry) = lock(&CARRIES).kept.remove(&id)?;
    (kept_channels == channels(c)).then_some(())?;
    let mut decoder = xma::Decoder::new(channels(c), rate(c));
    decoder.resume(&carry).then_some(decoder)
}

/// `ENABLE_XMA_CONTEXT`: the context starts decoding.
pub fn enable(index: u32) {
    let Some(c) = shape::context(Kind::Xma, index) else {
        return;
    };
    let _scope = owner_scope(Owner::Audio);
    let mut voice = lock(&VOICES[index as usize]);
    c.set_field(f::ERROR_STATUS, 0);
    c.set_field(f::ERROR_SET, 0);
    let decoder = resume_carry(c);
    *voice = Some(Voice {
        decoder,
        pcm: VecDeque::new(),
        frame: Vec::new(),
        skip: c.field(f::NUM_SUBFRAMES_TO_SKIP) as usize * xma::SUBFRAME_SAMPLES,
        ended: false,
    });
    drop(voice);
    mark(index as usize, true);
    STATS.enabled.fetch_add(1, Ordering::Relaxed);
    wake();
}

/// `DISABLE_XMA_CONTEXT`: the context stops; what it decoded and didn't write is dropped.
pub fn disable(index: u32) {
    if let Some(slot) = VOICES.get(index as usize)
        && lock(slot).take().is_some()
    {
        mark(index as usize, false);
        STATS.enabled.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Every context stops: the arrays are released.
pub fn disable_all() {
    (0..CONTEXTS as u32).for_each(disable);
}

/// A change the ACP makes to context `index`, such as a refill, made while its voice isn't
/// decoding: both write the same words.
pub fn updating<R>(index: u32, change: impl FnOnce() -> R) -> R {
    let _voice = VOICES.get(index as usize).map(lock);
    change()
}

/// `INCREMENT_XMA_WRITE_BUFFER_OFFSET_READ`: the title took `blocks` blocks, which frees room.
pub fn advance_read(c: Context, index: u32, blocks: u32) {
    let slot = VOICES.get(index as usize).map(lock);
    let size = c.field(f::SIZE_WRITE).max(1);
    let read = (c.field(f::WRITE_BUFFER_OFFSET_READ) + blocks % size) % size;
    c.set_field(f::WRITE_BUFFER_OFFSET_READ, read);
    if blocks > 0 {
        c.set_field(f::VALID_WRITE, 1);
    }
    drop(slot);
    wake();
}

/// Fills one voice's ring as far as it has room. The end of its input is reported once its last
/// samples are in the ring, so a title that stops reading there has them all.
fn pump(c: Context, voice: &mut Voice) {
    fill(c, voice);
    if voice.ended && voice.pcm.is_empty() && c.field(f::ERROR_STATUS) != READ_BUFFER_INVALID {
        c.set_field(f::ERROR_STATUS, READ_BUFFER_INVALID);
        c.set_field(f::ERROR_SET, 1);
    }
}

fn fill(c: Context, voice: &mut Voice) {
    let size = c.field(f::SIZE_WRITE);
    if size == 0 {
        return;
    }
    while c.field(f::VALID_WRITE) == 1 {
        // A skipped frame or an input boundary moves the decoder on without samples: a few steps
        // at most per block, so a broken looping voice can't hold its lock for good.
        for _ in 0..8 {
            if voice.pcm.len() >= SAMPLES_PER_BLOCK || !decode(c, voice) {
                break;
            }
        }
        if voice.pcm.is_empty() || (voice.pcm.len() < SAMPLES_PER_BLOCK && !voice.ended) {
            return;
        }
        let write = c.field(f::OFFSET_WRITE) % size;
        let Some(out) = bytes(c.field(f::PTR_WRITE).wrapping_add(write * BLOCK_BYTES as u32), BLOCK_BYTES) else {
            return;
        };
        let n = voice.pcm.len().min(SAMPLES_PER_BLOCK);
        for (pair, s) in out.as_chunks_mut::<2>().0.iter_mut().zip(voice.pcm.drain(..n).chain(std::iter::repeat(0))) {
            *pair = s.to_le_bytes();
        }
        STATS.blocks.fetch_add(1, Ordering::Relaxed);
        let write = (write + 1) % size;
        c.set_field(f::OFFSET_WRITE, write);
        if write == c.field(f::WRITE_BUFFER_OFFSET_READ) % size {
            // Full: nothing more until the title takes blocks.
            c.set_field(f::VALID_WRITE, 0);
        }
    }
}

/// Decodes the next frame of the current input into the voice's samples; false when there is
/// nothing left to decode.
fn decode(c: Context, voice: &mut Voice) -> bool {
    let valid = c.field(f::VALID_BUFFER);
    if voice.ended {
        // The title can refill either input while the context stays enabled.
        if valid == 0 {
            return false;
        }
        voice.ended = false;
        if c.field(f::ERROR_STATUS) == READ_BUFFER_INVALID {
            c.set_field(f::ERROR_STATUS, 0);
            c.set_field(f::ERROR_SET, 0);
        }
    }
    let mut current = c.field(f::CURRENT_BUFFER);
    if valid & (1 << current) == 0 {
        if valid & (1 << (1 - current)) == 0 {
            // Out of input: the decoder's carry goes to the overlap buffer for the next context;
            // without one, its tail goes out.
            if let Some(decoder) = &mut voice.decoder
                && !save_carry(c, decoder)
            {
                let mut tail = Vec::new();
                decoder.flush(&mut tail);
                voice.pcm.extend(tail);
            }
            voice.ended = true;
            return !voice.pcm.is_empty();
        }
        current = 1 - current;
        c.set_field(f::CURRENT_BUFFER, current);
        c.set_field(f::OFFSET_READ, 0);
    }
    let (data, mut valid_bit) = input(c, current);
    let Some(data) = data else {
        c.set_field(valid_bit, 0);
        return true;
    };
    let mut at = c.field(f::OFFSET_READ) as usize;
    if at < 32 {
        at = 32 + xma::packet(data, 0).map_or(0, |p| p.first_frame_bit as usize);
    }
    let Some((frame, crossed)) = read_frame(c, current, data, at) else {
        c.set_field(valid_bit, 0);
        return true;
    };
    if crossed {
        // The frame went on into the other input, which is now the current one.
        c.set_field(valid_bit, 0);
        c.set_field(f::CURRENT_BUFFER, 1 - current);
        valid_bit = input(c, 1 - current).1;
    }
    let channels = channels(c);
    let decoder = voice.decoder.get_or_insert_with(|| xma::Decoder::new(channels, rate(c)));
    let mut pcm = std::mem::take(&mut voice.frame);
    pcm.clear();
    STATS.frames.fetch_add(1, Ordering::Relaxed);
    if decoder.decode(&frame.data, frame.bits, &mut pcm).is_err() {
        STATS.bad_frames.fetch_add(1, Ordering::Relaxed);
    }
    let mut next = frame.next.unwrap_or(0);
    let loops = c.field(f::NUM_LOOPS);
    let loop_end = c.field(f::LOOP_END_OFFSET) as usize;
    let ends_loop = loop_end != 0 && (frame.start == loop_end || (frame.start < loop_end && frame.next.is_none_or(|n| loop_end < n)));
    let looping = loops > 0 && ends_loop;
    if looping {
        let keep = (c.field(f::LOOP_SUBFRAME_END) as usize + 1) * xma::SUBFRAME_SAMPLES * channels;
        pcm.truncate(keep);
        next = c.field(f::LOOP_START_OFFSET) as usize;
        if loops != 255 {
            c.set_field(f::NUM_LOOPS, loops - 1);
        }
    }
    let skip = (voice.skip * channels).min(pcm.len());
    voice.skip -= skip / channels;
    voice.pcm.extend(&pcm[skip..]);
    voice.frame = pcm;
    if looping {
        // The loop's skip is of its first frame, decoded next.
        voice.skip = c.field(f::LOOP_SUBFRAME_SKIP) as usize * xma::SUBFRAME_SAMPLES;
    }
    if next == 0 {
        c.set_field(valid_bit, 0);
    }
    c.set_field(f::OFFSET_READ, next as u32);
    true
}

/// Input buffer `n`'s packets and its valid bit.
fn input<'a>(c: Context, n: u32) -> (Option<&'a mut [u8]>, crate::abi::Field) {
    let (address, packets, valid_bit) = match n {
        0 => (c.field(f::PTR_READ0), c.field(f::SIZE_READ0), f::VALID_BUFFER0),
        _ => (c.field(f::PTR_READ1), c.field(f::SIZE_READ1), f::VALID_BUFFER1),
    };
    (bytes(address & !0x7ff, packets as usize * xma::PACKET_BYTES), valid_bit)
}

/// The frame at bit `at` of the current input. One that runs past the input's end goes on in the
/// other input when that one is valid, as the hardware reads it: then the frame's next start is a
/// position in the other input, and the flag is set.
fn read_frame(c: Context, current: u32, data: &[u8], at: usize) -> Option<(xma::Frame, bool)> {
    if let Some(frame) = xma::read_frame(data, at) {
        return Some((frame, false));
    }
    if c.field(f::VALID_BUFFER) & (1 << (1 - current)) == 0 {
        return None;
    }
    let other = input(c, 1 - current).0?;
    let packet_bits = xma::PACKET_BYTES * 8;
    let first = at / packet_bits;
    let tail = data.get(first * xma::PACKET_BYTES..)?;
    let mut joined = Vec::with_capacity(tail.len() + other.len());
    joined.extend_from_slice(tail);
    // The current input's last packet goes straight on to the other input's first.
    joined[tail.len().checked_sub(xma::PACKET_BYTES - 3)?] = 0;
    joined.extend_from_slice(other);
    let tail_bits = tail.len() * 8;
    let mut frame = xma::read_frame(&joined, at - first * packet_bits)?;
    frame.start = at;
    frame.next = frame.next.and_then(|n| n.checked_sub(tail_bits));
    Some((frame, true))
}

/// One pass over the enabled voices.
fn pass() {
    let start = Instant::now();
    for (word, bits) in ENABLED.iter().enumerate() {
        let mut bits = bits.load(Ordering::Acquire);
        while bits != 0 {
            let index = word * 64 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let mut voice = lock(&VOICES[index]);
            if let Some(v) = voice.as_mut()
                && let Some(c) = shape::context(Kind::Xma, index as u32)
            {
                pump(c, v);
            }
        }
    }
    STATS.decode_nanos.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
}

/// Starts the decoder's thread on the first enabled voice, and has it fill rings now.
fn wake() {
    static THREAD: OnceLock<std::thread::Thread> = OnceLock::new();
    THREAD
        .get_or_init(|| {
            xsemu_telemetry::thread::spawn("audio.xma", xsemu_telemetry::thread::Role::Audio, || {
                let _scope = owner_scope(Owner::Audio);
                loop {
                    pass();
                    // A 256-byte block lasts 2.7 ms of 48 kHz mono.
                    std::thread::park_timeout(std::time::Duration::from_millis(2));
                }
            })
            .map(|h| h.thread().clone())
            .unwrap_or_else(|e| panic!("the XMA decoder's thread didn't start: {e}"))
        })
        .unpark();
}

/// What the XMA decoder did, for the overlay and the log.
pub struct Stats {
    pub enabled: AtomicU32,
    pub frames: AtomicU64,
    pub bad_frames: AtomicU64,
    pub blocks: AtomicU64,
    pub decode_nanos: AtomicU64,
}

pub static STATS: Stats = Stats {
    enabled: AtomicU32::new(0),
    frames: AtomicU64::new(0),
    bad_frames: AtomicU64::new(0),
    blocks: AtomicU64::new(0),
    decode_nanos: AtomicU64::new(0),
};

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::abi::{ALLOC_CACHED, ALLOC_NONCACHED};

    /// Puts `data` in the heap as input buffer 0 of context `index`, with a ring of `blocks`
    /// blocks, mono at 48 kHz.
    fn set_up(index: u32, data: &[u8], blocks: u32) -> (Context, *mut u8) {
        shape::tests::arrays();
        let heap = heap::heap().unwrap();
        let (input, input_apu) = heap.alloc(data.len() as u32, 2048, ALLOC_CACHED).unwrap();
        // SAFETY: a block of this many bytes.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), input, data.len()) };
        let (ring, ring_apu) = heap.alloc(blocks * BLOCK_BYTES as u32, 256, ALLOC_CACHED).unwrap();
        let (_, overlap_apu) = heap.alloc(256, 128, ALLOC_NONCACHED).unwrap();
        let c = shape::context(Kind::Xma, index).unwrap();
        (0..16).for_each(|w| c.set(w, 0));
        c.set_field(f::PTR_READ0, input_apu);
        c.set_field(f::SIZE_READ0, (data.len() / xma::PACKET_BYTES) as u32);
        c.set_field(f::VALID_BUFFER, 1);
        c.set_field(f::PTR_WRITE, ring_apu);
        c.set_field(f::SIZE_WRITE, blocks);
        c.set_field(f::VALID_WRITE, 1);
        c.set_field(f::SAMPLE_RATE, 3);
        c.set_field(f::PTR_OVERLAP_ADD, overlap_apu);
        (c, ring)
    }

    fn until(what: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !what() {
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Release benchmark of a pass over the voices with none enabled, the decoder thread's cost
    /// every 2 ms while a title plays no XMA:
    /// `cargo test --release -p xsemu-audio idle_pass_throughput -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore = "benchmark"]
    fn idle_pass_throughput() {
        disable_all();
        let rounds = 20_000;
        let mut best = f64::MAX;
        for _ in 0..5 {
            let started = Instant::now();
            for _ in 0..rounds {
                pass();
            }
            best = best.min(started.elapsed().as_secs_f64() * 1e6 / rounds as f64);
        }
        println!("xma voices: {best:.2} us an idle pass");
    }

    #[test]
    fn a_voice_fills_its_ring_waits_for_the_title_and_reports_the_end_of_its_input() {
        let mut noise = xma::tests::Noise(0x9e37_79b9_7f4a_7c15);
        let (data, frames) = xma::tests::noise_stream(&mut noise, 4, 4);
        assert!(frames > 8);
        let (c, _) = set_up(6, &data, 4);
        enable(6);
        // Four blocks in, the ring is full and the hardware stops writing.
        until(|| c.field(f::VALID_WRITE) == 0);
        assert_eq!(c.field(f::OFFSET_WRITE), 0);
        // The title takes two; two more come.
        advance_read(c, 6, 2);
        until(|| c.field(f::VALID_WRITE) == 0);
        assert_eq!((c.field(f::OFFSET_WRITE), c.field(f::WRITE_BUFFER_OFFSET_READ)), (2, 2));
        // Taking blocks until the input runs out ends with "read buffer invalid".
        until(|| {
            if c.field(f::VALID_WRITE) == 0 {
                advance_read(c, 6, 4);
            }
            c.field(f::ERROR_STATUS) == READ_BUFFER_INVALID
        });
        assert_eq!((c.field(f::ERROR_SET), c.field(f::VALID_BUFFER)), (1, 0));
        // The decoder's state went to the overlap buffer, for the next context to go on from.
        let overlap = bytes(c.field(f::PTR_OVERLAP_ADD), 8).unwrap();
        assert_eq!(overlap[..4], CARRY_TAG);
        disable(6);
        assert!(resume_carry(c).is_some());
        assert!(resume_carry(c).is_none(), "a carry is gone on from once");
    }

    /// The end of the input is reported only once the voice's last samples are in its ring: a
    /// title that stops reading when it sees the report has had them all. Pumped here directly,
    /// one block of ring at a time, so the check doesn't depend on the decoder thread's timing.
    #[test]
    fn the_end_of_the_input_is_reported_after_the_last_samples() {
        let mut noise = xma::tests::Noise(0x5851_f42d_4c95_7f2d);
        let (data, _) = xma::tests::noise_stream(&mut noise, 2, 4);
        let (c, _) = set_up(8, &data, 1);
        c.set_field(f::PTR_OVERLAP_ADD, 0);
        let mut voice = Voice { decoder: None, pcm: VecDeque::new(), frame: Vec::new(), skip: 0, ended: false };
        for _ in 0..10_000 {
            pump(c, &mut voice);
            if c.field(f::ERROR_STATUS) == READ_BUFFER_INVALID {
                assert!(voice.ended && voice.pcm.is_empty(), "{} samples not yet in the ring", voice.pcm.len());
                return;
            }
            if c.field(f::VALID_WRITE) == 0 {
                // The title takes the block.
                c.set_field(f::VALID_WRITE, 1);
            }
        }
        panic!("the input never ended");
    }

    /// Every sample the voice decodes, taking its ring's blocks as a title takes them, until its
    /// input runs out.
    fn play(c: Context, index: u32, ring: *mut u8) -> Vec<i16> {
        let blocks = c.field(f::SIZE_WRITE);
        let mut pcm = Vec::new();
        let mut read = 0;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(Instant::now() < deadline, "timed out with {} samples", pcm.len());
            let write = c.field(f::OFFSET_WRITE);
            let full = c.field(f::VALID_WRITE) == 0;
            let ready = if full { blocks } else { (write + blocks - read) % blocks };
            for i in 0..ready {
                let block = (read + i) % blocks;
                // SAFETY: inside the ring.
                let bytes = unsafe { std::slice::from_raw_parts(ring.add(block as usize * BLOCK_BYTES), BLOCK_BYTES) };
                pcm.extend(bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)));
            }
            if ready > 0 {
                read = (read + ready) % blocks;
                advance_read(c, index, ready);
            } else if c.field(f::ERROR_STATUS) == READ_BUFFER_INVALID {
                break;
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        disable(index);
        pcm
    }

    #[test]
    fn a_frame_split_between_the_two_inputs_is_decoded_whole() {
        let mut noise = xma::tests::Noise(0x2545_f491_4f6c_dd1d);
        let (data, _) = xma::tests::noise_stream(&mut noise, 6, 4);
        // A packet that starts with the rest of a frame begun in the one before.
        let split = (1..6).find(|&k| xma::packet(&data, k).unwrap().first_frame_bit != 0).unwrap();
        let (c, ring) = set_up(0, &data, 16);
        c.set_field(f::PTR_OVERLAP_ADD, 0);
        enable(0);
        let whole = play(c, 0, ring);

        let (c, ring) = set_up(1, &data[..split * xma::PACKET_BYTES], 16);
        let rest = &data[split * xma::PACKET_BYTES..];
        let (second, second_apu) = heap::heap().unwrap().alloc(rest.len() as u32, 2048, ALLOC_CACHED).unwrap();
        // SAFETY: a block of this many bytes.
        unsafe { std::ptr::copy_nonoverlapping(rest.as_ptr(), second, rest.len()) };
        c.set_field(f::PTR_READ1, second_apu);
        c.set_field(f::SIZE_READ1, (rest.len() / xma::PACKET_BYTES) as u32);
        c.set_field(f::VALID_BUFFER, 3);
        c.set_field(f::PTR_OVERLAP_ADD, 0);
        enable(1);
        let split = play(c, 1, ring);
        assert!(whole.len() > 4 * xma::FRAME_SAMPLES);
        assert!(whole == split, "{} samples whole, {} split", whole.len(), split.len());
    }

    /// A voice's ring, taken block by block as a title takes it, against a reference decoder's
    /// 16-bit PCM of the same stream: `XSEMU_XMA_REFERENCE=<dir>` with `mono.xmadata` and
    /// `mono.ref` (made outside the repository).
    #[test]
    #[ignore = "needs reference files outside the repository"]
    fn a_voice_plays_what_a_reference_decoder_decodes() {
        let dir = std::path::PathBuf::from(std::env::var("XSEMU_XMA_REFERENCE").unwrap());
        let data = std::fs::read(dir.join("mono.xmadata")).unwrap();
        let reference: Vec<i16> =
            std::fs::read(dir.join("mono.ref")).unwrap().as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
        const BLOCKS: u32 = 31;
        let (c, ring) = set_up(3, &data, BLOCKS);
        c.set_field(f::PTR_OVERLAP_ADD, 0);
        enable(3);
        let pcm = play(c, 3, ring);
        let best = (0..2048)
            .map(|d| {
                let n = reference.len().min(pcm.len().saturating_sub(d));
                let e: f64 = (0..n).map(|i| (f64::from(pcm[d + i]) - f64::from(reference[i])).powi(2)).sum();
                (e, d)
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .unwrap();
        let signal: f64 = reference.iter().map(|&s| f64::from(s).powi(2)).sum();
        let snr = 10.0 * (signal / best.0.max(1.0)).log10();
        println!("voice: {} samples, delay {}, SNR {snr:.1} dB", pcm.len(), best.1);
        assert!(snr > 40.0);
    }
}
