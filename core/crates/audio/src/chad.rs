//! \`chad\`, the console's audio DSP: streams that convolve blocks of float samples with an
//! impulse response (reverb, and sounds heard through something), or run other block transforms,
//! on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates streams, and submits one
//! command per block (a scale ramped across it, an input and an output buffer). Activation hands
//! back a status block: the sequence of the last command submitted, of the last one processed, of
//! the first that failed, and a result. The title reads it a block later and treats a command not
//! yet processed as an overrun. The Core's thread \`audio.dsp\` processes the commands in the order
//! they were submitted.
//!
//! The impulse response arrives already in the coprocessor's layout, as VIctory-NVIDIA read it
//! from a retail title's responses: windows of \`2B\` floats for blocks of \`B\` frames, each the
//! unscaled \`2B\`-point FFT of the response's samples from one block before that window's own
//! block (window \`k\` covers samples \`(k-1)B..(k+1)B\`, zeros before 0), bins 0 to \`B-1\`
//! interleaved re/im, bin 0's imaginary slot 0 (no Nyquist bin); a last window that starts with the
//! word \`0xFFFFACE1\` is the hardware's schedule, not response data. An input block, zero padded
//! to \`2B\`, times window \`k\` gives in the second half of the inverse FFT that block's share of
//! the output \`k\` blocks later. The output is that exact convolution; how the hardware scales its
//! result isn't known (VIctory-NVIDIA doubles it, by ear).
//!
//! Computed: convolutions of 512- or 1024-frame blocks, mono, or stereo with one response for both
//! channels, interleaved or deinterleaved. Not computed, silence out and counted: a stereo
//! response, a response not in the layout above, and the forward and inverse transforms, whose
//! layouts aren't known.
//!
//! The behaviour follows VIctory-NVIDIA's \`crates/victory-hle/src/modules/dsp.rs\` and
//! \`dsp/convolve.rs\` at tag \`v2026.11.29.04\` (GPL-3.0), written for XSEmu on 2026-12-02 against
//! the console's layouts.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::abi::{E_INVALIDARG, E_OUTOFMEMORY, S_OK};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

const E_POINTER: i32 = 0x8000_4003_u32 as i32;
pub const QUEUE_FULL: i32 = 0x8AC8_10A0_u32 as i32;
pub const NOT_ALL_HANDLES_DEACTIVATED: i32 = 0x8AC8_10A4_u32 as i32;

/// \`XDspProcessType\`.
const CONVOLUTION: u32 = 1;
const FORWARD_TRANSFORM: u32 = 2;
const INVERSE_TRANSFORM: u32 = 3;
/// \`XDspActivationOptions\`.
const DEINTERLEAVED: u32 = 2;
const POLAR: u32 = 4;
const STEREO_RESPONSE: u32 = 8;

/// The word that starts the hardware's schedule after a response's windows.
const SCHEDULE: u32 = 0xFFFF_ACE1;
/// Commands a stream holds before it is processed; the Core's choice.
const QUEUE: usize = 16;

/// \`XDspActivationParameters\`.
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct Activation {
    pub kind: u32,
    pub options: u32,
    pub block_frames: u32,
    pub channels: u32,
    pub response_floats: u32,
    pub response: u64,
}

/// \`XDspStatus\`, which the title reads while the DSP writes it.
#[repr(C)]
#[derive(Default)]
pub struct Status {
    pub last_submitted: AtomicU32,
    pub last_processed: AtomicU32,
    pub first_failed: AtomicU32,
    pub result: AtomicI32,
}

/// \`XDspCommand\`.
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct Command {
    pub begin_scale: f32,
    pub end_scale: f32,
    pub input: u64,
    pub output: u64,
    pub block_buffer_multiplier: u64,
}

const _: () = assert!(size_of::<Activation>() == 28);
const _: () = assert!(size_of::<Status>() == 16);
const _: () = assert!(size_of::<Command>() == 32);

/// What the DSP did, for the overlay and the log.
pub struct Stats {
    pub connections: AtomicU32,
    pub streams: AtomicU32,
    pub blocks: AtomicU64,
    /// Blocks given silence because their kind isn't computed.
    pub silent: AtomicU64,
    /// Blocks whose input and tail were silent: silence out with no arithmetic.
    pub skipped: AtomicU64,
    /// Blocks whose input was silent while the tail still rang: no forward transform.
    pub silent_inputs: AtomicU64,
    pub nanos: AtomicU64,
}

pub static STATS: Stats = Stats {
    connections: AtomicU32::new(0),
    streams: AtomicU32::new(0),
    blocks: AtomicU64::new(0),
    silent: AtomicU64::new(0),
    skipped: AtomicU64::new(0),
    silent_inputs: AtomicU64::new(0),
    nanos: AtomicU64::new(0),
};

pub struct Connection {
    max_streams: u32,
    active: AtomicU32,
}

pub struct Stream {
    connection: Arc<Connection>,
    frames: usize,
    channels: usize,
    deinterleaved: bool,
    status: Box<Status>,
    pending: Mutex<VecDeque<(u32, Command)>>,
    /// Touched by \`audio.dsp\` only, and held while it processes a block.
    engine: Mutex<Option<Engine>>,
    /// Set by \`XDspDeactivate\` while it holds \`engine\`: after that \`audio.dsp\` touches none of
    /// the title's buffers for this stream.
    closed: AtomicBool,
}

/// A computed stream's convolvers, one per channel, and its scratch: the block's input by channel
/// and one channel's output.
struct Engine {
    convolvers: Vec<Convolver>,
    input: Vec<f32>,
    out: Vec<f32>,
}

static CONNECTIONS: Mutex<Vec<Arc<Connection>>> = Mutex::new(Vec::new());
static STREAMS: Mutex<Vec<Arc<Stream>>> = Mutex::new(Vec::new());

fn find<T>(all: &Mutex<Vec<Arc<T>>>, handle: *const c_void) -> Option<Arc<T>> {
    lock(all).iter().find(|c| Arc::as_ptr(c).cast() == handle).cloned()
}

