//! Pipelines the host refuses, or whose compile never comes back, kept out of
//! the next run: `warm-bad.txt`, the list `victory warm` already leaves for
//! the pipelines that ended one of its processes.
//!
//! A refusal is deterministic: the same driver, the same translated shaders,
//! the same error. Today a refused pipeline is asked for again at every start
//! — its draws dropped every frame it is drawn, the driver's compiler asked
//! the same question it answered with an error — and a compiler that hangs
//! instead of answering leaves a worker stuck for the rest of the run, with
//! nothing to stop the next run doing the same (`warm-bad.txt`, the legacy
//! tree's `hung-pipelines.txt`).
//!
//! A key is recorded with what identifies the pipeline (32 hex, as the book
//! and the early list write it), the fingerprint it was recorded against and
//! why: `<key> fp=<fingerprint> <why>`. The fingerprint is the translator, the
//! driver, the samplers, this program's path and the card — the run computes
//! it the same way `victory warm` does (`known::run_fingerprint`), so the two
//! keep one list. A key recorded against another fingerprint is tried again:
//! a change of the translator or of the driver may make the pipeline work.
//!
//! Every skip is logged once per key with the reason, and counted per draw
//! (`shader run`'s `draws dropped`, and `make`'s cause for the overlay, which
//! cannot be made).
//!
//! Switches: `VICTORY_PIPELINE_BLACKLIST=0` neither reads nor writes the list;
//! `VICTORY_PIPELINE_HANG=0` keeps the list but does not record a compile that
//! never comes back; `VICTORY_PIPELINE_HANG_MS` (180000) is how long a compile
//! may run before it is taken for one that hangs.

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use super::known;
use super::library;

const FILE: &str = "warm-bad.txt";
/// The keys read: a list past this is cut back to it (`victory warm` writes
/// it too; a compiler that hangs on hundreds of programs is not a PC on
/// which much else works).
const MOST_KEYS: usize = 4096;
/// How long the hang watcher sleeps between looks.
const LOOK: Duration = Duration::from_secs(5);

static KEYS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
static FILE_HANDLE: Mutex<Option<std::fs::File>> = Mutex::new(None);
/// The keys this run added.
static ADDED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// `VICTORY_PIPELINE_BLACKLIST=0`: the list is neither read nor written.
fn on() -> bool {
    crate::toggled!("VICTORY_PIPELINE_BLACKLIST")
}

/// `VICTORY_PIPELINE_HANG=0`: a compile that never comes back is not
/// recorded (a refusal still is).
fn hangs_recorded() -> bool {
    crate::toggled!("VICTORY_PIPELINE_HANG")
}

/// `VICTORY_PIPELINE_HANG_MS`: how long a compile may run before it is taken
/// for one that hangs (180000, as long as the warm-up tool allows one).
fn hang_ms() -> u64 {
    static MS: OnceLock<u64> = OnceLock::new();
    *MS.get_or_init(|| std::env::var("VICTORY_PIPELINE_HANG_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(180_000))
}

/// The fingerprint a record is written against and read with.
fn fingerprint() -> &'static str {
    static PRINT: OnceLock<String> = OnceLock::new();
    PRINT.get_or_init(known::run_fingerprint)
}

fn keys() -> std::sync::MutexGuard<'static, Option<HashMap<String, String>>> {
    let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
    if keys.is_none() {
        *keys = Some(load());
    }
    keys
}

/// Reads the list, keeping the keys recorded against this fingerprint (or
/// against none: builds before the fingerprint was written).
fn load() -> HashMap<String, String> {
    let Some(dir) = library::folder().filter(|_| on()) else { return HashMap::new() };
    let text = std::fs::read_to_string(dir.join(FILE)).unwrap_or_default();
    let mine = fingerprint();
    let read = parse(&text, mine, MOST_KEYS);
    if !read.is_empty() {
        tracing::info!(
            keys = read.len(),
            fingerprint = %mine,
            "pipeline blacklist: these pipelines are not made this run (the driver refused them or its compiler never came back; VICTORY_PIPELINE_BLACKLIST=0: tried again)"
        );
    }
    read
}

