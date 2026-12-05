//! The Core's mixer: every stream the title plays, converted to the mix format (48 kHz stereo
//! float), summed with its volume, a period at a time. Streams are written as the title gives
//! them (its sample type, channels and rate) and converted on the way in (channels) and out
//! (rate, read linearly between neighbouring frames).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

/// The mix's rate; its frames are stereo.
pub const RATE: u32 = 48_000;

/// The last 12 bytes of the `KSDATAFORMAT_SUBTYPE_*` GUIDs for PCM and float, after the tag.
const KSDATAFORMAT_TAIL: [u8; 12] = [0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71];

/// How a stream's samples are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sample {
    F32,
    I16,
    /// 24 bits in 3 bytes.
    I24,
    /// 32 bits, or 24 valid bits in a 32-bit container.
    I32,
}

impl Sample {
    pub fn bytes(self) -> usize {
        match self {
            Sample::I16 => 2,
            Sample::I24 => 3,
            Sample::F32 | Sample::I32 => 4,
        }
    }

    pub(crate) fn read(self, b: &[u8]) -> f32 {
        match self {
            Sample::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            Sample::I16 => f32::from(i16::from_le_bytes([b[0], b[1]])) / 32_768.0,
            Sample::I24 => (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0,
            Sample::I32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0,
        }
    }
}

/// A stream's format: rate, channels, which speakers they are (a `WAVEFORMATEXTENSIBLE` mask, 0
/// for the usual layout of that many channels) and sample type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: u16,
    pub mask: u32,
    pub sample: Sample,
}

impl Format {
    /// The mix's own format.
    pub const MIX: Format = Format { rate: RATE, channels: 2, mask: 0x3, sample: Sample::F32 };

    /// A `WAVEFORMATEX` or `WAVEFORMATEXTENSIBLE`, as its bytes: integer PCM of 16, 24 or 32 bits
    /// (24 valid bits in 32 included) or 32-bit float; `None` for anything else.
    pub fn from_wave(b: &[u8]) -> Option<Format> {
        let u16_at = |at: usize| b.get(at..at + 2).map(|v| u16::from_le_bytes([v[0], v[1]]));
        let u32_at = |at: usize| b.get(at..at + 4).map(|v| u32::from_le_bytes([v[0], v[1], v[2], v[3]]));
        let (tag, channels, rate, align, bits) = (u16_at(0)?, u16_at(2)?, u32_at(4)?, u16_at(12)?, u16_at(14)?);
        let (tag, valid, mask) = match tag {
            0xfffe if u16_at(16)? >= 22 => {
                let sub = u32_at(24)?;
                let rest = b.get(28..40)?;
                (rest == KSDATAFORMAT_TAIL).then_some(())?;
                (u16::try_from(sub).ok()?, u16_at(18)?, u32_at(20)?)
            }
            0xfffe => return None,
            tag => (tag, bits, 0),
        };
        let sample = match (tag, bits, valid) {
            (1, 16, 16) => Sample::I16,
            (1, 24, 24) => Sample::I24,
            (1, 32, 24 | 32) => Sample::I32,
            (3, 32, 32) => Sample::F32,
            _ => return None,
        };
        let format = Format { rate, channels, mask, sample };
        (channels > 0 && (1_000..=384_000).contains(&rate) && usize::from(align) == format.frame_bytes()).then_some(format)
    }

    /// The format as a `WAVEFORMATEXTENSIBLE`'s 40 bytes.
    pub fn to_wave(&self) -> [u8; 40] {
        let (sub, bits, valid) = match self.sample {
            Sample::F32 => (3u32, 32u16, 32u16),
            Sample::I16 => (1, 16, 16),
            Sample::I24 => (1, 24, 24),
            Sample::I32 => (1, 32, 32),
        };
        let align = self.frame_bytes() as u16;
        let mut w = [0u8; 40];
        w[0..2].copy_from_slice(&0xfffeu16.to_le_bytes());
        w[2..4].copy_from_slice(&self.channels.to_le_bytes());
        w[4..8].copy_from_slice(&self.rate.to_le_bytes());
        w[8..12].copy_from_slice(&(self.rate * u32::from(align)).to_le_bytes());
        w[12..14].copy_from_slice(&align.to_le_bytes());
        w[14..16].copy_from_slice(&bits.to_le_bytes());
        w[16..18].copy_from_slice(&22u16.to_le_bytes());
        w[18..20].copy_from_slice(&valid.to_le_bytes());
        w[20..24].copy_from_slice(&self.mask.to_le_bytes());
        w[24..28].copy_from_slice(&sub.to_le_bytes());
        w[28..40].copy_from_slice(&KSDATAFORMAT_TAIL);
        w
    }

