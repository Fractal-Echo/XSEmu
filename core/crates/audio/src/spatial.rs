//! Spatial sound, the console's `ISpatialAudioClient`, in the Core: a stream of sound objects,
//! each a mono buffer the title fills once per processing pass. Static objects are the channels
//! of a bed (7.1.4 natively, and the bottom and back-centre channels besides); dynamic objects
//! carry a position the title moves, up to the console's 220. At the end of each pass every live
//! object is panned to stereo, the mix's layout, and the pass is queued as one mixer stream at the
//! objects' rate; the title's event is set whenever that stream has room for another pass. An
//! object's life starts at its first buffer and ends with the pass that gives it no buffer, or the
//! one it ends itself in; a dynamic object or static channel is free again once released. The COM
//! surface is `endpoint::spatial` (Windows); this is the model.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use crate::output::mix::{Format, Mixer, Sample, Stream, mix_times};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

/// `AudioObjectType`: one bit per kind of object.
pub const NONE: u32 = 0;
pub const DYNAMIC: u32 = 0x1;
pub const FRONT_LEFT: u32 = 0x2;
pub const FRONT_RIGHT: u32 = 0x4;
pub const FRONT_CENTER: u32 = 0x8;
pub const LOW_FREQUENCY: u32 = 0x10;
pub const SIDE_LEFT: u32 = 0x20;
pub const SIDE_RIGHT: u32 = 0x40;
pub const BACK_LEFT: u32 = 0x80;
pub const BACK_RIGHT: u32 = 0x100;
pub const TOP_FRONT_LEFT: u32 = 0x200;
pub const TOP_FRONT_RIGHT: u32 = 0x400;
pub const TOP_BACK_LEFT: u32 = 0x800;
pub const TOP_BACK_RIGHT: u32 = 0x1000;
pub const BOTTOM_FRONT_LEFT: u32 = 0x2000;
pub const BOTTOM_FRONT_RIGHT: u32 = 0x4000;
pub const BOTTOM_BACK_LEFT: u32 = 0x8000;
pub const BOTTOM_BACK_RIGHT: u32 = 0x10000;
pub const BACK_CENTER: u32 = 0x20000;
/// Every static channel.
pub const STATIC: u32 = 0x3fffe;
/// The channels the console renders as they are: 7.1.4.
pub const NATIVE_STATIC: u32 = 0x1ffe;
/// Dynamic objects at once, as the console reports them for Windows Sonic on Series X|S.
pub const MAX_DYNAMIC: u32 = 220;

pub const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
pub const AUDCLNT_E_UNSUPPORTED_FORMAT: i32 = 0x8889_0008_u32 as i32;
pub const SPTLAUDCLNT_E_OUT_OF_ORDER: i32 = 0x8889_0101_u32 as i32;
pub const SPTLAUDCLNT_E_RESOURCES_INVALIDATED: i32 = 0x8889_0102_u32 as i32;
pub const SPTLAUDCLNT_E_NO_MORE_OBJECTS: i32 = 0x8889_0103_u32 as i32;
pub const SPTLAUDCLNT_E_PROPERTY_NOT_SUPPORTED: i32 = 0x8889_0104_u32 as i32;
pub const SPTLAUDCLNT_E_STREAM_NOT_AVAILABLE: i32 = 0x8889_0107_u32 as i32;
pub const SPTLAUDCLNT_E_STREAM_NOT_STOPPED: i32 = 0x8889_010a_u32 as i32;
pub const SPTLAUDCLNT_E_STATIC_OBJECT_NOT_AVAILABLE: i32 = 0x8889_010b_u32 as i32;
pub const SPTLAUDCLNT_E_OBJECT_ALREADY_ACTIVE: i32 = 0x8889_010c_u32 as i32;

/// The object format the console offers: mono 32-bit float at 48 kHz.
pub const OBJECT_FORMAT: Format = Format { rate: 48_000, channels: 1, mask: 0, sample: Sample::F32 };

/// [`OBJECT_FORMAT`] as a plain `WAVEFORMATEX`'s 18 bytes.
pub fn object_format_wave() -> [u8; 18] {
    let f = OBJECT_FORMAT;
    let align = f.frame_bytes() as u16;
    let mut w = [0u8; 18];
    w[0..2].copy_from_slice(&3u16.to_le_bytes());
    w[2..4].copy_from_slice(&f.channels.to_le_bytes());
    w[4..8].copy_from_slice(&f.rate.to_le_bytes());
    w[8..12].copy_from_slice(&(f.rate * u32::from(align)).to_le_bytes());
    w[12..14].copy_from_slice(&align.to_le_bytes());
    w[14..16].copy_from_slice(&32u16.to_le_bytes());
    w
}

/// Whether objects can be in `format`: one channel, at any rate and in any sample type the mixer
/// reads (the console's own is [`OBJECT_FORMAT`]).
pub fn object_format_supported(format: &Format) -> bool {
    format.channels == 1
}

/// Frames in one pass's buffers at `rate`: 10 ms.
pub fn frames_per_pass(rate: u32) -> u32 {
    (rate / 100).max(1)
}