/// \`XDspConnectWithMaximumStreamLimit\`.
pub(crate) extern "system" fn connect(
    base: *mut c_void,
    base_length: u32,
    response_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut c_void,
) -> i32 {
    if base.is_null() || !(0x1_0000..=0x1F40_0000).contains(&base_length) || response_seconds > 128 || max_streams > 256 || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    let _scope = owner_scope(Owner::Audio);
    let connection = Arc::new(Connection { max_streams, active: AtomicU32::new(0) });
    // SAFETY: checked non-null.
    unsafe { out.write_unaligned(Arc::as_ptr(&connection) as *mut c_void) };
    lock(&CONNECTIONS).push(connection);
    STATS.connections.fetch_add(1, Ordering::Relaxed);
    S_OK
}

/// \`XDspDisconnect\`: once its streams are deactivated.
pub(crate) extern "system" fn disconnect(handle: *mut c_void) -> i32 {
    let mut all = lock(&CONNECTIONS);
    let Some(at) = all.iter().position(|c| Arc::as_ptr(c) as *mut c_void == handle) else {
        return E_INVALIDARG;
    };
    if all[at].active.load(Ordering::Acquire) > 0 {
        return NOT_ALL_HANDLES_DEACTIVATED;
    }
    all.swap_remove(at);
    STATS.connections.fetch_sub(1, Ordering::Relaxed);
    S_OK
}

fn valid(a: &Activation) -> bool {
    let (kind, options, frames, channels) = (a.kind, a.options, a.block_frames, a.channels);
    let shape = match kind {
        CONVOLUTION => (1..=2).contains(&channels) && matches!(frames, 512 | 1024) && options & POLAR == 0,
        FORWARD_TRANSFORM | INVERSE_TRANSFORM => channels == 1 && matches!(frames, 512 | 1024 | 2048),
        _ => false,
    };
    shape && (options & (DEINTERLEAVED | STEREO_RESPONSE) == 0 || channels == 2)
}

/// \`XDspActivate\`: a stream and its status block.
pub(crate) extern "system" fn activate(
    handle: *mut c_void,
    activation: *const Activation,
    status: *mut *const Status,
    out: *mut *mut c_void,
) -> i32 {
    if status.is_null() || out.is_null() {
        return E_POINTER;
    }
    let Some(connection) = find(&CONNECTIONS, handle).filter(|_| !activation.is_null()) else {
        return E_INVALIDARG;
    };
    // SAFETY: checked non-null; the title's parameters.
    let a = unsafe { activation.read_unaligned() };
    if !valid(&a) {
        return E_INVALIDARG;
    }
    if connection.active.fetch_add(1, Ordering::AcqRel) >= connection.max_streams {
        connection.active.fetch_sub(1, Ordering::AcqRel);
        return E_OUTOFMEMORY;
    }
    let _scope = owner_scope(Owner::Audio);
    let (frames, channels) = (a.block_frames as usize, a.channels as usize);
    let computed = a.kind == CONVOLUTION && a.options & STEREO_RESPONSE == 0 && a.response != 0;
    let convolvers = computed
        .then(|| {
            // SAFETY: the title's parameters say the response holds this many floats.
            let response = unsafe { std::slice::from_raw_parts(a.response as *const f32, a.response_floats as usize) };
            Convolver::new(response, frames).map(|c| Engine {
                convolvers: vec![c; channels],
                input: vec![0.0; frames * channels],
                out: vec![0.0; frames],
            })
        })
        .flatten();
    let stream = Arc::new(Stream {
        connection,
        frames,
        channels,
        deinterleaved: a.options & DEINTERLEAVED != 0,
        status: Box::default(),
        pending: Mutex::new(VecDeque::with_capacity(QUEUE)),
        engine: Mutex::new(convolvers),
        closed: AtomicBool::new(false),
    });
    // SAFETY: checked non-null.
    unsafe {
        status.write_unaligned(&raw const *stream.status);
        out.write_unaligned(Arc::as_ptr(&stream) as *mut c_void);
    }
    lock(&STREAMS).push(stream);
    STATS.streams.fetch_add(1, Ordering::Relaxed);
    S_OK
}

/// \`XDspDeactivate\`: after the commands it has, which the DSP finishes first. It returns once
/// \`audio.dsp\` is done with the stream, as the title may free its buffers then.
pub(crate) extern "system" fn deactivate(handle: *mut c_void) -> i32 {
    let Some(stream) = find(&STREAMS, handle) else {
        return E_INVALIDARG;
    };
    while !lock(&stream.pending).is_empty() {
        wake();
        std::thread::sleep(Duration::from_millis(1));
    }
    {
        let mut all = lock(&STREAMS);
        let Some(at) = all.iter().position(|s| Arc::ptr_eq(s, &stream)) else {
            return E_INVALIDARG;
        };
        all.swap_remove(at);
    }
    let engine = lock(&stream.engine);
    stream.closed.store(true, Ordering::Release);
    lock(&stream.pending).clear();
    drop(engine);
    stream.connection.active.fetch_sub(1, Ordering::AcqRel);
    STATS.streams.fetch_sub(1, Ordering::Relaxed);
    S_OK
}

/// \`XDspSubmitCommand\`: \`sequence\`, when given, gets the command's sequence number.
pub(crate) extern "system" fn submit(handle: *mut c_void, command: *const Command, sequence: *mut u32) -> i32 {
    let Some(stream) = find(&STREAMS, handle).filter(|_| !command.is_null()) else {
        return E_INVALIDARG;
    };
    // SAFETY: checked non-null; copied, as the title's is often on its stack.
    let command = unsafe { command.read_unaligned() };
    let mut pending = lock(&stream.pending);
    if pending.len() >= QUEUE {
        return QUEUE_FULL;
    }
    let next = stream.status.last_submitted.load(Ordering::Relaxed).wrapping_add(1);
    stream.status.last_submitted.store(next, Ordering::Release);
    pending.push_back((next, command));
    drop(pending);
    if !sequence.is_null() {
        // SAFETY: an optional out parameter.
        unsafe { sequence.write_unaligned(next) };
    }
    wake();
    S_OK
}

