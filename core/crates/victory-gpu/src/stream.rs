//! The texture stream's ledger: one line a frame block for the stages between
//! the title's DirectStorage request and the host texture a slot shows, so
//! that where a texture's time goes is read from a run rather than guessed.
//!
//! The stages, and what was known of them before: the request's read and
//! decode (a five-second summary at debug level, off in a run's log), the
//! landing of the title's bytes ([`crate::land`]: its own line), the text
//! memory hashed to tell a change ([`crate::texture`]: bytes only, in the
//! five-second pass line, in diagnostics builds), the detiling (bytes a
//! frame, the frame line), and the upload recorded into a list (nothing).
//! The line here puts the numbers that matter on one line: how fast the
//! title's bytes come out of the decoder (MB/s, and how many of the workers
//! that takes), how many a frame are hashed and detiled on the PC's cores,
//! and how many uploads a frame are recorded for the card, with the slot
//! looks the card had no room for.
//!
//! A run of GTA VI in the world (run 1369b913, Series S on a 5900X and an
//! RTX 3080) says why the ledger is worth a line: 1555 MB of textures came
//! through in 4.3 s of frame time, 358 MB/s, while the PC detiled 3.0 MB and
//! hashed 30.5 MB a frame, and every texture whose slot was due while the
//! card was full waited for room (12,828 slot looks in five seconds, 69 % of
//! them), not for any of these. Which of the two a run is costs one line to
//! tell.
//!
//! `VICTORY_STREAM_LEDGER=0`: no line (the counters are kept anyway: each is
//! one atomic add beside work that takes microseconds).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// The places of [`Ledger`]'s counters.
mod at {
    /// DirectStorage requests run to the end by the workers.
    pub(super) const REQUESTS: usize = 0;
    /// Their compressed source read (bytes).
    pub(super) const SOURCE: usize = 1;
    /// Their destination written (bytes), and the time a worker held one:
    /// the read, the inflate or BCPack unpack, and the write into title
    /// memory.
    pub(super) const DEST: usize = 2;
    pub(super) const WORK_NS: usize = 3;
    /// From a request being submitted to a worker starting it.
    pub(super) const WAIT_NS: usize = 4;
    /// Requests whose start was held back: the staging buffer full.
    pub(super) const STARVED: usize = 5;
    /// Texture memory hashed to tell a change: bytes and nanoseconds.
    pub(super) const HASHED: usize = 6;
    pub(super) const HASH_NS: usize = 7;
    /// Bytes detiled on the PC, and the nanoseconds.
    pub(super) const DETILED: usize = 8;
    pub(super) const DETILE_NS: usize = 9;
    /// Uploads recorded into a list, and the bytes they will copy.
    pub(super) const UPLOADS: usize = 10;
    pub(super) const UPLOAD_BYTES: usize = 11;
    /// Uploads the ahead queue copied on a queue of its own
    /// ([`crate::texture::ahead`]).
    pub(super) const AHEAD: usize = 12;
    /// Slots of textures picked by index the pass took, and those it left
    /// waiting for room on the card.
    pub(super) const LOOKS: usize = 13;
    pub(super) const HELD: usize = 14;
    pub(super) const COUNT: usize = 15;
}

/// One set of counters: the process's, and one for a test of its own (the
/// counters are shared by every thread, so a test cannot read a difference
/// of the process's while other tests hash and upload beside it).
pub(crate) struct Ledger([AtomicU64; at::COUNT]);

impl Ledger {
    const fn new() -> Ledger {
        Ledger([const { AtomicU64::new(0) }; at::COUNT])
    }

    fn add(&self, which: usize, n: u64) {
        self.0[which].fetch_add(n, Relaxed);
    }

    /// A DirectStorage request the workers ran to the end: `source` bytes read
    /// from its file, `dest` bytes written to the title's memory, `work` the
    /// time a worker held it (read, decode and write together), and `wait`
    /// from its submission until a worker started it.
    pub(super) fn request(&self, source: u64, dest: u64, work: std::time::Duration, wait: std::time::Duration) {
        self.add(at::REQUESTS, 1);
        self.add(at::SOURCE, source);
        self.add(at::DEST, dest);
        self.add(at::WORK_NS, work.as_nanos() as u64);
        self.add(at::WAIT_NS, wait.as_nanos() as u64);
    }

