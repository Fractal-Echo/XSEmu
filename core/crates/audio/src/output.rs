//! The Core's audio output (`audio.output`): the mixer ([`mix`]) on its thread `audio.mix`,
//! which renders a period whenever the output wants one. `wasapi` plays the mix on the PC's
//! default output device in shared mode, at 48 kHz stereo float (Windows converts it to the
//! device's format); `null` makes the mix at the same pace and drops it, so a title runs with no
//! device and no sound. The output is opened by [`start`], before the process is confined, and
//! plays only while a stream is open. A device that fails while playing is replaced by `null`,
//! and counted.

pub mod mix;
#[cfg(windows)]
mod wasapi;

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use xsemu_settings::{Apply, Def, Kind};

use self::mix::{Mixer, RATE};

pub const SETTINGS: &[Def] = &[
    Def {
        id: "audio.output",
        group: "Audio",
        label: "Output",
        help: "wasapi: the Core's mix plays on the PC's default output device. null: the mix is made at the same pace and dropped: no sound, and no device needed.",
        kind: Kind::Choice { options: Mode::OPTIONS, default: 0 },
        apply: Apply::Restart,
    },
    Def {
        id: "audio.mix_times",
        group: "Audio",
        label: "Time the mixer and spatial passes",
        help: "Diagnostics: time each period the mixer renders and each spatial sound pass, and show their time, count and time each beside the Opus, XMA and DSP times in the overlay and the log. Costs two clock reads a period and a pass.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Wasapi,
    Null,
}

impl Mode {
    /// The setting's choices, in the order of its options.
    pub const OPTIONS: &[&str] = &["wasapi", "null"];

    pub fn from_choice(choice: u32) -> Mode {
        if choice == 1 { Mode::Null } else { Mode::Wasapi }
    }
}

static MODE: AtomicU8 = AtomicU8::new(0);

/// Sets where the mix goes, before [`start`].
pub fn set_mode(mode: Mode) {
    MODE.store(mode as u8, Ordering::Relaxed);
}

pub fn mode() -> Mode {
    Mode::from_choice(u32::from(MODE.load(Ordering::Relaxed)))
}

/// The process's mixer: every stream the title plays.
pub fn mixer() -> &'static Mixer {
    static MIXER: OnceLock<Mixer> = OnceLock::new();
    MIXER.get_or_init(Mixer::default)
}

/// Where the mix goes, a period at a time.
trait Sink: Send {
    /// What it is, for the overlay and the log.
    fn describe(&self) -> String;
    fn play(&mut self, playing: bool) -> Result<(), String>;
    /// Waits until the output wants frames, and says how many.
    fn wait(&mut self) -> Result<usize, String>;
    fn write(&mut self, frames: &[[f32; 2]]) -> Result<(), String>;
}

/// The mix made at the output's pace and dropped: 10 ms periods on the clock.
struct Null {
    next: Instant,
}

impl Null {
    const PERIOD: Duration = Duration::from_millis(10);

    fn new() -> Null {
        Null { next: Instant::now() }
    }
}

impl Sink for Null {
    fn describe(&self) -> String {
        "null (the mix is dropped)".to_owned()
    }

    fn play(&mut self, _: bool) -> Result<(), String> {
        self.next = Instant::now();
        Ok(())
    }

    fn wait(&mut self) -> Result<usize, String> {
        self.next += Self::PERIOD;
        let now = Instant::now();
        match self.next.checked_duration_since(now) {
            Some(left) => std::thread::sleep(left),
            None => {
                if now - self.next > Self::PERIOD {
                    STATS.late.fetch_add(1, Ordering::Relaxed);
                }
                if now - self.next > 10 * Self::PERIOD {
                    self.next = now;
                }
            }
        }
        Ok((RATE / 100) as usize)
    }

    fn write(&mut self, _: &[[f32; 2]]) -> Result<(), String> {
        Ok(())
    }
}

/// What the output has done, besides the mixer's own counts.
#[derive(Default)]
pub struct Stats {
    /// Times the device failed and the mix went to `null` instead.
    pub failures: AtomicU64,
    /// Waits that found the output already out of frames: `audio.mix` came late and the device
    /// ran dry (a glitch the streams' underruns don't see).
    pub late: AtomicU64,
}

pub static STATS: Stats = Stats { failures: AtomicU64::new(0), late: AtomicU64::new(0) };

static DESCRIPTION: Mutex<String> = Mutex::new(String::new());

fn describe_as(sink: &dyn Sink) {
    *DESCRIPTION.lock().unwrap_or_else(|e| e.into_inner()) = sink.describe();
}

/// Opens the output `audio.output` names and starts `audio.mix`, once; returns when the output is
/// open. Called before the process is confined, since a PC device may not open once it is.
pub fn start() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let (opened, open) = std::sync::mpsc::channel();
        let spawned = xsemu_telemetry::thread::spawn("audio.mix", xsemu_telemetry::thread::Role::Audio, move || {
            let _scope = xsemu_telemetry::alloc::owner_scope(xsemu_telemetry::Owner::Audio);
            let sink = open_sink(mode());
            describe_as(sink.as_ref());
            eprintln!("xsemu-core: audio output: {}", sink.describe());
            let _ = opened.send(());
            run(sink);
        });
        if spawned.is_ok() {
            let _ = open.recv();
        }
    });
}