/// The keys of `text` recorded against `fingerprint`, with why; the newest
/// lines win, and the first `most` keys in.
fn parse(text: &str, fingerprint: &str, most: usize) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let Some(&first) = words.first() else { continue };
        if first.starts_with('#') {
            continue;
        }
        // `<key> fp=<fingerprint> <why>`, `<fingerprint> <key>`, or `<key> <why>`
        // without one, as `victory warm` writes them.
        let (key, recorded, why): (&str, Option<&str>, String) = match words.as_slice() {
            [key, rest @ ..] if is_key(key) => {
                let print: Option<&str> = rest.first().and_then(|w| w.strip_prefix("fp=")).filter(|print| is_print(print));
                let said = if rest.first().is_some_and(|w| w.starts_with("fp=")) { rest.get(1..).unwrap_or_default() } else { rest };
                (*key, print, said.join(" "))
            }
            [print, key, ..] if is_key(key) && is_print(print) => {
                (*key, Some(*print), words.get(2..).unwrap_or_default().join(" "))
            }
            _ => continue,
        };
        if recorded.is_some_and(|print| !print.eq_ignore_ascii_case(fingerprint)) {
            continue;
        }
        if out.len() >= most && !out.contains_key(key) {
            continue;
        }
        out.insert(key.to_owned(), if why.is_empty() { "recorded earlier".to_owned() } else { why });
    }
    out
}