/// Where a static channel's speaker is, as a unit vector from the listener (x right, y up, z
/// behind); `None` for anything but one static channel. The low-frequency channel has no place
/// of its own and is given the front.
pub fn static_position(kind: u32) -> Option<[f32; 3]> {
    let (azimuth, elevation): (f32, f32) = match kind {
        FRONT_LEFT => (-30.0, 0.0),
        FRONT_RIGHT => (30.0, 0.0),
        FRONT_CENTER | LOW_FREQUENCY => (0.0, 0.0),
        SIDE_LEFT => (-90.0, 0.0),
        SIDE_RIGHT => (90.0, 0.0),
        BACK_LEFT => (-135.0, 0.0),
        BACK_RIGHT => (135.0, 0.0),
        TOP_FRONT_LEFT => (-45.0, 45.0),
        TOP_FRONT_RIGHT => (45.0, 45.0),
        TOP_BACK_LEFT => (-135.0, 45.0),
        TOP_BACK_RIGHT => (135.0, 45.0),
        BOTTOM_FRONT_LEFT => (-45.0, -45.0),
        BOTTOM_FRONT_RIGHT => (45.0, -45.0),
        BOTTOM_BACK_LEFT => (-135.0, -45.0),
        BOTTOM_BACK_RIGHT => (135.0, -45.0),
        BACK_CENTER => (180.0, 0.0),
        _ => return None,
    };
    let (a, e) = (azimuth.to_radians(), elevation.to_radians());
    Some([a.sin() * e.cos(), e.sin(), -a.cos() * e.cos()])
}

const H: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// A static channel's share of the left and right outputs, as the mixer folds a surround stream:
/// front left and right as they are, the centre at -3 dB to both, every other channel at -3 dB to
/// its side, the back centre at -6 dB to both, the low-frequency channel left out.
fn static_gains(kind: u32) -> [f32; 2] {
    match kind {
        FRONT_LEFT => [1.0, 0.0],
        FRONT_RIGHT => [0.0, 1.0],
        FRONT_CENTER => [H, H],
        LOW_FREQUENCY => [0.0, 0.0],
        BACK_CENTER => [0.5, 0.5],
        SIDE_LEFT | BACK_LEFT | TOP_FRONT_LEFT | TOP_BACK_LEFT | BOTTOM_FRONT_LEFT | BOTTOM_BACK_LEFT => [H, 0.0],
        _ => [0.0, H],
    }
}

/// The left and right gains of a sound at `position` (metres from the listener, x right, y up, z
/// behind): constant power by how far to the right it is; one at the listener is in the centre.
pub fn pan([x, y, z]: [f32; 3]) -> [f32; 2] {
    let distance = (x * x + y * y + z * z).sqrt();
    let right = if distance > 1e-6 && distance.is_finite() { (x / distance).clamp(-1.0, 1.0) } else { 0.0 };
    let angle = (right + 1.0) * std::f32::consts::FRAC_PI_4;
    [angle.cos(), angle.sin()]
}

/// What spatial sound has done, for the overlay and the log.
#[derive(Default)]
pub struct Stats {
    pub streams: AtomicU32,
    pub opened: AtomicU64,
    pub statics: AtomicU32,
    pub dynamic: AtomicU32,
    pub peak_dynamic: AtomicU32,
    pub passes: AtomicU64,
    /// Frames of passes queued to the mixer, counted at 48 kHz.
    pub frames: AtomicU64,
    /// Frames of passes that found the stream full (the title ran a pass without its event).
    pub dropped: AtomicU64,
    /// Objects whose life ended because a pass gave them no buffer.
    pub lapsed: AtomicU64,
    /// With `audio.mix_times` on: passes timed, and the time spent panning and queueing them.
    pub timed_passes: AtomicU64,
    pub pass_nanos: AtomicU64,
}

pub static STATS: Stats = Stats {
    streams: AtomicU32::new(0),
    opened: AtomicU64::new(0),
    statics: AtomicU32::new(0),
    dynamic: AtomicU32::new(0),
    peak_dynamic: AtomicU32::new(0),
    passes: AtomicU64::new(0),
    frames: AtomicU64::new(0),
    dropped: AtomicU64::new(0),
    lapsed: AtomicU64::new(0),
    timed_passes: AtomicU64::new(0),
    pass_nanos: AtomicU64::new(0),
};

/// Spatial sound's line for the overlay and the log; `None` until a stream opened.
pub fn status() -> Option<String> {
    let s = &STATS;
    let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
    (get(&s.opened) > 0).then(|| {
        format!(
            "Audio spatial: {} streams, {} static and {} dynamic objects (peak {}), {} passes, {:.1} s queued, {} frames dropped, {} objects lapsed",
            s.streams.load(Ordering::Relaxed),
            s.statics.load(Ordering::Relaxed),
            s.dynamic.load(Ordering::Relaxed),
            s.peak_dynamic.load(Ordering::Relaxed),
            get(&s.passes),
            get(&s.frames) as f64 / f64::from(OBJECT_FORMAT.rate),
            get(&s.dropped),
            get(&s.lapsed)
        ) + &match get(&s.timed_passes) {
            0 => String::new(),
            timed => {
                let ms = get(&s.pass_nanos) as f64 / 1e6;
                format!(", {timed} passes in {ms:.1} ms ({:.1} us a pass)", ms * 1e3 / timed as f64)
            }
        }
    })
}

/// What a title asks of a stream when it activates it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Params {
    pub format: Format,
    pub statics: u32,
    pub min_dynamic: u32,
    pub max_dynamic: u32,
}

/// The title's event, set when the stream has room for another pass.
pub type Signal = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Pass {
    updating: bool,
    started: bool,
    /// Static channels with an object.
    statics: u32,
    dynamic: u32,
    objects: Vec<Arc<Object>>,
    /// Objects released during this pass after they were given their buffer: mixed at its end.
    leaving: Vec<Arc<Object>>,
    /// The pass's stereo frames, kept between passes.
    mix: Vec<[f32; 2]>,
}

