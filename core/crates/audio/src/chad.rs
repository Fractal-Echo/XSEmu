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
    pub nanos: AtomicU64,
}

pub static STATS: Stats = Stats {
    connections: AtomicU32::new(0),
    streams: AtomicU32::new(0),
    blocks: AtomicU64::new(0),
    silent: AtomicU64::new(0),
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
    engine: Mutex<Option<Vec<Convolver>>>,
    /// Set by \`XDspDeactivate\` while it holds \`engine\`: after that \`audio.dsp\` touches none of
    /// the title's buffers for this stream.
    closed: AtomicBool,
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
            Convolver::new(response, frames).map(|c| vec![c; channels])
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
                stream.process(engine.as_deref_mut(), &command);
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
    fn process(&self, convolvers: Option<&mut [Convolver]>, command: &Command) {
        let (frames, channels) = (self.frames, self.channels);
        if command.output == 0 {
            return;
        }
        STATS.blocks.fetch_add(1, Ordering::Relaxed);
        // The input is copied before the output is made: a title may convolve in place.
        let input = (command.input != 0).then(|| {
            // SAFETY: the title's input holds one block of the stream.
            unsafe { std::slice::from_raw_parts(command.input as *const f32, frames * channels) }.to_vec()
        });
        // SAFETY: the title's output holds one block of the stream, and no other slice of it is
        // alive.
        let output = unsafe { std::slice::from_raw_parts_mut(command.output as *mut f32, frames * channels) };
        let (Some(convolvers), Some(input)) = (convolvers, input) else {
            STATS.silent.fetch_add(1, Ordering::Relaxed);
            output.fill(0.0);
            return;
        };
        let mut block = vec![0.0f32; frames];
        let mut out = vec![0.0f32; frames];
        for (c, convolver) in convolvers.iter_mut().enumerate() {
            let at = |i: usize| if self.deinterleaved { c * frames + i } else { i * channels + c };
            for (i, s) in block.iter_mut().enumerate() {
                *s = input[at(i)];
            }
            convolver.process(&block, &mut out);
            for (i, s) in out.iter().enumerate() {
                output[at(i)] = *s;
            }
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

/// A complex radix-2 FFT, its twiddles and bit reversal made once per size.
struct Fft {
    n: usize,
    cos: Vec<f32>,
    sin: Vec<f32>,
    reverse: Vec<u32>,
}

fn fft(n: usize) -> &'static Fft {
    static SIZES: [OnceLock<Fft>; 2] = [OnceLock::new(), OnceLock::new()];
    SIZES[usize::from(n == 2048)].get_or_init(|| {
        let _scope = owner_scope(Owner::Audio);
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

/// One channel's uniformly partitioned convolution.
#[derive(Clone)]
struct Convolver {
    /// Frames per block; windows and transforms are twice that.
    b: usize,
    /// The response's windows: \`parts\` of \`b\` bins, real and imaginary apart.
    h_re: Vec<f32>,
    h_im: Vec<f32>,
    parts: usize,
    /// The last \`parts\` input spectra, a ring; \`head\` is the newest.
    x_re: Vec<f32>,
    x_im: Vec<f32>,
    head: usize,
    /// Silent input blocks in a row: once the ring holds only silence, so does the output.
    quiet: usize,
}

impl Convolver {
    /// \`None\` when the response isn't in the coprocessor's layout for blocks of \`b\` frames.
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
        Some(Convolver { b, h_re, h_im, parts, x_re: vec![0.0; parts * b], x_im: vec![0.0; parts * b], head: 0, quiet: usize::MAX })
    }

    /// One block of \`b\` frames in, one out.
    fn process(&mut self, input: &[f32], output: &mut [f32]) {
        let (b, n) = (self.b, 2 * self.b);
        let silent = input.iter().all(|&v| v == 0.0 || !v.is_finite());
        self.quiet = if silent { self.quiet.saturating_add(1) } else { 0 };
        self.head = (self.head + 1) % self.parts;
        let slot = self.head * b;
        if silent {
            self.x_re[slot..slot + b].fill(0.0);
            self.x_im[slot..slot + b].fill(0.0);
            if self.quiet >= self.parts {
                output.fill(0.0);
                return;
            }
        } else {
            let (mut re, mut im) = (vec![0.0f32; n], vec![0.0f32; n]);
            for (r, &v) in re.iter_mut().zip(input) {
                *r = if v.is_finite() { v } else { 0.0 };
            }
            fft(n).run(&mut re, &mut im, false);
            self.x_re[slot..slot + b].copy_from_slice(&re[..b]);
            self.x_im[slot..slot + b].copy_from_slice(&im[..b]);
        }
        // The sum over k of X[t-k] H[k].
        let (mut yr, mut yi) = (vec![0.0f32; n], vec![0.0f32; n]);
        for k in 0..self.parts {
            let x = ((self.head + self.parts - k) % self.parts) * b;
            let h = k * b;
            let (xr, xi, hr, hi) = (&self.x_re[x..x + b], &self.x_im[x..x + b], &self.h_re[h..h + b], &self.h_im[h..h + b]);
            for bin in 0..b {
                yr[bin] += xr[bin] * hr[bin] - xi[bin] * hi[bin];
                yi[bin] += xr[bin] * hi[bin] + xi[bin] * hr[bin];
            }
        }
        // A real signal's spectrum: the upper half mirrors the lower; no Nyquist bin.
        for bin in 1..b {
            yr[n - bin] = yr[bin];
            yi[n - bin] = -yi[bin];
        }
        yi[0] = 0.0;
        fft(n).run(&mut yr, &mut yi, true);
        let scale = 1.0 / n as f32;
        for (o, &v) in output.iter_mut().zip(&yr[b..]) {
            *o = v * scale;
        }
    }
}

/// The DSP's line for the overlay and the log; none until a title connects.
pub fn status() -> Option<String> {
    let s = &STATS;
    let blocks = s.blocks.load(Ordering::Relaxed);
    let connections = s.connections.load(Ordering::Relaxed);
    (connections > 0 || blocks > 0).then(|| {
        format!(
            "Audio DSP: {connections} connected, {} streams, {blocks} blocks ({} silent, not computed), {:.1} ms processing",
            s.streams.load(Ordering::Relaxed),
            s.silent.load(Ordering::Relaxed),
            s.nanos.load(Ordering::Relaxed) as f64 / 1e6
        )
    })
}

#[cfg(test)]
mod tests {
    use std::mem::offset_of;

    use super::*;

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
            c.process(&[0.0; 1024], &mut out);
        }
        assert!(out.iter().all(|&v| v == 0.0));
        assert!(Convolver::new(&[0.0; 100], 1024).is_none(), "not whole windows");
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

    /// Time per 1024-frame block for responses of 2 and 24 seconds; a block lasts 21.3 ms.
    #[test]
    #[ignore = "benchmark"]
    fn convolution_throughput() {
        for seconds in [2, 24] {
            let response: Vec<f32> = (0..seconds * 48_000).map(|i| ((i * 7919 % 1000) as f32 - 500.0) / 5e5).collect();
            let mut c = Convolver::new(&layout(&response, 1024), 1024).unwrap();
            let input: Vec<f32> = (0..1024).map(|i| ((i * 31 % 17) as f32 - 8.0) / 8.0).collect();
            let mut out = vec![0.0f32; 1024];
            let start = Instant::now();
            for _ in 0..50 {
                c.process(&input, &mut out);
            }
            println!("{seconds} s response ({} windows): {:.3} ms a block", c.parts, start.elapsed().as_secs_f64() * 1e3 / 50.0);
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