/// Starts \`audio.dsp\` on the first command, and has it process what is submitted.
fn wake() {
    static THREAD: OnceLock<std::thread::Thread> = OnceLock::new();
    THREAD
        .get_or_init(|| {
            let _scope = owner_scope(Owner::Audio);
            xsemu_telemetry::thread::spawn("audio.dsp", xsemu_telemetry::thread::Role::Audio, || {
                let _scope = owner_scope(Owner::Audio);
                loop {
                    process_submitted();
                    std::thread::park();
                }
            })
            .map(|h| h.thread().clone())
            .unwrap_or_else(|e| panic!("the audio DSP's thread didn't start: {e}"))
        })
        .unpark();
}

fn process_submitted() {
    loop {
        let live: Vec<Arc<Stream>> = lock(&STREAMS).clone();
        let mut ran = false;
        for stream in live {
            let mut engine = lock(&stream.engine);
            while !stream.closed.load(Ordering::Acquire) {
                let next = lock(&stream.pending).front().copied();
                let Some((sequence, command)) = next else {
                    break;
                };
                ran = true;
                let start = Instant::now();
                stream.process(engine.as_mut(), &command);
                STATS.nanos.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
                stream.status.result.store(S_OK, Ordering::Relaxed);
                stream.status.last_processed.store(sequence, Ordering::Release);
                lock(&stream.pending).pop_front();
            }
        }
        if !ran {
            return;
        }
    }
}

impl Stream {
    /// One block: the convolution where it is computed, silence otherwise, then the scale.
    fn process(&self, engine: Option<&mut Engine>, command: &Command) {
        let (frames, channels) = (self.frames, self.channels);
        if command.output == 0 {
            return;
        }
        STATS.blocks.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the title's output holds one block of the stream, and no other slice of it is
        // alive.
        let output = unsafe { std::slice::from_raw_parts_mut(command.output as *mut f32, frames * channels) };
        let Some(engine) = engine.filter(|_| command.input != 0) else {
            STATS.silent.fetch_add(1, Ordering::Relaxed);
            output.fill(0.0);
            return;
        };
        // The input is copied before the output is made, a channel at a time: a title may
        // convolve in place.
        // SAFETY: the title's input holds one block of the stream.
        let input = unsafe { std::slice::from_raw_parts(command.input as *const f32, frames * channels) };
        let at = |c: usize, i: usize| if self.deinterleaved { c * frames + i } else { i * channels + c };
        for c in 0..channels {
            for (i, s) in engine.input[c * frames..(c + 1) * frames].iter_mut().enumerate() {
                *s = input[at(c, i)];
            }
        }
        let (mut skipped, mut silent_input) = (true, true);
        for (c, convolver) in engine.convolvers.iter_mut().enumerate() {
            let done = convolver.process(&engine.input[c * frames..(c + 1) * frames], &mut engine.out);
            skipped &= done == Block::Skipped;
            silent_input &= done != Block::Computed;
            for (i, s) in engine.out.iter().enumerate() {
                output[at(c, i)] = *s;
            }
        }
        if skipped {
            STATS.skipped.fetch_add(1, Ordering::Relaxed);
        } else if silent_input {
            STATS.silent_inputs.fetch_add(1, Ordering::Relaxed);
        }
        let (begin, end) = (command.begin_scale, command.end_scale);
        if (begin, end) != (1.0, 1.0) {
            let step = (end - begin) / frames as f32;
            for i in 0..frames {
                let scale = begin + i as f32 * step;
                for c in 0..channels {
                    let at = if self.deinterleaved { c * frames + i } else { i * channels + c };
                    output[at] *= scale;
                }
            }
        }
    }
}

/// The convolution's transforms for blocks of `b` frames: the `2b`-point FFT of a real block (its
/// second half zero) and back, each done as a `b`-point complex FFT, with every table made once
/// per size.
struct Transforms {
    /// `b`, the complex FFT's size.
    m: usize,
    reverse: Vec<u32>,
    /// The radix-2 stages' twiddles, `e^(-iπk/h)` for `k < h`, the stage of half size `h` from
    /// `h - 1` on.
    stage_re: Vec<f32>,
    stage_im: Vec<f32>,
    /// `e^(-2πik/2b)` for `k < b`, which joins the even and odd samples' halves.
    join_re: Vec<f32>,
    join_im: Vec<f32>,
}

fn transforms(b: usize) -> &'static Transforms {
    static SIZES: [OnceLock<Transforms>; 2] = [OnceLock::new(), OnceLock::new()];
    SIZES[usize::from(b == 1024)].get_or_init(|| {
        let _scope = owner_scope(Owner::Audio);
        let m = b;
        let bits = m.trailing_zeros();
        let reverse = (0..m as u32).map(|i| i.reverse_bits() >> (u32::BITS - bits)).collect();
        let turn = |k: usize, of: usize| {
            let a = -std::f64::consts::PI * k as f64 / of as f64;
            (a.cos() as f32, a.sin() as f32)
        };
        let (stage_re, stage_im) = (0..bits).flat_map(|s| (0..1usize << s).map(move |k| turn(k, 1 << s))).unzip();
        let (join_re, join_im) = (0..m).map(|k| turn(k, m)).unzip();
        Transforms { m, reverse, stage_re, stage_im, join_re, join_im }
    })
}

impl Transforms {
    /// A forward complex FFT of `m` points in place, from natural order to bit-reversed order
    /// (decimation in frequency).
    #[inline(always)]
    fn bit_reversed_out(&self, re: &mut [f32], im: &mut [f32]) {
        let m = self.m;
        let (re, im) = (&mut re[..m], &mut im[..m]);
        let mut h = m / 2;
        while h >= 4 {
            let (wr, wi) = (&self.stage_re[h - 1..2 * h - 1], &self.stage_im[h - 1..2 * h - 1]);
            for (r, i) in re.chunks_exact_mut(2 * h).zip(im.chunks_exact_mut(2 * h)) {
                let (ar, br) = r.split_at_mut(h);
                let (ai, bi) = i.split_at_mut(h);
                let (br, bi, wr, wi) = (&mut br[..h], &mut bi[..h], &wr[..h], &wi[..h]);
                for k in 0..h {
                    let (dr, di) = (ar[k] - br[k], ai[k] - bi[k]);
                    ar[k] += br[k];
                    ai[k] += bi[k];
                    br[k] = dr * wr[k] - di * wi[k];
                    bi[k] = dr * wi[k] + di * wr[k];
                }
            }
            h /= 2;
        }
        // The last two stages, whose twiddles are 1 and -i.
        for (r, i) in re.as_chunks_mut::<4>().0.iter_mut().zip(im.as_chunks_mut::<4>().0) {
            let (a0r, a0i, a2r, a2i) = (r[0] + r[2], i[0] + i[2], r[0] - r[2], i[0] - i[2]);
            let (a1r, a1i, a3r, a3i) = (r[1] + r[3], i[1] + i[3], r[1] - r[3], i[1] - i[3]);
            *r = [a0r + a1r, a0r - a1r, a2r + a3i, a2r - a3i];
            *i = [a0i + a1i, a0i - a1i, a2i - a3r, a2i + a3r];
        }
    }