/// A spatial stream: its objects, its passes and the mixer stream they play through.
pub struct SpatialStream {
    format: Format,
    frames: u32,
    statics: u32,
    max_dynamic: u32,
    out: Arc<Stream>,
    pass: Mutex<Pass>,
    event: Mutex<Option<Signal>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Life {
    /// Activated, and given no buffer yet.
    Waiting,
    Live,
    Ended,
}

struct ObjectState {
    life: Life,
    buffer: Buffer,
    /// Given its buffer in this pass.
    filled: bool,
    /// The frames of this pass's buffer that are its last.
    end: Option<u32>,
    position: [f32; 3],
    volume: f32,
    /// The gains the last pass ended at, which this one ramps from.
    gains: Option<[f32; 2]>,
}

/// Sixteen bytes on a sixteen-byte boundary, which a buffer is made of.
#[derive(Clone, Copy)]
#[repr(C, align(16))]
struct Block([u8; 16]);

/// An object's buffer: `len` bytes, aligned for the title's vector stores.
struct Buffer {
    blocks: Vec<Block>,
    len: usize,
}

impl Buffer {
    fn new(len: usize) -> Buffer {
        Buffer { blocks: vec![Block([0; 16]); len.div_ceil(16)], len }
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the blocks hold at least `len` initialized bytes.
        unsafe { std::slice::from_raw_parts(self.blocks.as_ptr().cast(), self.len) }
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.blocks.as_mut_ptr().cast()
    }

    fn clear(&mut self) {
        self.blocks.fill(Block([0; 16]));
    }
}

/// One sound object of a stream.
pub struct Object {
    kind: u32,
    state: Mutex<ObjectState>,
}

impl Object {
    pub fn kind(&self) -> u32 {
        self.kind
    }

    /// Whether it can still play: activated, and its life not over.
    pub fn is_active(&self) -> bool {
        self.state().life != Life::Ended
    }

    fn state(&self) -> MutexGuard<'_, ObjectState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl SpatialStream {
    /// A stream for `params`, playing through a stream of `mixer`.
    pub fn open(mixer: &Mixer, params: Params) -> Result<Arc<SpatialStream>, i32> {
        if !object_format_supported(&params.format) {
            return Err(AUDCLNT_E_UNSUPPORTED_FORMAT);
        }
        if params.min_dynamic > params.max_dynamic {
            return Err(E_INVALIDARG);
        }
        if params.min_dynamic > MAX_DYNAMIC {
            return Err(SPTLAUDCLNT_E_NO_MORE_OBJECTS);
        }
        let _scope = owner_scope(Owner::Audio);
        let frames = frames_per_pass(params.format.rate);
        let out = mixer.open(Format { rate: params.format.rate, channels: 2, mask: 0x3, sample: Sample::F32 }, 4 * frames as usize);
        let stream = Arc::new(SpatialStream {
            format: params.format,
            frames,
            statics: params.statics & STATIC,
            max_dynamic: params.max_dynamic.min(MAX_DYNAMIC),
            out,
            pass: Mutex::new(Pass::default()),
            event: Mutex::new(None),
        });
        let weak = Arc::downgrade(&stream);
        stream.out.on_period(Some(Box::new(move || {
            if let Some(s) = weak.upgrade() {
                s.signal_if_room();
            }
        })));
        STATS.streams.fetch_add(1, Ordering::Relaxed);
        STATS.opened.fetch_add(1, Ordering::Relaxed);
        Ok(stream)
    }

    pub fn format(&self) -> Format {
        self.format
    }

    /// Frames in each pass's buffers.
    pub fn frames(&self) -> u32 {
        self.frames
    }

    /// The mixer stream the passes play through.
    pub fn out(&self) -> &Arc<Stream> {
        &self.out
    }

    pub fn set_event(&self, signal: Option<Signal>) {
        *self.event.lock().unwrap_or_else(|e| e.into_inner()) = signal;
    }

    pub fn available_dynamic(&self) -> u32 {
        self.max_dynamic - self.pass().dynamic
    }

    fn pass(&self) -> MutexGuard<'_, Pass> {
        self.pass.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Called on the mixer's thread after each period, so it takes no lock the title holds through
    /// a pass: the mixer stream plays exactly while the stream is started.
    fn signal_if_room(&self) {
        if !(self.out.playing() && self.out.queued() < 2 * self.frames as usize) {
            return;
        }
        let signal = self.event.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(signal) = signal {
            signal();
        }
    }

    /// A new object of `kind`: dynamic, one of the stream's static channels not taken, or
    /// `NONE` (not spatialized: played in the centre).
    pub fn activate(&self, kind: u32) -> Result<Arc<Object>, i32> {
        let mut pass = self.pass();
        match kind {
            DYNAMIC if pass.dynamic >= self.max_dynamic => return Err(SPTLAUDCLNT_E_NO_MORE_OBJECTS),
            DYNAMIC => {
                pass.dynamic += 1;
                let now = STATS.dynamic.fetch_add(1, Ordering::Relaxed) + 1;
                STATS.peak_dynamic.fetch_max(now, Ordering::Relaxed);
            }
            NONE => {}
            k if k & STATIC != k || !k.is_power_of_two() => return Err(E_INVALIDARG),
            k if self.statics & k == 0 => return Err(SPTLAUDCLNT_E_STATIC_OBJECT_NOT_AVAILABLE),
            k if pass.statics & k != 0 => return Err(SPTLAUDCLNT_E_OBJECT_ALREADY_ACTIVE),
            k => {
                pass.statics |= k;
                STATS.statics.fetch_add(1, Ordering::Relaxed);
            }
        }
        let _scope = owner_scope(Owner::Audio);
        let object = Arc::new(Object {
            kind,
            state: Mutex::new(ObjectState {
                life: Life::Waiting,
                buffer: Buffer::new(self.frames as usize * self.format.frame_bytes()),
                filled: false,
                end: None,
                position: [0.0; 3],
                volume: 1.0,
                gains: None,
            }),
        });
        pass.objects.push(object.clone());
        Ok(object)
    }