    /// A request whose start the staging buffer's bound held back.
    pub(super) fn starved(&self) {
        self.add(at::STARVED, 1);
    }

    /// `bytes` of a texture's memory hashed in `took`.
    pub(super) fn hashed(&self, bytes: usize, took: std::time::Duration) {
        self.add(at::HASHED, bytes as u64);
        self.add(at::HASH_NS, took.as_nanos() as u64);
    }

    /// `bytes` detiled on the PC in `took`.
    pub(super) fn detiled(&self, bytes: usize, took: std::time::Duration) {
        self.add(at::DETILED, bytes as u64);
        self.add(at::DETILE_NS, took.as_nanos() as u64);
    }

    /// An upload of `bytes` recorded into a list.
    pub(super) fn uploaded(&self, bytes: usize) {
        self.add(at::UPLOADS, 1);
        self.add(at::UPLOAD_BYTES, bytes as u64);
    }

    /// An upload the ahead queue copied on a queue of its own.
    pub(super) fn ahead(&self) {
        self.add(at::AHEAD, 1);
    }

    /// One slot of a texture picked by index taken by the pass.
    pub(super) fn taken(&self) {
        self.add(at::LOOKS, 1);
    }

    /// A slot the pass left waiting for room on the card (one it had already
    /// counted as taken: the card had no room for a texture it had none of).
    pub(super) fn held(&self) {
        self.add(at::HELD, 1);
    }

    /// The line, for the frame-rate block: `frames` frames in `seconds`.
    fn line(&self, frames: f64, seconds: f64) {
        if frames <= 0.0 {
            return;
        }
        let n: Vec<u64> = self.0.iter().map(|n| n.swap(0, Relaxed)).collect();
        if n[at::REQUESTS] == 0 && n[at::LOOKS] == 0 && n[at::UPLOADS] == 0 && n[at::DETILED] == 0 && n[at::HASHED] == 0 {
            return;
        }
        let mb = |bytes: u64| bytes as f64 / 1e6;
        let a_frame = |v: u64| v as f64 / frames;
        // MB a frame, for the stages measured in bytes.
        let mb_a_frame = |bytes: u64| mb(bytes) / frames;
        let ms_a_frame = |ns: u64| ns as f64 / 1e6 / frames;
        // MB/s over the time the work itself took, not the block's.
        let speed = |bytes: u64, ns: u64| mb(bytes) / (ns as f64 / 1e9).max(1e-9);
        // Everything below is a frame's share, so that the parts of a
        // sentence can be read one against another.
        tracing::info!(
            "the texture stream per frame (VICTORY_STREAM_LEDGER): DirectStorage {:.1} requests, {:.2} MB of source read and \
             {:.2} MB decoded and written to title memory ({:.0} MB/s, {:.1} workers busy on average), {:.1} ms a request in a \
             worker, {:.2} ms waiting for one, {:.2} starts held back by the staging bound; on the PC {:.2} MB hashed in \
             {:.2} ms ({:.0} MB/s) and {:.2} MB detiled in {:.3} ms ({:.0} MB/s); {:.1} uploads recorded, {:.2} MB, {:.1} of them \
             copied ahead on a queue of its own; {:.0} slots taken by the pass, {:.0} of them left waiting for room on the card",
            a_frame(n[at::REQUESTS]),
            mb_a_frame(n[at::SOURCE]),
            mb_a_frame(n[at::DEST]),
            mb(n[at::DEST]) / seconds,
            n[at::WORK_NS] as f64 / 1e9 / seconds,
            n[at::WORK_NS] as f64 / 1e6 / n[at::REQUESTS].max(1) as f64,
            n[at::WAIT_NS] as f64 / 1e6 / n[at::REQUESTS].max(1) as f64,
            a_frame(n[at::STARVED]),
            mb_a_frame(n[at::HASHED]),
            ms_a_frame(n[at::HASH_NS]),
            speed(n[at::HASHED], n[at::HASH_NS]),
            mb_a_frame(n[at::DETILED]),
            ms_a_frame(n[at::DETILE_NS]),
            speed(n[at::DETILED], n[at::DETILE_NS]),
            a_frame(n[at::UPLOADS]),
            mb_a_frame(n[at::UPLOAD_BYTES]),
            a_frame(n[at::AHEAD]),
            a_frame(n[at::LOOKS]),
            a_frame(n[at::HELD]),
        );
    }
}