    /// A forward complex FFT of `m` points in place, from bit-reversed order to natural order
    /// (decimation in time); called with `re` and `im` swapped, it is the inverse, unscaled.
    #[inline(always)]
    fn bit_reversed_in(&self, re: &mut [f32], im: &mut [f32]) {
        let m = self.m;
        let (re, im) = (&mut re[..m], &mut im[..m]);
        // The first two stages, whose twiddles are 1 and -i.
        for (r, i) in re.as_chunks_mut::<4>().0.iter_mut().zip(im.as_chunks_mut::<4>().0) {
            let (a0r, a0i, a1r, a1i) = (r[0] + r[1], i[0] + i[1], r[0] - r[1], i[0] - i[1]);
            let (a2r, a2i, a3r, a3i) = (r[2] + r[3], i[2] + i[3], r[2] - r[3], i[2] - i[3]);
            *r = [a0r + a2r, a1r + a3i, a0r - a2r, a1r - a3i];
            *i = [a0i + a2i, a1i - a3r, a0i - a2i, a1i + a3r];
        }
        let mut h = 4;
        while h < m {
            let (wr, wi) = (&self.stage_re[h - 1..2 * h - 1], &self.stage_im[h - 1..2 * h - 1]);
            for (r, i) in re.chunks_exact_mut(2 * h).zip(im.chunks_exact_mut(2 * h)) {
                let (ar, br) = r.split_at_mut(h);
                let (ai, bi) = i.split_at_mut(h);
                let (br, bi, wr, wi) = (&mut br[..h], &mut bi[..h], &wr[..h], &wi[..h]);
                for k in 0..h {
                    let (tr, ti) = (br[k] * wr[k] - bi[k] * wi[k], br[k] * wi[k] + bi[k] * wr[k]);
                    br[k] = ar[k] - tr;
                    bi[k] = ai[k] - ti;
                    ar[k] += tr;
                    ai[k] += ti;
                }
            }
            h *= 2;
        }
    }

    /// Bins 0 to `m - 1` of the `2m`-point FFT of `input` (`m` samples, then `m` zeros), bin 0's
    /// imaginary part 0; `zr` and `zi` are scratch of `m`.
    #[inline(always)]
    fn forward(&self, input: &[f32], zr: &mut [f32], zi: &mut [f32], out_re: &mut [f32], out_im: &mut [f32]) {
        let m = self.m;
        // The even samples as the real part, the odd as the imaginary.
        for ((r, i), pair) in zr.iter_mut().zip(zi.iter_mut()).zip(input[..m].as_chunks::<2>().0) {
            *r = pair[0];
            *i = pair[1];
        }
        zr[m / 2..m].fill(0.0);
        zi[m / 2..m].fill(0.0);
        self.bit_reversed_out(zr, zi);
        let (out_re, out_im) = (&mut out_re[..m], &mut out_im[..m]);
        out_re[0] = zr[0] + zi[0];
        out_im[0] = 0.0;
        // Bins k and m - k from the same two points of the complex transform.
        for k in 1..=m / 2 {
            let (j, l) = (self.reverse[k] as usize, self.reverse[m - k] as usize);
            let (pr, pi, qr, qi) = (zr[j], zi[j], zr[l], zi[l]);
            for (k, (ar, ai), (br, bi)) in [(k, (pr, pi), (qr, -qi)), (m - k, (qr, qi), (pr, -pi))] {
                let (er, ei, or, oi) = (ar + br, ai + bi, ai - bi, br - ar);
                let (wr, wi) = (self.join_re[k], self.join_im[k]);
                out_re[k] = 0.5 * (er + (or * wr - oi * wi));
                out_im[k] = 0.5 * (ei + (or * wi + oi * wr));
            }
        }
    }

    /// The second half of the `2m`-point inverse FFT, scaled by `1/2m`, of the real signal whose
    /// bins 0 to `m - 1` are `y_re`, `y_im` (no Nyquist bin); `zr` and `zi` are scratch of `m`.
    #[inline(always)]
    fn inverse(&self, y_re: &[f32], y_im: &[f32], zr: &mut [f32], zi: &mut [f32], output: &mut [f32]) {
        let m = self.m;
        let (y_re, y_im) = (&y_re[..m], &y_im[..m]);
        // Bin 0's partner is the Nyquist bin, which is 0.
        zr[0] = y_re[0] - y_im[0];
        zi[0] = y_im[0] + y_re[0];
        // Points k and m - k from the same two bins.
        for k in 1..=m / 2 {
            let (pr, pi, qr, qi) = (y_re[k], y_im[k], y_re[m - k], y_im[m - k]);
            for (k, (ar, ai), (cr, ci)) in [(k, (pr, pi), (qr, -qi)), (m - k, (qr, qi), (pr, -pi))] {
                let (er, ei, dr, di) = (ar + cr, ai + ci, ar - cr, ai - ci);
                let (wr, wi) = (self.join_re[k], -self.join_im[k]);
                let (or, oi) = (dr * wr - di * wi, dr * wi + di * wr);
                let at = self.reverse[k] as usize;
                zr[at] = er - oi;
                zi[at] = ei + or;
            }
        }
        self.bit_reversed_in(zi, zr);
        let scale = 0.5 / m as f32;
        for ((pair, &r), &i) in output[..m].as_chunks_mut::<2>().0.iter_mut().zip(&zr[m / 2..m]).zip(&zi[m / 2..m]) {
            *pair = [r * scale, i * scale];
        }
    }
}