    pub fn frame_bytes(&self) -> usize {
        usize::from(self.channels) * self.sample.bytes()
    }

    /// Each channel's share of the left and right outputs: front left and right as they are,
    /// the centre and the surrounds at -3 dB, the back centre at -6 dB to both, the LFE left out.
    pub fn to_stereo(&self) -> Vec<[f32; 2]> {
        const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
        let mask = match (self.mask, self.channels) {
            (0, 1) => 0x4,
            (0, 2) => 0x3,
            (0, 4) => 0x33,
            (0, 6) => 0x3f,
            (0, 8) => 0x63f,
            (m, _) => m,
        };
        let mut bits = (0..32).filter(|b| mask & (1 << b) != 0);
        (0..self.channels)
            .map(|_| match bits.next() {
                Some(0) => [1.0, 0.0],
                Some(1) => [0.0, 1.0],
                Some(2) if self.channels == 1 => [1.0, 1.0],
                Some(2) => [H, H],
                Some(4 | 6 | 9) => [H, 0.0],
                Some(5 | 7 | 10) => [0.0, H],
                Some(8) => [0.5, 0.5],
                _ => [0.0, 0.0],
            })
            .collect()
    }
}

/// What the mixer has done, for the overlay and the log.
#[derive(Default)]
pub struct Stats {
    pub streams: AtomicU32,
    pub opened: AtomicU64,
    /// Mix frames rendered while at least one stream played.
    pub frames: AtomicU64,
    /// Periods in which a playing stream ran out of frames: `starved` of them with none queued at
    /// the period's start (the title hadn't written, or had stopped writing), `short` with some,
    /// fewer than the period took.
    pub underruns: AtomicU64,
    pub starved: AtomicU64,
    pub short: AtomicU64,
    /// With `audio.mix_times` on: periods rendered, and the time spent rendering them (the streams
    /// summed and their period callbacks run).
    pub periods: AtomicU64,
    pub nanos: AtomicU64,
}

static MIX_TIMES: AtomicBool = AtomicBool::new(false);

/// Times the mixer's periods and the spatial passes (setting `audio.mix_times`).
pub fn set_mix_times(on: bool) {
    MIX_TIMES.store(on, Ordering::Relaxed);
}

pub fn mix_times() -> bool {
    MIX_TIMES.load(Ordering::Relaxed)
}

/// Why a playing stream ran out in a period.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ran {
    Whole,
    /// Nothing queued when the period started.
    Starved,
    /// Some queued, fewer than the period took.
    Short,
}

#[derive(Default)]
struct State {
    /// Queued frames, already stereo, at the stream's rate.
    queue: VecDeque<[f32; 2]>,
    playing: bool,
    /// Where between the queue's first two frames the next mix frame is read, in 1/2^32.
    phase: u64,
    /// Frames of the stream's rate taken from the queue since it opened or was reset.
    played: u64,
    volume: f32,
    /// Silent, keeping its volume for when it isn't.
    muted: bool,
    /// Each channel's own volume, applied as frames are written, before they fold to stereo.
    gains: Vec<f32>,
}

type Callback = Box<dyn Fn() + Send + Sync>;

/// One stream the title plays.
pub struct Stream {
    format: Format,
    weights: Vec<[f32; 2]>,
    /// The most frames it queues.
    capacity: usize,
    state: Mutex<State>,
    /// Called after each period (the title's buffer event).
    on_period: Mutex<Option<Callback>>,
}