    /// The title let go of `object`: its dynamic place or static channel is free again. A buffer
    /// it was given in the pass under way still plays, as its last.
    pub fn release(&self, object: &Arc<Object>) {
        let mut pass = self.pass();
        let Some(at) = pass.objects.iter().position(|o| Arc::ptr_eq(o, object)) else { return };
        let object = pass.objects.swap_remove(at);
        if pass.updating {
            let mut o = object.state();
            if o.life == Life::Live && o.filled {
                o.end.get_or_insert(self.frames);
                drop(o);
                pass.leaving.push(object.clone());
            }
        }
        match object.kind {
            DYNAMIC => {
                pass.dynamic -= 1;
                STATS.dynamic.fetch_sub(1, Ordering::Relaxed);
            }
            NONE => {}
            k => {
                pass.statics &= !k;
                STATS.statics.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }

    pub fn start(&self) -> Result<(), i32> {
        {
            let mut pass = self.pass();
            if pass.started {
                return Err(SPTLAUDCLNT_E_STREAM_NOT_STOPPED);
            }
            pass.started = true;
            self.out.play(true);
        }
        self.signal_if_room();
        Ok(())
    }

    /// Stops the stream; false when it wasn't playing.
    pub fn stop(&self) -> bool {
        let mut pass = self.pass();
        self.out.play(false);
        std::mem::replace(&mut pass.started, false)
    }

    /// Drops what is queued, starts the clock again and ends every object's life.
    pub fn reset(&self) -> Result<(), i32> {
        let mut pass = self.pass();
        if pass.started {
            return Err(SPTLAUDCLNT_E_STREAM_NOT_STOPPED);
        }
        self.out.reset();
        pass.leaving.clear();
        for object in &pass.objects {
            object.state().life = Life::Ended;
        }
        Ok(())
    }

    /// Starts a pass: the dynamic objects that can still be activated, and the frames of each
    /// buffer.
    pub fn begin(&self) -> Result<(u32, u32), i32> {
        let mut pass = self.pass();
        if pass.updating {
            return Err(SPTLAUDCLNT_E_OUT_OF_ORDER);
        }
        pass.updating = true;
        for object in &pass.objects {
            let mut o = object.state();
            o.filled = false;
            o.end = None;
        }
        Ok((self.max_dynamic - pass.dynamic, self.frames))
    }

    /// `object`'s buffer for this pass, cleared, and its length in bytes. The title writes it
    /// until [`end`](Self::end).
    pub fn buffer(&self, object: &Object) -> Result<(*mut u8, u32), i32> {
        let _pass = self.in_pass(object)?;
        let mut o = object.state();
        o.life = Life::Live;
        o.filled = true;
        o.buffer.clear();
        Ok((o.buffer.as_mut_ptr(), o.buffer.len as u32))
    }

    /// Ends `object`'s life with this pass, after its first `frames` frames.
    pub fn end_of_stream(&self, object: &Object, frames: u32) -> Result<(), i32> {
        let _pass = self.in_pass(object)?;
        if frames > self.frames {
            return Err(E_INVALIDARG);
        }
        object.state().end = Some(frames);
        Ok(())
    }

    /// Moves a dynamic object.
    pub fn set_position(&self, object: &Object, position: [f32; 3]) -> Result<(), i32> {
        let _pass = self.in_pass(object)?;
        if object.kind != DYNAMIC {
            return Err(SPTLAUDCLNT_E_PROPERTY_NOT_SUPPORTED);
        }
        if position.iter().any(|v| !v.is_finite()) {
            return Err(E_INVALIDARG);
        }
        object.state().position = position;
        Ok(())
    }

    /// Sets an object's linear gain.
    pub fn set_volume(&self, object: &Object, volume: f32) -> Result<(), i32> {
        let _pass = self.in_pass(object)?;
        if !(volume.is_finite() && volume >= 0.0) {
            return Err(E_INVALIDARG);
        }
        object.state().volume = volume;
        Ok(())
    }

    /// Checks that `object` can be changed now: in a pass, with its life not over.
    pub fn touch(&self, object: &Object) -> Result<(), i32> {
        self.in_pass(object).map(drop)
    }

    fn in_pass(&self, object: &Object) -> Result<MutexGuard<'_, Pass>, i32> {
        let pass = self.pass();
        if !pass.updating {
            return Err(SPTLAUDCLNT_E_OUT_OF_ORDER);
        }
        if object.state().life == Life::Ended {
            return Err(SPTLAUDCLNT_E_RESOURCES_INVALIDATED);
        }
        Ok(pass)
    }

    /// Ends the pass: every object given a buffer is panned into it, ramping from where the last
    /// pass left its gains, and the pass is queued to the mixer. An object that had its life and
    /// was given no buffer ends here.
    pub fn end(&self) -> Result<(), i32> {
        {
            let mut guard = self.pass();
            let pass = &mut *guard;
            if !pass.updating {
                return Err(SPTLAUDCLNT_E_OUT_OF_ORDER);
            }
            pass.updating = false;
            let started = mix_times().then(Instant::now);
            let frames = self.frames as usize;
            let sample = self.format.sample;
            let step = sample.bytes();
            let _scope = owner_scope(Owner::Audio);
            pass.mix.clear();
            pass.mix.resize(frames, [0.0; 2]);
            let leaving = std::mem::take(&mut pass.leaving);
            for object in pass.objects.iter().chain(&leaving) {
                let mut o = object.state();
                match (o.life, o.filled) {
                    (Life::Ended, _) => continue,
                    (Life::Waiting, _) => {
                        if o.end.is_some() {
                            o.life = Life::Ended;
                        }
                        continue;
                    }
                    (Life::Live, false) => {
                        o.life = Life::Ended;
                        STATS.lapsed.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    (Life::Live, true) => {}
                }
                let n = o.end.map_or(frames, |e| e as usize);
                let direction = match object.kind {
                    DYNAMIC => pan(o.position),
                    NONE => [H, H],
                    k => static_gains(k),
                };
                let target = [direction[0] * o.volume, direction[1] * o.volume];
                let from = o.gains.unwrap_or(target);
                for (i, (out, s)) in pass.mix.iter_mut().zip(o.buffer.bytes().chunks_exact(step)).take(n).enumerate() {
                    let t = (i + 1) as f32 / n as f32;
                    let v = sample.read(s);
                    out[0] += v * (from[0] + (target[0] - from[0]) * t);
                    out[1] += v * (from[1] + (target[1] - from[1]) * t);
                }
                o.gains = Some(target);
                if o.end.is_some() {
                    o.life = Life::Ended;
                }
            }
            let queued = self.out.write_frames(&pass.mix);
            STATS.passes.fetch_add(1, Ordering::Relaxed);
            STATS.frames.fetch_add(queued as u64 * u64::from(OBJECT_FORMAT.rate) / u64::from(self.format.rate), Ordering::Relaxed);
            STATS.dropped.fetch_add((frames - queued) as u64, Ordering::Relaxed);
            if let Some(started) = started {
                STATS.timed_passes.fetch_add(1, Ordering::Relaxed);
                STATS.pass_nanos.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
        }
        self.signal_if_room();
        Ok(())
    }
}

impl Drop for SpatialStream {
    fn drop(&mut self) {
        let pass = self.pass();
        STATS.statics.fetch_sub(pass.statics.count_ones(), Ordering::Relaxed);
        STATS.dynamic.fetch_sub(pass.dynamic, Ordering::Relaxed);
        STATS.streams.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn params(statics: u32, max_dynamic: u32) -> Params {
        Params { format: OBJECT_FORMAT, statics, min_dynamic: 0, max_dynamic }
    }

    /// Fills `object`'s buffer for this pass with `value`.
    fn fill(stream: &SpatialStream, object: &Object, value: f32) {
        let (p, len) = stream.buffer(object).unwrap();
        assert_eq!(p as usize % 16, 0, "aligned for vector stores");
        // SAFETY: the buffer the stream just gave, `len` bytes, written during the pass.
        let samples = unsafe { std::slice::from_raw_parts_mut(p.cast::<f32>(), len as usize / 4) };
        samples.fill(value);
    }

    fn render(mixer: &Mixer, frames: usize) -> Vec<[f32; 2]> {
        let mut out = vec![[0.0; 2]; frames];
        mixer.render(&mut out);
        out
    }

    fn close(a: [f32; 2], b: [f32; 2]) -> bool {
        (a[0] - b[0]).abs() < 1e-5 && (a[1] - b[1]).abs() < 1e-5
    }

    #[test]
    fn every_static_channel_has_a_place_and_nothing_else_does() {
        for bit in 1..18 {
            let p = static_position(1 << bit).unwrap_or_else(|| panic!("channel {bit}"));
            let length = p.iter().map(|v| v * v).sum::<f32>().sqrt();
            assert!((length - 1.0).abs() < 1e-5, "a unit vector: {p:?}");
        }
        for kind in [NONE, DYNAMIC, FRONT_LEFT | FRONT_RIGHT, 1 << 18] {
            assert_eq!(static_position(kind), None, "{kind:#x}");
        }
        let [x, _, z] = static_position(FRONT_LEFT).unwrap();
        assert!(x < 0.0 && z < 0.0, "front left is left and in front");
        assert!(static_position(TOP_BACK_RIGHT).unwrap()[1] > 0.5, "above");
        assert_eq!(NATIVE_STATIC & !STATIC, 0);
    }

    #[test]
    fn panning_keeps_the_power_and_follows_the_side() {
        assert!(close(pan([0.0, 0.0, -2.0]), [H, H]), "in front");
        assert!(close(pan([0.0; 3]), [H, H]), "at the listener");
        assert!(close(pan([5.0, 0.0, 0.0]), [0.0, 1.0]), "right");
        assert!(close(pan([-0.1, 0.0, 0.0]), [1.0, 0.0]), "left, near");
        let behind_left = pan([-1.0, 0.0, 1.0]);
        assert!(behind_left[0] > behind_left[1]);
        for p in [[0.3, 0.2, -0.7], [-4.0, 1.0, 2.0], [f32::INFINITY, 0.0, 0.0]] {
            let [l, r] = pan(p);
            assert!((l * l + r * r - 1.0).abs() < 1e-5, "{p:?}");
        }
    }

    #[test]
    fn the_object_format_is_mono_float_at_48_khz() {
        assert_eq!(Format::from_wave(&object_format_wave()), Some(OBJECT_FORMAT));
        assert!(object_format_supported(&OBJECT_FORMAT));
        assert!(!object_format_supported(&Format::MIX));
        assert_eq!(frames_per_pass(48_000), 480);
    }

    #[test]
    fn a_stream_is_refused_what_it_cant_have() {
        let mixer = Mixer::default();
        let stereo = Params { format: Format::MIX, ..params(0, 0) };
        assert_eq!(SpatialStream::open(&mixer, stereo).err(), Some(AUDCLNT_E_UNSUPPORTED_FORMAT));
        let too_many = Params { min_dynamic: MAX_DYNAMIC + 1, max_dynamic: MAX_DYNAMIC + 1, ..params(0, 0) };
        assert_eq!(SpatialStream::open(&mixer, too_many).err(), Some(SPTLAUDCLNT_E_NO_MORE_OBJECTS));
        let backwards = Params { min_dynamic: 2, max_dynamic: 1, ..params(0, 0) };
        assert_eq!(SpatialStream::open(&mixer, backwards).err(), Some(E_INVALIDARG));
        let s = SpatialStream::open(&mixer, params(DYNAMIC | FRONT_LEFT, 1000)).unwrap();
        assert_eq!(s.available_dynamic(), MAX_DYNAMIC, "capped at the console's count");
        assert_eq!(s.activate(FRONT_LEFT).err(), None);
        assert_eq!(s.activate(DYNAMIC).err(), None);
    }

    #[test]
    fn objects_take_and_give_back_their_places() {
        let mixer = Mixer::default();
        let s = SpatialStream::open(&mixer, params(FRONT_LEFT | FRONT_RIGHT, 2)).unwrap();
        assert_eq!(s.activate(FRONT_CENTER).err(), Some(SPTLAUDCLNT_E_STATIC_OBJECT_NOT_AVAILABLE));
        assert_eq!(s.activate(FRONT_LEFT | FRONT_RIGHT).err(), Some(E_INVALIDARG));
        assert_eq!(s.activate(1 << 20).err(), Some(E_INVALIDARG));
        let left = s.activate(FRONT_LEFT).unwrap();
        assert_eq!(s.activate(FRONT_LEFT).err(), Some(SPTLAUDCLNT_E_OBJECT_ALREADY_ACTIVE));
        s.release(&left);
        let left = s.activate(FRONT_LEFT).unwrap();
        assert_eq!(left.kind(), FRONT_LEFT);
        let a = s.activate(DYNAMIC).unwrap();
        let _b = s.activate(DYNAMIC).unwrap();
        assert_eq!(s.available_dynamic(), 0);
        assert_eq!(s.activate(DYNAMIC).err(), Some(SPTLAUDCLNT_E_NO_MORE_OBJECTS));
        s.release(&a);
        assert_eq!(s.available_dynamic(), 1);
        assert!(s.activate(NONE).is_ok() && s.activate(NONE).is_ok(), "unspatialized objects take no place");
    }

    #[test]
    fn passes_keep_their_order() {
        let mixer = Mixer::default();
        let s = SpatialStream::open(&mixer, params(FRONT_LEFT, 4)).unwrap();
        let o = s.activate(DYNAMIC).unwrap();
        assert_eq!(s.buffer(&o).err(), Some(SPTLAUDCLNT_E_OUT_OF_ORDER));
        assert_eq!(s.set_position(&o, [1.0, 0.0, 0.0]), Err(SPTLAUDCLNT_E_OUT_OF_ORDER));
        assert_eq!(s.end(), Err(SPTLAUDCLNT_E_OUT_OF_ORDER));
        assert_eq!(s.begin(), Ok((3, 480)));
        assert_eq!(s.begin(), Err(SPTLAUDCLNT_E_OUT_OF_ORDER));
        let (_, len) = s.buffer(&o).unwrap();
        assert_eq!(len, 480 * 4);
        assert_eq!(s.set_position(&o, [f32::NAN, 0.0, 0.0]), Err(E_INVALIDARG));
        assert_eq!(s.set_volume(&o, -1.0), Err(E_INVALIDARG));
        assert_eq!(s.end_of_stream(&o, 481), Err(E_INVALIDARG));
        let bed = s.activate(FRONT_LEFT).unwrap();
        assert_eq!(s.set_position(&bed, [1.0, 0.0, 0.0]), Err(SPTLAUDCLNT_E_PROPERTY_NOT_SUPPORTED));
        assert_eq!(s.set_volume(&bed, 0.5), Ok(()));
        assert_eq!(s.end(), Ok(()));
        assert_eq!(s.end(), Err(SPTLAUDCLNT_E_OUT_OF_ORDER));
    }

    #[test]
    fn objects_are_panned_into_the_mix() {
        let mixer = Mixer::default();
        let s = SpatialStream::open(&mixer, params(FRONT_LEFT | FRONT_CENTER | LOW_FREQUENCY, 4)).unwrap();
        let left = s.activate(FRONT_LEFT).unwrap();
        let centre = s.activate(FRONT_CENTER).unwrap();
        let bass = s.activate(LOW_FREQUENCY).unwrap();
        let right = s.activate(DYNAMIC).unwrap();
        s.begin().unwrap();
        fill(&s, &left, 0.5);
        fill(&s, &centre, 0.0);
        fill(&s, &bass, 1.0);
        fill(&s, &right, 0.25);
        s.set_position(&right, [3.0, 0.0, 0.0]).unwrap();
        s.set_volume(&right, 0.5).unwrap();
        s.end().unwrap();
        s.start().unwrap();
        assert_eq!(s.out().queued(), 480);
        let out = render(&mixer, 480);
        assert!(out.iter().all(|f| close(*f, [0.5, 0.125])), "{:?}", out[0]);
        assert_eq!(s.out().played(), 480);
    }

    /// The mixer's period callback asks for the next pass without the pass's lock, which the
    /// title holds while it pans a pass: a render never waits on the title.
    #[test]
    fn the_mixer_never_waits_on_a_pass() {
        let mixer = Arc::new(Mixer::default());
        let s = SpatialStream::open(&mixer, params(FRONT_LEFT, 1)).unwrap();
        let signals = Arc::new(AtomicUsize::new(0));
        let counted = signals.clone();
        s.set_event(Some(Arc::new(move || {
            counted.fetch_add(1, Ordering::Relaxed);
        })));
        s.start().unwrap();
        let held = s.pass();
        let (done, rendered) = std::sync::mpsc::channel();
        let renderer = mixer.clone();
        xsemu_telemetry::thread::spawn("spatial test render", xsemu_telemetry::thread::Role::Other, move || {
            render(&renderer, 480);
            let _ = done.send(());
        })
        .unwrap();
        assert!(rendered.recv_timeout(std::time::Duration::from_secs(5)).is_ok(), "the render waited on the pass");
        drop(held);
        assert!(signals.load(Ordering::Relaxed) >= 2, "signalled at the start and after the period");
    }

    /// Release benchmark of a 10 ms pass of a 7.1.4 bed and 64 dynamic objects, panned and
    /// queued:
    /// `cargo test --release -p xsemu-audio spatial_pass_throughput -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore = "benchmark"]
    fn spatial_pass_throughput() {
        let mixer = Mixer::default();
        let s = SpatialStream::open(&mixer, params(STATIC, 64)).unwrap();
        let bed: Vec<Arc<Object>> = (0..18).filter(|b| STATIC & (1 << b) != 0).map(|b| s.activate(1 << b).unwrap()).collect();
        let objects: Vec<Arc<Object>> = (0..64).map(|_| s.activate(DYNAMIC).unwrap()).collect();
        let rounds = 2000;
        let mut best = f64::MAX;
        for _ in 0..5 {
            let started = std::time::Instant::now();
            for round in 0..rounds {
                s.begin().unwrap();
                for (i, o) in bed.iter().chain(&objects).enumerate() {
                    fill(&s, o, 0.01 * (i % 7) as f32);
                }
                for (i, o) in objects.iter().enumerate() {
                    s.set_position(o, [((round + i) % 9) as f32 - 4.0, 0.0, 1.0]).unwrap();
                }
                s.end().unwrap();
                s.out().reset();
            }
            best = best.min(started.elapsed().as_secs_f64() * 1e6 / rounds as f64);
        }
        println!("spatial: {} static + 64 dynamic objects: {best:.1} us a pass", bed.len());
    }

    #[test]
    fn passes_are_timed_only_with_the_setting_on() {
        let _times = crate::output::mix::tests::TIMES.lock().unwrap_or_else(|e| e.into_inner());
        let mixer = Mixer::default();
        let s = SpatialStream::open(&mixer, params(FRONT_LEFT, 1)).unwrap();
        let o = s.activate(FRONT_LEFT).unwrap();
        let pass = || {
            s.begin().unwrap();
            fill(&s, &o, 0.5);
            s.end().unwrap();
        };
        let timed = STATS.timed_passes.load(Ordering::Relaxed);
        pass();
        assert_eq!(STATS.timed_passes.load(Ordering::Relaxed), timed);
        crate::output::mix::set_mix_times(true);
        pass();
        crate::output::mix::set_mix_times(false);
        // Other tests' passes may land while it is on.
        assert!(STATS.timed_passes.load(Ordering::Relaxed) > timed);
    }

    #[test]
    fn a_moving_object_ramps_to_where_it_is_now() {
        let mixer = Mixer::default();
        let s = SpatialStream::open(&mixer, params(0, 1)).unwrap();
        let o = s.activate(DYNAMIC).unwrap();
        for position in [[-1.0, 0.0, 0.0], [1.0, 0.0, 0.0]] {
            s.begin().unwrap();
            fill(&s, &o, 1.0);
            s.set_position(&o, position).unwrap();
            s.end().unwrap();
        }
        s.start().unwrap();
        let out = render(&mixer, 960);
        assert!(close(out[479], [1.0, 0.0]), "the first pass sits on the left");
        assert!(out[480][0] > 0.99 && out[480][1] < 0.01, "the second starts there");
        assert!(close(out[959], [0.0, 1.0]), "and ends on the right");
        assert!((out[719][0] - 0.5).abs() < 0.01 && (out[719][1] - 0.5).abs() < 0.01, "through the middle: {:?}", out[719]);
    }

    #[test]
    fn a_life_ends_with_no_buffer_or_its_own_end() {
        let mixer = Mixer::default();
        let s = SpatialStream::open(&mixer, params(0, 2)).unwrap();
        let quiet = s.activate(DYNAMIC).unwrap();
        let ending = s.activate(DYNAMIC).unwrap();
        s.begin().unwrap();
        s.end().unwrap();
        assert!(quiet.is_active(), "its life starts with its first buffer");
        s.begin().unwrap();
        fill(&s, &quiet, 0.5);
        fill(&s, &ending, 1.0);
        s.end_of_stream(&ending, 100).unwrap();
        s.end().unwrap();
        assert!(quiet.is_active());
        assert!(!ending.is_active(), "ended itself");
        s.begin().unwrap();
        assert_eq!(s.buffer(&ending).err(), Some(SPTLAUDCLNT_E_RESOURCES_INVALIDATED));
        s.end().unwrap();
        assert!(!quiet.is_active(), "a pass without its buffer ended it");
        assert_eq!(s.available_dynamic(), 0, "places come back on release");
        s.release(&quiet);
        s.release(&ending);
        assert_eq!(s.available_dynamic(), 2);
        s.start().unwrap();
        let out = render(&mixer, 1440);
        let centre = pan([0.0; 3]);
        assert!(out[..480].iter().all(|f| *f == [0.0; 2]), "the first pass was silent");
        assert!(close(out[480], [centre[0] * 1.5, centre[1] * 1.5]));
        assert!(close(out[580], [centre[0] * 0.5, centre[1] * 0.5]), "the ended one's last frame was its 100th");
        assert!(out[960..].iter().all(|f| *f == [0.0; 2]));
    }

    #[test]
    fn an_object_released_in_a_pass_plays_its_last_buffer() {
        let mixer = Mixer::default();
        let s = SpatialStream::open(&mixer, params(FRONT_LEFT, 1)).unwrap();
        let left = s.activate(FRONT_LEFT).unwrap();
        let short = s.activate(DYNAMIC).unwrap();
        s.begin().unwrap();
        fill(&s, &left, 0.5);
        fill(&s, &short, 1.0);
        s.end_of_stream(&short, 10).unwrap();
        s.release(&left);
        s.release(&short);
        assert_eq!(s.available_dynamic(), 1, "the place is free at once");
        assert!(s.activate(FRONT_LEFT).is_ok(), "and so is the channel");
        s.end().unwrap();
        assert!(!left.is_active() && !short.is_active());
        s.start().unwrap();
        let out = render(&mixer, 480);
        let centre = pan([0.0; 3]);
        assert!(close(out[9], [0.5 + centre[0], centre[1]]), "{:?}", out[9]);
        assert!(close(out[479], [0.5, 0.0]), "the whole buffer of the one released without an end");
        s.begin().unwrap();
        s.end().unwrap();
        assert_eq!(s.out().queued(), 480, "and nothing of them in the next pass");
        assert!(render(&mixer, 480).iter().all(|f| *f == [0.0; 2]));
    }

    #[test]
    fn the_event_is_set_while_there_is_room_for_a_pass() {
        let mixer = Mixer::default();
        let s = SpatialStream::open(&mixer, params(FRONT_LEFT, 0)).unwrap();
        let signals = Arc::new(AtomicUsize::new(0));
        let count = signals.clone();
        s.set_event(Some(Arc::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        })));
        let pass = || {
            s.begin().unwrap();
            s.end().unwrap();
        };
        pass();
        assert_eq!(signals.load(Ordering::Relaxed), 0, "not before it starts");
        s.start().unwrap();
        assert_eq!(signals.load(Ordering::Relaxed), 1, "room for a second pass");
        assert_eq!(s.start(), Err(SPTLAUDCLNT_E_STREAM_NOT_STOPPED));
        pass();
        assert_eq!(signals.load(Ordering::Relaxed), 1, "two passes queued is enough");
        render(&mixer, 480);
        assert_eq!(signals.load(Ordering::Relaxed), 2, "the mixer took one");
        pass();
        pass();
        pass();
        assert_eq!(s.out().queued(), 4 * 480, "full");
        let dropped = STATS.dropped.load(Ordering::Relaxed);
        pass();
        assert!(STATS.dropped.load(Ordering::Relaxed) >= dropped + 480, "a pass with no room is dropped");
        assert_eq!(s.reset(), Err(SPTLAUDCLNT_E_STREAM_NOT_STOPPED));
        assert!(s.stop());
        assert!(!s.stop());
        render(&mixer, 480);
        assert_eq!(s.out().queued(), 4 * 480, "a stopped stream keeps its frames");
        let before = signals.load(Ordering::Relaxed);
        s.reset().unwrap();
        assert_eq!((s.out().queued(), s.out().played()), (0, 0));
        render(&mixer, 480);
        assert_eq!(signals.load(Ordering::Relaxed), before, "nor is it told to fill");
    }

    #[test]
    fn a_reset_ends_every_life() {
        let mixer = Mixer::default();
        let s = SpatialStream::open(&mixer, params(FRONT_LEFT, 1)).unwrap();
        let o = s.activate(FRONT_LEFT).unwrap();
        s.begin().unwrap();
        fill(&s, &o, 1.0);
        s.end().unwrap();
        s.reset().unwrap();
        assert!(!o.is_active());
        s.begin().unwrap();
        assert_eq!(s.touch(&o), Err(SPTLAUDCLNT_E_RESOURCES_INVALIDATED));
        s.end().unwrap();
        s.release(&o);
        let o = s.activate(FRONT_LEFT).unwrap();
        assert!(o.is_active(), "the channel is free again");
        s.begin().unwrap();
        fill(&s, &o, 1.0);
        s.release(&o);
        s.reset().unwrap();
        s.end().unwrap();
        s.start().unwrap();
        assert!(render(&mixer, 480).iter().all(|f| *f == [0.0; 2]), "nor does one released in the pass play after it");
    }
}