/// What a convolver did with a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Block {
    Computed,
    /// Silent input, so no forward transform; the tail still rang.
    SilentInput,
    /// Silent input and a silent tail: silence out, no arithmetic.
    Skipped,
}

/// One channel's uniformly partitioned convolution.
#[derive(Clone)]
struct Convolver {
    /// Frames per block; windows and transforms are twice that.
    b: usize,
    /// The response's windows: `parts` of `b` bins, real and imaginary apart.
    h_re: Vec<f32>,
    h_im: Vec<f32>,
    parts: usize,
    /// The last `parts` input spectra, a ring; `head` is the newest.
    x_re: Vec<f32>,
    x_im: Vec<f32>,
    /// Which of the ring's spectra came from a block that wasn't silent; a silent one adds nothing.
    loud: Vec<bool>,
    head: usize,
    /// Silent input blocks in a row: once the ring holds only silence, so does the output.
    quiet: usize,
    /// Scratch of `b` each: the complex transform's halves, and the summed spectrum.
    zr: Vec<f32>,
    zi: Vec<f32>,
    yr: Vec<f32>,
    yi: Vec<f32>,
}

impl Convolver {
    /// `None` when the response isn't in the coprocessor's layout for blocks of `b` frames.
    fn new(response: &[f32], b: usize) -> Option<Convolver> {
        let n = 2 * b;
        if response.is_empty() || !response.len().is_multiple_of(n) {
            return None;
        }
        let mut parts = response.len() / n;
        if response[(parts - 1) * n].to_bits() == SCHEDULE {
            parts -= 1;
        }
        // Trailing windows of zeros add nothing.
        while parts > 0 && response[(parts - 1) * n..parts * n].iter().all(|&v| v == 0.0) {
            parts -= 1;
        }
        let parts = parts.max(1);
        let window = |k: usize| response[k * n..(k + 1) * n].as_chunks::<2>().0;
        let h_re = (0..parts).flat_map(|k| window(k).iter().map(|c| c[0])).collect();
        let h_im = (0..parts).flat_map(|k| window(k).iter().enumerate().map(|(bin, c)| if bin == 0 { 0.0 } else { c[1] })).collect();
        transforms(b);
        Some(Convolver {
            b,
            h_re,
            h_im,
            parts,
            x_re: vec![0.0; parts * b],
            x_im: vec![0.0; parts * b],
            loud: vec![false; parts],
            head: 0,
            quiet: usize::MAX,
            zr: vec![0.0; b],
            zi: vec![0.0; b],
            yr: vec![0.0; b],
            yi: vec![0.0; b],
        })
    }

    /// One block of `b` frames in, one out.
    fn process(&mut self, input: &[f32], output: &mut [f32]) -> Block {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx") {
            // SAFETY: the CPU has AVX.
            return unsafe { self.process_avx(input, output) };
        }
        self.process_with(input, output)
    }

    /// [`Self::process`] in AVX's 8 lanes: the same operations in the same order, so the same bits.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx")]
    fn process_avx(&mut self, input: &[f32], output: &mut [f32]) -> Block {
        self.process_with(input, output)
    }

    #[inline(always)]
    fn process_with(&mut self, input: &[f32], output: &mut [f32]) -> Block {
        let b = self.b;
        let silent = input.iter().all(|&v| v == 0.0 || !v.is_finite());
        self.quiet = if silent { self.quiet.saturating_add(1) } else { 0 };
        self.head = (self.head + 1) % self.parts;
        self.loud[self.head] = !silent;
        if silent && self.quiet >= self.parts {
            output.fill(0.0);
            return Block::Skipped;
        }
        let slot = self.head * b;
        let t = transforms(b);
        if !silent {
            // The block's samples, a non-finite one as 0, are read from `output`'s room.
            for (o, &v) in output.iter_mut().zip(input) {
                *o = if v.is_finite() { v } else { 0.0 };
            }
            t.forward(output, &mut self.zr, &mut self.zi, &mut self.x_re[slot..slot + b], &mut self.x_im[slot..slot + b]);
        }
        // The sum over k of X[t-k] H[k], the silent spectra left out.
        let (yr, yi) = (&mut self.yr[..b], &mut self.yi[..b]);
        yr.fill(0.0);
        yi.fill(0.0);
        for k in 0..self.parts {
            let at = (self.head + self.parts - k) % self.parts;
            if !self.loud[at] {
                continue;
            }
            let (x, h) = (at * b, k * b);
            let (xr, xi, hr, hi) = (&self.x_re[x..x + b], &self.x_im[x..x + b], &self.h_re[h..h + b], &self.h_im[h..h + b]);
            for (((((yr, yi), &xr), &xi), &hr), &hi) in yr.iter_mut().zip(yi.iter_mut()).zip(xr).zip(xi).zip(hr).zip(hi) {
                *yr += xr * hr - xi * hi;
                *yi += xr * hi + xi * hr;
            }
        }
        yi[0] = 0.0;
        t.inverse(&self.yr, &self.yi, &mut self.zr, &mut self.zi, output);
        if silent { Block::SilentInput } else { Block::Computed }
    }
}

/// The DSP's line for the overlay and the log; none until a title connects.
pub fn status() -> Option<String> {
    let s = &STATS;
    let blocks = s.blocks.load(Ordering::Relaxed);
    let connections = s.connections.load(Ordering::Relaxed);
    (connections > 0 || blocks > 0).then(|| {
        format!(
            "Audio DSP: {connections} connected, {} streams, {blocks} blocks ({} silent, not computed; {} skipped as silent, {} with silent input), {:.1} ms processing",
            s.streams.load(Ordering::Relaxed),
            s.silent.load(Ordering::Relaxed),
            s.skipped.load(Ordering::Relaxed),
            s.silent_inputs.load(Ordering::Relaxed),
            s.nanos.load(Ordering::Relaxed) as f64 / 1e6
        )
    })
}

#[cfg(test)]
mod tests {
    use std::mem::offset_of;

    use super::*;

    /// A plain complex radix-2 FFT of `n` points, the reference the tests lay responses out with.
    struct Fft {
        n: usize,
        cos: Vec<f32>,
        sin: Vec<f32>,
        reverse: Vec<u32>,
    }