impl Stream {
    pub fn format(&self) -> Format {
        self.format
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Queues as many whole frames of `bytes`, in the stream's format, as there is room for, and
    /// says how many that was.
    pub fn write(&self, bytes: &[u8]) -> usize {
        let _scope = owner_scope(Owner::Audio);
        let mut s = self.state();
        let room = self.capacity.saturating_sub(s.queue.len());
        let size = self.format.frame_bytes();
        let frames = (bytes.len() / size).min(room);
        for frame in bytes.chunks_exact(size).take(frames) {
            let mut out = [0f32; 2];
            for ((sample, w), g) in frame.chunks_exact(self.format.sample.bytes()).zip(&self.weights).zip(&s.gains) {
                let v = self.format.sample.read(sample) * g;
                out[0] += v * w[0];
                out[1] += v * w[1];
            }
            s.queue.push_back(out);
        }
        frames
    }

    /// Queues as many of `frames`, already stereo, as there is room for, and says how many that was.
    /// The first two channel volumes apply to the left and right.
    pub fn write_frames(&self, frames: &[[f32; 2]]) -> usize {
        let _scope = owner_scope(Owner::Audio);
        let mut s = self.state();
        let n = frames.len().min(self.capacity.saturating_sub(s.queue.len()));
        let left = s.gains.first().copied().unwrap_or(1.0);
        let right = s.gains.get(1).copied().unwrap_or(left);
        s.queue.extend(frames[..n].iter().map(|f| [f[0] * left, f[1] * right]));
        n
    }

    /// Queues `frames` frames of silence, as many as there is room for.
    pub fn write_silence(&self, frames: usize) -> usize {
        let _scope = owner_scope(Owner::Audio);
        let mut s = self.state();
        let n = frames.min(self.capacity.saturating_sub(s.queue.len()));
        s.queue.extend(std::iter::repeat_n([0.0; 2], n));
        n
    }

    /// Frames queued and not played yet.
    pub fn queued(&self) -> usize {
        self.state().queue.len()
    }

    /// Frames played since the stream opened or was reset.
    pub fn played(&self) -> u64 {
        self.state().played
    }

    pub fn play(&self, playing: bool) {
        self.state().playing = playing;
    }

    pub fn playing(&self) -> bool {
        self.state().playing
    }

    /// Drops what is queued and starts the count of frames played again.
    pub fn reset(&self) {
        let mut s = self.state();
        s.queue.clear();
        s.phase = 0;
        s.played = 0;
    }

    pub fn set_volume(&self, volume: f32) {
        self.state().volume = volume.clamp(0.0, 1.0);
    }

    pub fn volume(&self) -> f32 {
        self.state().volume
    }

    /// Sets each channel's volume (clamped to 0..=1) from `gains`, one per channel; it applies to
    /// frames written from now on.
    pub fn set_channel_volumes(&self, gains: &[f32]) {
        let mut s = self.state();
        for (g, v) in s.gains.iter_mut().zip(gains) {
            *g = v.clamp(0.0, 1.0);
        }
    }

    pub fn channel_volumes(&self) -> Vec<f32> {
        self.state().gains.clone()
    }

    pub fn set_muted(&self, muted: bool) {
        self.state().muted = muted;
    }

    pub fn muted(&self) -> bool {
        self.state().muted
    }

    pub fn on_period(&self, f: Option<Callback>) {
        *self.on_period.lock().unwrap_or_else(|e| e.into_inner()) = f;
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds `out.len()` mix frames of the stream to `out`, and says whether it ran out first.
    fn mix_into(&self, out: &mut [[f32; 2]]) -> Ran {
        let mut s = self.state();
        let starved = s.queue.is_empty();
        let step = (u64::from(self.format.rate) << 32) / u64::from(RATE);
        let volume = if s.muted { 0.0 } else { s.volume };
        let mut whole = true;
        for o in out.iter_mut() {
            let at = (s.phase >> 32) as usize;
            let frac = (s.phase & 0xffff_ffff) as f32 / 4_294_967_296.0;
            let Some(&a) = s.queue.get(at) else {
                whole = false;
                break;
            };
            let b = if frac == 0.0 { a } else { s.queue.get(at + 1).copied().unwrap_or(a) };
            o[0] += (a[0] + (b[0] - a[0]) * frac) * volume;
            o[1] += (a[1] + (b[1] - a[1]) * frac) * volume;
            s.phase += step;
        }
        let used = ((s.phase >> 32) as usize).min(s.queue.len());
        s.queue.drain(..used);
        s.phase -= (used as u64) << 32;
        s.played += used as u64;
        match (whole, starved) {
            (true, _) => Ran::Whole,
            (false, true) => Ran::Starved,
            (false, false) => Ran::Short,
        }
    }
}

/// The streams being mixed.
#[derive(Default)]
pub struct Mixer {
    streams: Mutex<Vec<Weak<Stream>>>,
    pub stats: Stats,
}

impl Mixer {
    /// A stream of `format` that queues at most `capacity` frames, mixed until it drops.
    pub fn open(&self, format: Format, capacity: usize) -> Arc<Stream> {
        let _scope = owner_scope(Owner::Audio);
        let stream = Arc::new(Stream {
            format,
            weights: format.to_stereo(),
            capacity,
            state: Mutex::new(State { volume: 1.0, gains: vec![1.0; usize::from(format.channels)], ..State::default() }),
            on_period: Mutex::new(None),
        });
        let mut streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        streams.retain(|s| s.strong_count() > 0);
        streams.push(Arc::downgrade(&stream));
        self.stats.streams.store(streams.len() as u32, Ordering::Relaxed);
        self.stats.opened.fetch_add(1, Ordering::Relaxed);
        stream
    }

    /// Whether any stream is open; the count of open streams is brought up to date.
    pub fn has_streams(&self) -> bool {
        let mut s = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        s.retain(|s| s.strong_count() > 0);
        self.stats.streams.store(s.len() as u32, Ordering::Relaxed);
        !s.is_empty()
    }

    /// The next period: every playing stream's frames summed into `out` (cleared first), then each
    /// stream's period callback.
    pub fn render(&self, out: &mut [[f32; 2]]) {
        let start = mix_times().then(Instant::now);
        out.fill([0.0; 2]);
        let streams: Vec<Arc<Stream>> = {
            let mut s = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            s.retain(|s| s.strong_count() > 0);
            self.stats.streams.store(s.len() as u32, Ordering::Relaxed);
            s.iter().filter_map(Weak::upgrade).collect()
        };
        let mut any = false;
        for stream in streams.iter().filter(|s| s.playing()) {
            any = true;
            let cause = match stream.mix_into(out) {
                Ran::Whole => continue,
                Ran::Starved => &self.stats.starved,
                Ran::Short => &self.stats.short,
            };
            cause.fetch_add(1, Ordering::Relaxed);
            self.stats.underruns.fetch_add(1, Ordering::Relaxed);
        }
        if any {
            self.stats.frames.fetch_add(out.len() as u64, Ordering::Relaxed);
        }
        for stream in &streams {
            if let Some(f) = stream.on_period.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                f();
            }
        }
        if let Some(start) = start {
            self.stats.periods.fetch_add(1, Ordering::Relaxed);
            self.stats.nanos.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Held by the tests that turn `audio.mix_times` on and look at what it counts.
    pub(crate) static TIMES: Mutex<()> = Mutex::new(());

    fn f32s(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn a_stream_in_the_mix_format_comes_out_as_it_went_in() {
        let mixer = Mixer::default();
        let s = mixer.open(Format::MIX, 16);
        assert_eq!(s.write(&f32s(&[0.1, -0.1, 0.2, -0.2, 0.3, -0.3])), 3);
        s.play(true);
        let mut out = [[9.0; 2]; 3];
        mixer.render(&mut out);
        assert_eq!(out, [[0.1, -0.1], [0.2, -0.2], [0.3, -0.3]]);
        assert_eq!((s.queued(), s.played()), (0, 3));
        assert_eq!(mixer.stats.underruns.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn streams_sum_with_their_volumes_and_a_stopped_one_keeps_its_frames() {
        let mixer = Mixer::default();
        let a = mixer.open(Format::MIX, 16);
        let b = mixer.open(Format::MIX, 16);
        let c = mixer.open(Format::MIX, 16);
        a.write(&f32s(&[0.5, 0.5]));
        b.write(&f32s(&[0.25, -0.25]));
        c.write(&f32s(&[1.0, 1.0]));
        a.play(true);
        b.play(true);
        b.set_volume(0.5);
        let mut out = [[0.0; 2]; 1];
        mixer.render(&mut out);
        assert_eq!(out, [[0.625, 0.375]]);
        a.write(&f32s(&[0.5, 0.5]));
        a.set_muted(true);
        mixer.render(&mut out);
        assert_eq!((out, a.queued(), a.volume()), ([[0.0; 2]], 0, 1.0), "muted: played silently, its volume kept");
        a.set_muted(false);
        a.set_channel_volumes(&[0.0, 2.0]);
        assert_eq!(a.channel_volumes(), [0.0, 1.0]);
        a.write(&f32s(&[0.5, 0.5]));
        mixer.render(&mut out);
        assert_eq!(out, [[0.0, 0.5]], "the left channel silenced, the right as it was");
        assert_eq!(c.queued(), 1, "not playing: nothing taken");
    }

    #[test]
    fn running_out_is_an_underrun_and_the_rest_is_silence() {
        let mixer = Mixer::default();
        let s = mixer.open(Format::MIX, 16);
        s.write(&f32s(&[0.5, 0.5]));
        s.play(true);
        let mut out = [[0.0; 2]; 4];
        mixer.render(&mut out);
        assert_eq!(out, [[0.5, 0.5], [0.0; 2], [0.0; 2], [0.0; 2]]);
        assert_eq!(mixer.stats.underruns.load(Ordering::Relaxed), 1);
        // Running short, then starting a period with nothing queued: the two causes apart.
        assert_eq!((mixer.stats.short.load(Ordering::Relaxed), mixer.stats.starved.load(Ordering::Relaxed)), (1, 0));
        mixer.render(&mut out);
        assert_eq!((mixer.stats.short.load(Ordering::Relaxed), mixer.stats.starved.load(Ordering::Relaxed)), (1, 1));
        assert_eq!(mixer.stats.underruns.load(Ordering::Relaxed), 2);
    }

    /// Release benchmark of a 10 ms period with 8 streams playing (44.1 kHz stereo, 48 kHz 7.1
    /// float and 48 kHz stereo float), the title's write of each period included, with
    /// `audio.mix_times` off and on:
    /// `cargo test --release -p xsemu-audio mix_throughput -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore = "benchmark"]
    fn mix_throughput() {
        let _times = TIMES.lock().unwrap_or_else(|e| e.into_inner());
        let mixer = Mixer::default();
        let formats = [
            Format { rate: 44_100, channels: 2, mask: 0, sample: Sample::I16 },
            Format { rate: RATE, channels: 8, mask: 0, sample: Sample::F32 },
            Format::MIX,
        ];
        let streams: Vec<(Arc<Stream>, Vec<u8>)> = (0..8)
            .map(|i| {
                let format = formats[i % formats.len()];
                let frames = format.rate as usize / 100 + 1;
                let s = mixer.open(format, 4 * frames);
                s.play(true);
                let bytes = (0..frames * format.frame_bytes()).map(|b| (b * 37 % 251) as u8 & 0x3f).collect();
                (s, bytes)
            })
            .collect();
        let mut out = vec![[0.0f32; 2]; 480];
        let mut time = |on: bool| {
            set_mix_times(on);
            let rounds = 4000;
            let mut best = f64::MAX;
            for _ in 0..5 {
                let started = Instant::now();
                for _ in 0..rounds {
                    for (s, bytes) in &streams {
                        s.write(bytes);
                    }
                    mixer.render(&mut out);
                }
                best = best.min(started.elapsed().as_secs_f64() * 1e6 / rounds as f64);
            }
            best
        };
        let (off, on) = (time(false), time(true));
        set_mix_times(false);
        println!("mixer: 8 streams, 480-frame period: {off:.2} us (times off), {on:.2} us (times on)");
    }

    #[test]
    fn periods_are_timed_only_with_the_setting_on() {
        let _times = TIMES.lock().unwrap_or_else(|e| e.into_inner());
        let mixer = Mixer::default();
        let s = mixer.open(Format::MIX, 16);
        s.play(true);
        let mut out = [[0.0; 2]; 4];
        mixer.render(&mut out);
        assert_eq!(mixer.stats.periods.load(Ordering::Relaxed), 0);
        set_mix_times(true);
        mixer.render(&mut out);
        set_mix_times(false);
        assert_eq!(mixer.stats.periods.load(Ordering::Relaxed), 1);
        assert!(mixer.stats.nanos.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn writes_stop_at_the_capacity() {
        let mixer = Mixer::default();
        let s = mixer.open(Format::MIX, 2);
        assert_eq!(s.write(&f32s(&[0.0; 6])), 2);
        assert_eq!(s.write_silence(5), 0);
        s.reset();
        assert_eq!(s.write_silence(5), 2);
    }

    #[test]
    fn integer_samples_and_surround_fold_to_stereo() {
        let mixer = Mixer::default();
        let mono = mixer.open(Format { rate: RATE, channels: 1, mask: 0, sample: Sample::I16 }, 4);
        mono.write(&16_384i16.to_le_bytes());
        mono.play(true);
        let mut out = [[0.0; 2]; 1];
        mixer.render(&mut out);
        assert_eq!(out, [[0.5, 0.5]], "mono goes to both sides as it is");
        drop(mono);

        let surround = mixer.open(Format { rate: RATE, channels: 6, mask: 0, sample: Sample::I24 }, 4);
        let half = 4_194_304i32.to_le_bytes();
        let frame: Vec<u8> = (0..6).flat_map(|c| if c == 2 || c == 3 { [0u8; 3] } else { [half[0], half[1], half[2]] }).collect();
        surround.write(&frame);
        surround.play(true);
        mixer.render(&mut out);
        let side = 0.5 + 0.5 * std::f32::consts::FRAC_1_SQRT_2;
        assert!((out[0][0] - side).abs() < 1e-6 && (out[0][1] - side).abs() < 1e-6, "{out:?}");
        assert_eq!(mixer.stats.streams.load(Ordering::Relaxed), 1, "the dropped stream left");
        drop(surround);
        assert!(!mixer.has_streams());
        assert_eq!(mixer.stats.streams.load(Ordering::Relaxed), 0, "and the count says so without a period");
    }

    #[test]
    fn another_rate_is_read_between_its_frames() {
        let mixer = Mixer::default();
        let s = mixer.open(Format { rate: 24_000, channels: 2, mask: 0, sample: Sample::F32 }, 16);
        s.write(&f32s(&[0.0, 0.0, 1.0, 1.0, 0.0, 0.0]));
        s.play(true);
        let mut out = [[0.0; 2]; 4];
        mixer.render(&mut out);
        assert_eq!(out.map(|f| f[0]), [0.0, 0.5, 1.0, 0.5]);
        assert_eq!((s.played(), s.queued()), (2, 1));
    }

    #[test]
    fn wave_formats_round_trip_and_odd_ones_are_refused() {
        for f in [
            Format::MIX,
            Format { rate: 44_100, channels: 1, mask: 0x4, sample: Sample::I16 },
            Format { rate: 48_000, channels: 8, mask: 0x63f, sample: Sample::I24 },
        ] {
            assert_eq!(Format::from_wave(&f.to_wave()), Some(f));
        }
        let mut plain = [0u8; 18];
        plain[0..2].copy_from_slice(&1u16.to_le_bytes());
        plain[2..4].copy_from_slice(&2u16.to_le_bytes());
        plain[4..8].copy_from_slice(&48_000u32.to_le_bytes());
        plain[12..14].copy_from_slice(&4u16.to_le_bytes());
        plain[14..16].copy_from_slice(&16u16.to_le_bytes());
        assert_eq!(Format::from_wave(&plain), Some(Format { rate: 48_000, channels: 2, mask: 0, sample: Sample::I16 }));
        plain[12..14].copy_from_slice(&3u16.to_le_bytes());
        assert_eq!(Format::from_wave(&plain), None, "block align that isn't a frame");
        let mut adpcm = Format::MIX.to_wave();
        adpcm[24] = 2;
        assert_eq!(Format::from_wave(&adpcm), None);
        let mut i24in32 = Format { rate: 48_000, channels: 2, mask: 3, sample: Sample::I32 }.to_wave();
        i24in32[18..20].copy_from_slice(&24u16.to_le_bytes());
        assert_eq!(Format::from_wave(&i24in32).map(|f| f.sample), Some(Sample::I32));
    }

    #[test]
    fn each_period_calls_back_every_stream() {
        use std::sync::atomic::AtomicUsize;
        let mixer = Mixer::default();
        let s = mixer.open(Format::MIX, 4);
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        s.on_period(Some(Box::new(move || {
            seen.fetch_add(1, Ordering::Relaxed);
        })));
        let mut out = [[0.0; 2]; 2];
        mixer.render(&mut out);
        mixer.render(&mut out);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }
}