fn open_sink(mode: Mode) -> Box<dyn Sink> {
    match mode {
        Mode::Null => Box::new(Null::new()),
        #[cfg(windows)]
        Mode::Wasapi => match wasapi::Wasapi::open() {
            Ok(w) => Box::new(w),
            Err(e) => {
                STATS.failures.fetch_add(1, Ordering::Relaxed);
                eprintln!("xsemu-core: audio output: the PC's device didn't open ({e}), so the mix is dropped");
                Box::new(Null::new())
            }
        },
        #[cfg(not(windows))]
        Mode::Wasapi => Box::new(Null::new()),
    }
}

/// `audio.mix`: while a stream is open, a period of the mix for each the output wants.
fn run(mut sink: Box<dyn Sink>) {
    let mut period = vec![[0f32; 2]; (RATE / 10) as usize];
    let mut playing = false;
    loop {
        let open = mixer().has_streams();
        if open != playing {
            playing = open;
            if let Err(e) = sink.play(playing) {
                sink = replaced(&e);
                sink.play(playing).ok();
            }
        }
        if !playing {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let step = sink.wait().and_then(|n| {
            let n = n.min(period.len());
            mixer().render(&mut period[..n]);
            sink.write(&period[..n])
        });
        if let Err(e) = step {
            sink = replaced(&e);
            sink.play(true).ok();
        }
    }
}

fn replaced(error: &str) -> Box<dyn Sink> {
    STATS.failures.fetch_add(1, Ordering::Relaxed);
    eprintln!("xsemu-core: audio output: the device failed ({error}), so the mix is dropped from now on");
    let null = Box::new(Null::new());
    describe_as(null.as_ref());
    null
}

/// What the mix goes to now: `wasapi`, or `null` when that is the setting or the device failed.
pub fn mode_name() -> &'static str {
    let description = DESCRIPTION.lock().unwrap_or_else(|e| e.into_inner());
    if description.starts_with("wasapi") { "wasapi" } else { "null" }
}

/// The output's line for the overlay and the log; `None` until it started.
pub fn status() -> Option<String> {
    let description = DESCRIPTION.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if description.is_empty() {
        return None;
    }
    let s = &mixer().stats;
    let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
    let mut line = format!(
        "Audio output: {description}, {} streams open, {:.1} s mixed, {} underruns ({} starved, {} short), {} late, {} device failures",
        s.streams.load(Ordering::Relaxed),
        get(&s.frames) as f64 / f64::from(RATE),
        get(&s.underruns),
        get(&s.starved),
        get(&s.short),
        get(&STATS.late),
        get(&STATS.failures)
    );
    let periods = get(&s.periods);
    if periods > 0 {
        let ms = get(&s.nanos) as f64 / 1e6;
        line += &format!(", {periods} periods mixed in {ms:.1} ms ({:.1} us a period)", ms * 1e3 / periods as f64);
    }
    Some(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setting_picks_the_output() {
        let Kind::Choice { options, default } = SETTINGS[0].kind else { panic!("a choice") };
        assert_eq!((options, Mode::from_choice(default)), (Mode::OPTIONS, Mode::Wasapi));
        assert_eq!(Mode::from_choice(1), Mode::Null);
    }

    #[test]
    fn the_mix_thread_plays_a_stream_on_the_null_output() {
        set_mode(Mode::Null);
        start();
        assert!(status().is_some_and(|s| s.contains("null")), "{:?}", status());
        let stream = mixer().open(mix::Format::MIX, 9600);
        let tone: Vec<u8> = (0..4800).flat_map(|_| [0.25f32, 0.25]).flat_map(f32::to_le_bytes).collect();
        assert_eq!(stream.write(&tone), 4800);
        stream.play(true);
        let t = Instant::now();
        while stream.played() < 4800 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(stream.played(), 4800, "100 ms played");
        assert!(t.elapsed() >= Duration::from_millis(80), "at the clock's pace: {:?}", t.elapsed());
        assert!(mixer().stats.frames.load(Ordering::Relaxed) >= 4800);
    }

    #[test]
    fn null_keeps_the_clock_without_bursting_after_a_stall() {
        let mut null = Null::new();
        let t = Instant::now();
        for _ in 0..5 {
            assert_eq!(null.wait(), Ok(480));
        }
        assert!(t.elapsed() >= Duration::from_millis(45), "{:?}", t.elapsed());
        std::thread::sleep(Duration::from_millis(200));
        let t = Instant::now();
        null.wait().unwrap();
        null.wait().unwrap();
        assert!(t.elapsed() >= Duration::from_millis(5), "a long stall starts the clock again");
    }
}