    fn fft(n: usize) -> &'static Fft {
        static SIZES: [OnceLock<Fft>; 2] = [OnceLock::new(), OnceLock::new()];
        SIZES[usize::from(n == 2048)].get_or_init(|| {
            let bits = n.trailing_zeros();
            let reverse = (0..n as u32).map(|i| i.reverse_bits() >> (u32::BITS - bits)).collect();
            let (cos, sin) = (0..n / 2)
                .map(|k| {
                    let a = -2.0 * std::f64::consts::PI * k as f64 / n as f64;
                    (a.cos() as f32, a.sin() as f32)
                })
                .unzip();
            Fft { n, cos, sin, reverse }
        })
    }

    impl Fft {
        /// In place; \`inverse\` flips the exponent's sign and doesn't scale.
        fn run(&self, re: &mut [f32], im: &mut [f32], inverse: bool) {
            let n = self.n;
            for (i, &j) in self.reverse.iter().enumerate() {
                let j = j as usize;
                if i < j {
                    re.swap(i, j);
                    im.swap(i, j);
                }
            }
            let sign = if inverse { -1.0 } else { 1.0 };
            let mut len = 2;
            while len <= n {
                let half = len / 2;
                let step = n / len;
                for start in (0..n).step_by(len) {
                    for k in 0..half {
                        let (wr, wi) = (self.cos[k * step], sign * self.sin[k * step]);
                        let (a, b) = (start + k, start + k + half);
                        let (br, bi) = (re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr);
                        re[b] = re[a] - br;
                        im[b] = im[a] - bi;
                        re[a] += br;
                        im[a] += bi;
                    }
                }
                len *= 2;
            }
        }
    }

    /// A response in the coprocessor's layout for blocks of \`b\` frames, from its samples.
    fn layout(response: &[f32], b: usize) -> Vec<f32> {
        let n = 2 * b;
        let windows = response.len().div_ceil(b) + 1;
        let mut out = vec![0.0f32; (windows + 1) * n];
        for k in 0..windows {
            let (mut re, mut im) = (vec![0.0f32; n], vec![0.0f32; n]);
            for (i, r) in re.iter_mut().enumerate() {
                let t = (k * b + i) as isize - b as isize;
                if t >= 0 && (t as usize) < response.len() {
                    *r = response[t as usize];
                }
            }
            fft(n).run(&mut re, &mut im, false);
            for bin in 0..b {
                out[k * n + 2 * bin] = re[bin];
                out[k * n + 2 * bin + 1] = if bin == 0 { 0.0 } else { im[bin] };
            }
        }
        out[windows * n] = f32::from_bits(SCHEDULE);
        out
    }

    fn direct(input: &[f32], response: &[f32], n: usize) -> f32 {
        (0..=n).filter(|&m| n - m < response.len()).map(|m| input[m] * response[n - m]).sum()
    }

    fn connect_one(max_streams: u32) -> (*mut c_void, Vec<u8>) {
        let mut base = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(connect(base.as_mut_ptr().cast(), 0x1_0000, 24, max_streams, 2, &mut dsp), S_OK);
        (dsp, base)
    }

    fn stream(dsp: *mut c_void, a: &Activation) -> (*mut c_void, &'static Status) {
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(activate(dsp, a, &mut status, &mut stream), S_OK);
        // SAFETY: the stream's status block, alive until it is deactivated (the tests leak none
        // past that).
        (stream, unsafe { &*status })
    }

    /// Submits a block and waits for the DSP to process it.
    fn block(stream: *mut c_void, status: &Status, input: &[f32], output: &mut [f32], scales: [f32; 2]) {
        let command = Command {
            begin_scale: scales[0],
            end_scale: scales[1],
            input: input.as_ptr() as u64,
            output: output.as_mut_ptr() as u64,
            block_buffer_multiplier: 0,
        };
        let mut sequence = 0;
        assert_eq!(submit(stream, &command, &mut sequence), S_OK);
        assert_eq!(status.last_submitted.load(Ordering::Acquire), sequence);
        let deadline = Instant::now() + Duration::from_secs(10);
        while status.last_processed.load(Ordering::Acquire) != sequence {
            assert!(Instant::now() < deadline, "block {sequence} not processed");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(status.result.load(Ordering::Relaxed), S_OK);
    }

    #[test]
    fn layouts_match_the_console() {
        assert_eq!(
            [
                offset_of!(Activation, options),
                offset_of!(Activation, block_frames),
                offset_of!(Activation, channels),
                offset_of!(Activation, response_floats),
                offset_of!(Activation, response)
            ],
            [4, 8, 12, 16, 20]
        );
        assert_eq!([offset_of!(Status, last_processed), offset_of!(Status, first_failed), offset_of!(Status, result)], [4, 8, 12]);
        assert_eq!(
            [
                offset_of!(Command, end_scale),
                offset_of!(Command, input),
                offset_of!(Command, output),
                offset_of!(Command, block_buffer_multiplier)
            ],
            [4, 8, 16, 24]
        );
    }

    #[test]
    fn a_convolution_matches_the_direct_sum_across_blocks() {
        for b in [512, 1024] {
            let response: Vec<f32> = (0..2500).map(|i| ((i * 37 % 101) as f32 - 50.0) / 400.0 * (-(i as f32) / 900.0).exp()).collect();
            let mut c = Convolver::new(&layout(&response, b), b).unwrap();
            let input: Vec<f32> = (0..b * 5).map(|i| ((i * 13 % 29) as f32 - 14.0) / 20.0).collect();
            let mut got = vec![0.0f32; b * 5];
            for (i, o) in input.chunks(b).zip(got.chunks_mut(b)) {
                c.process(i, o);
            }
            for (n, got) in got.iter().enumerate() {
                let want = direct(&input, &response, n);
                assert!((got - want).abs() < 2e-3, "{b}-frame blocks, sample {n}: {got} vs {want}");
            }
        }
        // Silence in, once the ring is silent, gives silence without arithmetic.
        let mut c = Convolver::new(&layout(&[1.0, 0.5], 1024), 1024).unwrap();
        let mut out = vec![1.0f32; 1024];
        for _ in 0..3 {
            assert_eq!(c.process(&[0.0; 1024], &mut out), Block::Skipped);
        }
        assert!(out.iter().all(|&v| v == 0.0));
        assert!(Convolver::new(&[0.0; 100], 1024).is_none(), "not whole windows");
    }

    /// Silent blocks between loud ones: the tail rings on through them, matching the direct sum,
    /// and once it has rung out the blocks are skipped and silent.
    #[test]
    fn silence_lets_the_tail_ring_out_then_skips() {
        let b = 512;
        let response: Vec<f32> = (0..1800).map(|i| ((i * 37 % 101) as f32 - 50.0) / 400.0 * (-(i as f32) / 900.0).exp()).collect();
        let mut c = Convolver::new(&layout(&response, b), b).unwrap();
        let loud = [true, false, true, true, false, false, false, false, false, false, false];
        let input: Vec<f32> =
            loud.iter().flat_map(|&on| (0..b).map(move |i| if on { ((i * 13 % 29) as f32 - 14.0) / 20.0 } else { 0.0 })).collect();
        let mut got = vec![1.0f32; input.len()];
        let done: Vec<Block> = input.chunks(b).zip(got.chunks_mut(b)).map(|(i, o)| c.process(i, o)).collect();
        for (n, got) in got.iter().enumerate() {
            let want = direct(&input, &response, n);
            // The layout keeps no Nyquist bin; after a silent block that leaves up to about 2e-3.
            assert!((got - want).abs() < 3e-3, "sample {n}: {got} vs {want}");
        }
        let parts = c.parts;
        assert!(parts < 8, "{parts} windows");
        assert_eq!(&done[..5], &[Block::Computed, Block::SilentInput, Block::Computed, Block::Computed, Block::SilentInput]);
        // Blocks 4 on are silent; `parts` blocks after the last loud one, its spectrum has left the
        // ring and the tail has rung out.
        assert!(done[4..3 + parts].iter().all(|&d| d == Block::SilentInput), "{done:?}");
        assert!(done[3 + parts..].iter().all(|&d| d == Block::Skipped), "{done:?}");
        assert!(got[(3 + parts) * b..].iter().all(|&v| v == 0.0));
    }

    /// The AVX path gives the same bits as the baseline one.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx_matches_the_baseline_bit_for_bit() {
        if !std::arch::is_x86_feature_detected!("avx") {
            eprintln!("SKIPPED: no AVX");
            return;
        }
        for b in [512, 1024] {
            let response: Vec<f32> = (0..9000).map(|i| ((i * 7919 % 1000) as f32 - 500.0) / 5e4).collect();
            let mut base = Convolver::new(&layout(&response, b), b).unwrap();
            let mut avx = base.clone();
            let (mut want, mut got) = (vec![0.0f32; b], vec![0.0f32; b]);
            for block in 0..40 {
                let input: Vec<f32> =
                    (0..b).map(|i| if block % 9 < 6 { (((block * b + i) * 31 % 17) as f32 - 8.0) / 8.0 } else { 0.0 }).collect();
                // SAFETY: the CPU has AVX, checked above.
                let kinds = (base.process_with(&input, &mut want), unsafe { avx.process_avx(&input, &mut got) });
                assert_eq!(kinds.0, kinds.1);
                assert!(want.iter().zip(&got).all(|(a, b)| a.to_bits() == b.to_bits()), "{b}-frame blocks, block {block}");
            }
        }
    }

    /// A stream as a title drives it: blocks submitted, the status block read back, the scale
    /// ramped across a block.
    #[test]
    fn a_mono_stream_convolves_and_ramps_its_scale() {
        let (dsp, _base) = connect_one(4);
        let response = layout(&[0.0, 0.0, 0.5], 1024);
        let a = Activation {
            kind: CONVOLUTION,
            block_frames: 1024,
            channels: 1,
            response_floats: response.len() as u32,
            response: response.as_ptr() as u64,
            ..Activation::default()
        };
        let (s, status) = stream(dsp, &a);
        let input: Vec<f32> = (0..1024).map(|i| (i % 7) as f32 / 7.0).collect();
        let mut output = vec![0.0f32; 1024];
        block(s, status, &input, &mut output, [1.0, 1.0]);
        for n in 2..1024 {
            assert!((output[n] - input[n - 2] * 0.5).abs() < 1e-4, "sample {n}");
        }
        // A scale from 1 down to 0 across the next block.
        block(s, status, &input, &mut output, [1.0, 0.0]);
        for n in 0..1024 {
            let earlier = if n < 2 { input[1022 + n] } else { input[n - 2] };
            let want = earlier * 0.5 * (1.0 - n as f32 / 1024.0);
            assert!((output[n] - want).abs() < 1e-3, "sample {n}: {} vs {want}", output[n]);
        }
        assert_eq!(status.last_processed.load(Ordering::Acquire), 2);
        assert_eq!(disconnect(dsp), NOT_ALL_HANDLES_DEACTIVATED);
        assert_eq!(deactivate(s), S_OK);
        assert_eq!(deactivate(s), E_INVALIDARG);
        assert_eq!(disconnect(dsp), S_OK);
    }

    /// Deactivation returns only after the DSP has run every command it had, as the title frees
    /// the buffers then.
    #[test]
    fn deactivation_waits_for_the_commands_it_has() {
        let (dsp, _base) = connect_one(1);
        let response = layout(&vec![1e-3; 96_000], 1024);
        let a = Activation {
            kind: CONVOLUTION,
            block_frames: 1024,
            channels: 1,
            response_floats: response.len() as u32,
            response: response.as_ptr() as u64,
            ..Activation::default()
        };
        let (s, _status) = stream(dsp, &a);
        let input = vec![1.0f32; 1024];
        let mut outputs = vec![vec![f32::NAN; 1024]; 8];
        for output in &mut outputs {
            let command = Command {
                begin_scale: 1.0,
                end_scale: 1.0,
                input: input.as_ptr() as u64,
                output: output.as_mut_ptr() as u64,
                block_buffer_multiplier: 0,
            };
            assert_eq!(submit(s, &command, std::ptr::null_mut()), S_OK);
        }
        assert_eq!(deactivate(s), S_OK);
        assert!(outputs.iter().all(|o| o.iter().all(|v| !v.is_nan())), "every block ran before it returned");
        assert_eq!(disconnect(dsp), S_OK);
    }

    #[test]
    fn a_stereo_stream_convolves_both_channels_with_one_response() {
        let response = layout(&[0.0, 1.0], 512);
        let left: Vec<f32> = (0..512).map(|i| i as f32 / 512.0).collect();
        let right: Vec<f32> = left.iter().map(|v| -v).collect();
        for deinterleaved in [false, true] {
            let (dsp, _base) = connect_one(4);
            let options = if deinterleaved { DEINTERLEAVED } else { 0 };
            let a = Activation {
                kind: CONVOLUTION,
                options,
                block_frames: 512,
                channels: 2,
                response_floats: response.len() as u32,
                response: response.as_ptr() as u64,
            };
            let (s, status) = stream(dsp, &a);
            let input: Vec<f32> = if deinterleaved {
                left.iter().chain(&right).copied().collect()
            } else {
                left.iter().zip(&right).flat_map(|(l, r)| [*l, *r]).collect()
            };
            let mut output = vec![0.0f32; 1024];
            block(s, status, &input, &mut output, [1.0, 1.0]);
            for n in 1..512 {
                let (l, r) = if deinterleaved { (output[n], output[512 + n]) } else { (output[2 * n], output[2 * n + 1]) };
                // The layout keeps no Nyquist bin, which leaves an error of about 1/2048 here.
                assert!(
                    (l - left[n - 1]).abs() < 2e-3 && (r - right[n - 1]).abs() < 2e-3,
                    "deinterleaved {deinterleaved}, frame {n}: {l} {r}"
                );
            }
            assert_eq!(deactivate(s), S_OK);
            assert_eq!(disconnect(dsp), S_OK);
        }
    }

    #[test]
    fn what_is_not_computed_gives_silence() {
        let (dsp, _base) = connect_one(4);
        let silent = STATS.silent.load(Ordering::Relaxed);
        let transform = Activation { kind: FORWARD_TRANSFORM, block_frames: 2048, channels: 1, ..Activation::default() };
        let (s, status) = stream(dsp, &transform);
        let input = vec![1.0f32; 2048];
        let mut output = vec![1.0f32; 2048];
        block(s, status, &input, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&v| v == 0.0));
        assert!(STATS.silent.load(Ordering::Relaxed) > silent);
        assert_eq!(deactivate(s), S_OK);
        assert_eq!(disconnect(dsp), S_OK);
    }

    /// Time per 1024-frame block for responses of 2 and 24 seconds, loud, then once the input
    /// has gone silent (the tail rings out, then silence); a block lasts 21.3 ms:
    /// `cargo test --release -p xsemu-audio convolution_throughput -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore = "benchmark"]
    fn convolution_throughput() {
        for seconds in [2, 24] {
            let response: Vec<f32> = (0..seconds * 48_000).map(|i| ((i * 7919 % 1000) as f32 - 500.0) / 5e5).collect();
            let mut warm = Convolver::new(&layout(&response, 1024), 1024).unwrap();
            let input: Vec<f32> = (0..1024).map(|i| ((i * 31 % 17) as f32 - 8.0) / 8.0).collect();
            let silence = vec![0.0f32; 1024];
            let mut out = vec![0.0f32; 1024];
            // Every window of the ring loud, as in a reverb that has been playing.
            for _ in 0..warm.parts {
                warm.process(&input, &mut out);
            }
            let fresh = warm;
            let blocks = if seconds == 2 { 400 } else { 100 };
            let (mut loud, mut quiet) = (f64::MAX, f64::MAX);
            for _ in 0..5 {
                let mut c = fresh.clone();
                let start = Instant::now();
                for _ in 0..blocks {
                    c.process(std::hint::black_box(&input), &mut out);
                }
                loud = loud.min(start.elapsed().as_secs_f64() * 1e6 / blocks as f64);
                let start = Instant::now();
                for _ in 0..2 * c.parts {
                    c.process(std::hint::black_box(&silence), &mut out);
                }
                quiet = quiet.min(start.elapsed().as_secs_f64() * 1e6 / (2 * c.parts) as f64);
                std::hint::black_box(&out);
            }
            println!(
                "{seconds} s response ({} windows): {loud:.1} us a loud block, {quiet:.1} us a silent one (tail, then silence)",
                fresh.parts
            );
        }
    }

    #[test]
    fn refuses_what_the_hardware_refuses() {
        let mut dsp = std::ptr::null_mut();
        let mut base = vec![0u8; 0x1_0000];
        assert_eq!(connect(base.as_mut_ptr().cast(), 0x8000, 24, 4, 2, &mut dsp), E_INVALIDARG, "base too small");
        assert_eq!(connect(base.as_mut_ptr().cast(), 0x1_0000, 24, 4, 3, &mut dsp), E_INVALIDARG, "three channels");
        assert_eq!(connect(base.as_mut_ptr().cast(), 0x1_0000, 24, 4, 2, std::ptr::null_mut()), E_POINTER);
        let (dsp, _base) = connect_one(1);
        let mono = Activation { kind: CONVOLUTION, block_frames: 1024, channels: 1, ..Activation::default() };
        let (mut status, mut s) = (std::ptr::null(), std::ptr::null_mut());
        for bad in [
            Activation { options: DEINTERLEAVED, ..mono },
            Activation { block_frames: 2048, ..mono },
            Activation { kind: 9, ..mono },
            Activation { kind: FORWARD_TRANSFORM, channels: 2, ..mono },
            Activation { options: POLAR, ..mono },
        ] {
            assert_eq!(activate(dsp, &bad, &mut status, &mut s), E_INVALIDARG);
        }
        let (first, _) = stream(dsp, &mono);
        assert_eq!(activate(dsp, &mono, &mut status, &mut s), E_OUTOFMEMORY, "one stream at most");
        assert_eq!(submit(std::ptr::dangling_mut(), &Command::default(), std::ptr::null_mut()), E_INVALIDARG);
        assert_eq!(deactivate(first), S_OK);
        assert_eq!(disconnect(dsp), S_OK);
        assert_eq!(disconnect(dsp), E_INVALIDARG);
    }
}