/// The process's ledger.
static LEDGER: Ledger = Ledger::new();

/// When the last line was printed, for the block's length in seconds.
static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// Whether the line is printed at all: on unless the switch is `0`, read
/// once, through `toggled!` on the runtime path (so `VICTORY_AB` can turn it
/// on and off between two phases of a diagnostics run).
fn on() -> bool {
    #[cfg(windows)]
    {
        crate::toggled!("VICTORY_STREAM_LEDGER")
    }
    #[cfg(not(windows))]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_STREAM_LEDGER").is_none_or(|v| v != "0"))
    }
}

/// A DirectStorage request the workers ran to the end ([`Ledger::request`]).
pub fn request(source: u64, dest: u64, work: std::time::Duration, wait: std::time::Duration) {
    LEDGER.request(source, dest, work, wait);
}

/// A request whose start the staging buffer's bound held back.
pub fn starved() {
    LEDGER.starved();
}

/// `bytes` of a texture's memory hashed in `took`.
pub(crate) fn hashed(bytes: usize, took: std::time::Duration) {
    LEDGER.hashed(bytes, took);
}

/// `bytes` detiled on the PC in `took`.
pub(crate) fn detiled(bytes: usize, took: std::time::Duration) {
    LEDGER.detiled(bytes, took);
}

/// An upload of `bytes` recorded into a list.
pub(crate) fn uploaded(bytes: usize) {
    LEDGER.uploaded(bytes);
}

/// An upload the ahead queue copied on a queue of its own.
pub(crate) fn ahead() {
    LEDGER.ahead();
}

/// One slot of a texture picked by index taken by the pass.
pub(crate) fn taken() {
    LEDGER.taken();
}

/// A slot the pass left waiting for room on the card.
pub(crate) fn held() {
    LEDGER.held();
}

/// The line, for the frame-rate block: `frames` frames since the last one.
pub(crate) fn line(frames: f64) {
    if !on() || frames <= 0.0 {
        return;
    }
    // The block's length in seconds, from the clock: a frame block holds a
    // second's worth of frames at most, and the first holds one.
    let seconds = {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        let seconds = last.map_or(1.0, |last| now.duration_since(last).as_secs_f64()).max(1e-3);
        *last = Some(now);
        seconds
    };
    LEDGER.line(frames, seconds);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_stage_is_counted_apart() {
        let ledger = Ledger::new();
        ledger.request(1000, 4000, std::time::Duration::from_millis(2), std::time::Duration::from_millis(3));
        ledger.hashed(64, std::time::Duration::from_micros(4));
        ledger.detiled(128, std::time::Duration::from_micros(5));
        ledger.uploaded(256);
        ledger.ahead();
        ledger.starved();
        ledger.taken();
        ledger.taken();
        ledger.held();
        let got: Vec<u64> = ledger.0.iter().map(|n| n.load(Relaxed)).collect();
        assert_eq!(got[at::REQUESTS], 1);
        assert_eq!((got[at::SOURCE], got[at::DEST]), (1000, 4000));
        assert_eq!((got[at::WORK_NS], got[at::WAIT_NS]), (2_000_000, 3_000_000));
        assert_eq!((got[at::HASHED], got[at::DETILED]), (64, 128));
        assert_eq!((got[at::UPLOADS], got[at::UPLOAD_BYTES], got[at::AHEAD]), (1, 256, 1));
        assert_eq!((got[at::LOOKS], got[at::HELD], got[at::STARVED]), (2, 1, 1));
        // A held slot is one of the taken, counted apart, not again.
    }

    #[test]
    fn the_line_reads_a_frame_and_empties_what_it_printed() {
        let ledger = Ledger::new();
        ledger.request(1_200_000, 4_000_000, std::time::Duration::from_micros(900), std::time::Duration::ZERO);
        ledger.detiled(3_000_000, std::time::Duration::from_micros(880));
        ledger.line(2.0, 0.2);
        let after: Vec<u64> = ledger.0.iter().map(|n| n.load(Relaxed)).collect();
        // Every counter a line prints is handed on to the next block, so a
        // second line over nothing says nothing.
        assert_eq!(after[at::REQUESTS], 0);
        assert_eq!(after[at::DETILED], 0);
    }
}