fn is_key(word: &str) -> bool {
    word.len() == 32 && word.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A fingerprint is 16 hex digits ([`fingerprint`]); anything else in its
/// place is not one, and the key stays out whatever it says.
fn is_print(word: &str) -> bool {
    word.len() == 16 && word.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether the pipeline with `key` is left out of this run.
pub(crate) fn banned(key: &str) -> bool {
    on() && keys().as_ref().is_some_and(|keys| keys.contains_key(key))
}

/// Why the pipeline with `key` is left out, when it is.
pub(crate) fn why(key: &str) -> Option<String> {
    keys().as_ref().and_then(|keys| keys.get(key)).cloned()
}

/// Records that the pipeline with `key` is not to be made: `why`, against
/// this run's fingerprint, for the next run.
pub(crate) fn record(key: &str, why: &str) {
    if !on() || key.is_empty() {
        return;
    }
    {
        let mut guard = keys();
        let Some(listed) = guard.as_mut() else { return };
        if listed.contains_key(key) {
            return;
        }
        listed.insert(key.to_owned(), why.to_owned());
    }
    let line = format!("{key} fp={} {why}\n", fingerprint());
    ADDED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut file = FILE_HANDLE.lock().unwrap_or_else(|e| e.into_inner());
    if file.is_none()
        && let Some(dir) = library::folder()
    {
        *file = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(FILE)).ok();
    }
    let written = file.as_mut().map(|file| file.write_all(line.as_bytes()).and_then(|()| file.flush()));
    match written {
        Some(Ok(())) => tracing::warn!(
            key,
            why,
            fingerprint = %fingerprint(),
            "pipeline blacklisted: it is not made in this run or the next until the translator, the driver or the card changes (VICTORY_PIPELINE_BLACKLIST=0: tried again)"
        ),
        Some(Err(e)) => tracing::warn!(key, error = %e, "pipeline blacklist not written"),
        None => tracing::warn!(key, "pipeline blacklist has no file to write to"),
    }
}

thread_local! {
    /// The key of the pipeline being built on this thread, for [`driver_call`]:
    /// the build around it may also wait — for memory, for a translation, for
    /// a load's turn — and none of those waits is the driver's compiler.
    static BUILDING: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The build of the pipeline with `key` began on this thread.
pub(crate) fn building(key: &str) {
    if !on() || !hangs_recorded() {
        return;
    }
    BUILDING.with(|building| *building.borrow_mut() = Some(key.to_owned()));
}

/// The build on this thread ended, however it ended.
pub(crate) fn built() {
    BUILDING.with(|building| *building.borrow_mut() = None);
}

/// Runs the driver's own compile and watches it: one that does not come back
/// in [`hang_ms`] is recorded for the next run ([`watch`]). Waiting for
/// memory ([`crate::compilemem`]) and translating happen outside it, so a
/// worker queued behind a hung compile is not taken for one that hangs.
pub(crate) fn driver_call<T>(call: impl FnOnce() -> T) -> T {
    if !on() || !hangs_recorded() {
        return call();
    }
    let Some(key) = BUILDING.with(|building| building.borrow().clone()) else { return call() };
    let watching = Watched::start(&key);
    let out = call();
    drop(watching);
    out
}

/// A compile in flight: its key, when it began, and whether its stall has been
/// recorded.
struct Build {
    key: String,
    at: u64,
    told: bool,
}

static IN_FLIGHT: Mutex<Vec<Build>> = Mutex::new(Vec::new());

/// One compile in flight, taken out of the list however it ends (a panic in
/// the driver call included: a compile that panicked has not hung).
struct Watched(String);

impl Watched {
    fn start(key: &str) -> Watched {
        IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).push(Build {
            key: key.to_owned(),
            at: crate::host::now_ms(),
            told: false,
        });
        static WATCHER: std::sync::Once = std::sync::Once::new();
        WATCHER.call_once(|| {
            let _ = std::thread::Builder::new().name("victory-pipeline-hang".into()).spawn(watch);
        });
        Watched(key.to_owned())
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        let mut in_flight = IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = in_flight.iter().position(|build| build.key == self.0) {
            in_flight.remove(at);
        }
    }
}

/// Watches the builds in flight: one that has not come back in [`hang_ms`] is
/// recorded for the next run. This run cannot take the thread back; what it
/// can do is not ask the same question again tomorrow.
fn watch() {
    loop {
        std::thread::sleep(LOOK);
        let hang = hang_ms();
        let stalled: Vec<(String, u64)> = {
            let mut building = IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
            let now = crate::host::now_ms();
            let mut stalled = Vec::new();
            for build in building.iter_mut() {
                let ran = now.saturating_sub(build.at);
                if !build.told && ran >= hang {
                    build.told = true;
                    stalled.push((build.key.clone(), ran));
                }
            }
            stalled
        };
        for (key, ran) in stalled {
            tracing::warn!(
                key,
                ms = ran,
                "the driver's compile of a pipeline has not come back in {} s: its key is kept out of the next run, and this run has a worker fewer (VICTORY_PIPELINE_HANG=0: not recorded)",
                ran / 1000
            );
            record(&key, &format!("the compile had not come back after {} ms", ran));
        }
    }
}

/// At the end of a run: what it added to the list for the next one.
pub(crate) fn finish() {
    let added = ADDED.swap(0, std::sync::atomic::Ordering::Relaxed);
    if added > 0 {
        tracing::info!(
            keys = added,
            held = keys().as_ref().map_or(0, HashMap::len),
            fingerprint = %fingerprint(),
            "pipeline blacklist: {} pipelines were added this run, and the next run does not make them (VICTORY_PIPELINE_BLACKLIST=0: it does)",
            added
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "2da2697fafe329e8664b71590f2d5efc";
    const B: &str = "7c40f0aa0d0b5ed1c4a3c0f0f0e0d0c0";
    const PRINT: &str = "0123456789abcdef";

    /// A line records its key, against its fingerprint and with why.
    #[test]
    fn a_line_reads_its_key_and_why() {
        let text = format!("{A} fp={PRINT} the driver refused it\n");
        let keys = parse(&text, PRINT, MOST_KEYS);
        assert_eq!(keys.get(A).map(String::as_str), Some("the driver refused it"));
    }

    /// A key recorded against another fingerprint (or another program on the
    /// same card) is tried again; one without a fingerprint is not.
    #[test]
    fn another_fingerprint_is_tried_again() {
        let text = format!("{A} fp=ffffffffffffffff refused\n{B} refused\n");
        let keys = parse(&text, PRINT, MOST_KEYS);
        assert!(!keys.contains_key(A), "another fingerprint is a different build");
        assert!(keys.contains_key(B), "a line without a fingerprint stays out");
    }

    /// Both orders of a line are read: builds that put the fingerprint first.
    #[test]
    fn the_fingerprint_may_come_first() {
        let text = format!("{PRINT} {A}\n");
        let keys = parse(&text, PRINT, MOST_KEYS);
        assert!(keys.contains_key(A));
    }

    /// A header, a blank line and a torn line are left out, not guessed at.
    #[test]
    fn what_is_not_a_key_is_left_out() {
        let text = format!("# xcl hung pipelines\n\n{A} fp={PRINT} x\nzz fp={PRINT} x\n");
        let keys = parse(&text, PRINT, MOST_KEYS);
        assert_eq!(keys.len(), 1);
        assert!(keys.contains_key(A));
    }
}
