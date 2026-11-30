//! What a run drew and when, and the pipelines a scene is about to need
//! started before its draws ask for them.
//!
//! `slow-pipelines.txt` says what a pipeline cost and `early-pipelines.txt`
//! what a run drew with; neither says *when* a run draws it. A scene's
//! pipelines are first drawn in an order the title repeats: this keeps that
//! order (`draw-order.txt`, appended as it happens, one segment per loading
//! screen) and, on the run after it, starts what a scene is about to draw
//! before its draws ask:
//!
//! - the keys after the one just drawn (the order window, 64 of them);
//! - the other permutations of a shader just drawn (its family, from the
//!   book `known-pipelines.bin`), which is what a permutation family is;
//! - at a loading screen, the record's next segment, so the area after a
//!   load is made while the one before it plays.
//!
//! A key started here waits on a worker only when nothing asked for is
//! queued (`make`'s [`FORECAST`] queue, behind a draw's own request and the
//! early list), and every key started is one an earlier run drew with: what
//! no run drew is not worth a compile, which was 97% of the slow list's
//! hours (`reports/CORE-V2-SHADER-ARCH.md`, §1.6).
//!
//! Each first draw is counted, per segment: whether its pipeline was made,
//! whether the forecast had started it, and — of the misses — whether
//! anything had started it at all. Those counts are the forecast's own
//! evidence beside `cost`'s `shader run` line: the first world frame of a
//! cold run wants over 1,200 pipelines (`make.rs:1-9`), and what matters is
//! how many of a scene's first draws found theirs.
//!
//! The progress is in the window's caption while there is work
//! (`shaders 412/2436, 84 queued`, as the warm-up tool's caption has it):
//! if it is moving, the game is working, not frozen.
//!
//! Switches: `VICTORY_DRAW_RECORD=0` keeps no record; `VICTORY_PIPELINE_FORECAST=0`
//! starts nothing from it (the record is still kept and counted, so the two
//! runs of a check can be compared); `VICTORY_FORECAST_WINDOW`,
//! `VICTORY_FORECAST_SIBLINGS`, `VICTORY_FORECAST_KEYS` and
//! `VICTORY_FORECAST_SEGMENT` cap what a wrong forecast may cost.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use super::known;
use super::library;
use super::make;

/// The pipelines draws and dispatches first asked for, in the order they
/// asked, one segment per loading screen, appended as the run goes.
const RECORD: &str = "draw-order.txt";

/// The record is a union of runs: kept to this many lines, and cut back when
/// a run starts (one run first draws about 2,400 keys).
const MOST_LINES: usize = 16_384;

/// The header a new or cut-back record starts with.
const HEADER: &str = "# xcl draw order: the pipelines draws and dispatches first asked for, in the order they\n\
# asked, one segment per loading screen (a present gap over a second). A run reads it to start\n\
# a scene's pipelines before its draws ask; `pipeline-costs.txt` has what each of them cost.\n";

/// What a segment first drew, and how much of it was there.
#[derive(Clone, Copy, Default)]
struct Stats {
    drew: u64,
    made: u64,
    missed: u64,
    /// Of the misses: nothing had started that pipeline, not the forecast,
    /// not the early list, not a draw.
    nothing_started: u64,
    /// Of the keys drawn: the ones the forecast had started.
    forecast: u64,
}

impl Stats {
    fn add(&mut self, other: Stats) {
        self.drew += other.drew;
        self.made += other.made;
        self.missed += other.missed;
        self.nothing_started += other.nothing_started;
        self.forecast += other.forecast;
    }
}

struct State {
    /// The segment the run is in, from 1; 0 before the first frame.
    segment: u32,
    /// When the segment started, for the line at its end.
    at: Instant,
    stats: Stats,
    /// This run's whole count, for the line at its end.
    run: Stats,
    /// Every key the run first drew, and every key the forecast started.
    seen: HashSet<String>,
    forecast: HashSet<String>,
    /// The record: what each segment drew, in order (a key drawn again keeps
    /// its newest place), and where a key's newest place is.
    by_segment: HashMap<u32, Vec<String>>,
    place: HashMap<String, (u32, usize)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static PENDING: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static RECORD_FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// `VICTORY_DRAW_RECORD=0`: no record is read or kept.
fn record_on() -> bool {
    crate::toggled!("VICTORY_DRAW_RECORD")
}

/// `VICTORY_PIPELINE_FORECAST=0`: nothing is started from the record (the
/// record is still kept, and its counts still say what a scene missed).
fn forecast_on() -> bool {
    crate::toggled!("VICTORY_PIPELINE_FORECAST")
}

/// A number asked of a switch, read once.
fn number(cell: &'static OnceLock<usize>, name: &'static str, default: usize) -> usize {
    *cell.get_or_init(|| std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default))
}

/// `VICTORY_FORECAST_WINDOW`: how many keys after a first draw are started
/// (64, the order window; 0: none).
fn window_keys() -> usize {
    static KEYS: OnceLock<usize> = OnceLock::new();
    number(&KEYS, "VICTORY_FORECAST_WINDOW", 64)
}

/// `VICTORY_FORECAST_SIBLINGS`: how many of a key's family are started with
/// it (16; 0: none).
fn sibling_keys() -> usize {
    static KEYS: OnceLock<usize> = OnceLock::new();
    number(&KEYS, "VICTORY_FORECAST_SIBLINGS", 16)
}

/// `VICTORY_FORECAST_KEYS`: the most keys a run's forecast starts (1024).
fn most_keys() -> usize {
    static KEYS: OnceLock<usize> = OnceLock::new();
    number(&KEYS, "VICTORY_FORECAST_KEYS", 1024)
}

/// `VICTORY_FORECAST_SEGMENT`: the most keys a loading screen starts of the
/// record's next segment (128).
fn most_segment() -> usize {
    static KEYS: OnceLock<usize> = OnceLock::new();
    number(&KEYS, "VICTORY_FORECAST_SEGMENT", 128)
}

/// `VICTORY_LOAD_GAP_MS`: a present this long after the frame before it is a
/// loading screen, and starts a segment (1000).
fn load_gap() -> Duration {
    static GAP: OnceLock<Duration> = OnceLock::new();
    *GAP.get_or_init(|| {
        Duration::from_millis(
            std::env::var("VICTORY_LOAD_GAP_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1000),
        )
    })
}

fn state() -> MutexGuard<'static, Option<State>> {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if state.is_none() {
        *state = open();
    }
    state
}

/// Reads the record, and cuts the file back when it holds more than
/// [`MOST_LINES`].
fn open() -> Option<State> {
    let dir = library::folder()?;
    let mut by_segment = HashMap::new();
    let mut place = HashMap::new();
    if record_on() {
        let path = dir.join(RECORD);
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        (by_segment, place) = parse(&text);
        if let Some(cut) = cut_back(&text, MOST_LINES) {
            let _ = library::write_atomically(&path, cut.as_bytes());
        }
        let keys: usize = by_segment.values().map(Vec::len).sum();
        if !by_segment.is_empty() {
            tracing::info!(
                segments = by_segment.len(),
                keys,
                window = window_keys(),
                "forecast: the draw order of earlier runs, by segment"
            );
        }
    }
    Some(State {
        segment: 0,
        at: Instant::now(),
        stats: Stats::default(),
        run: Stats::default(),
        seen: HashSet::new(),
        forecast: HashSet::new(),
        by_segment,
        place,
    })
}

/// The record's segments and where each key's newest line is, from the text
/// of `draw-order.txt`. A key drawn again (a later run, or later in this one)
/// keeps its newest place; the order of the others is the file's.
fn parse(text: &str) -> (HashMap<u32, Vec<String>>, HashMap<String, (u32, usize)>) {
    let mut raw: Vec<(u32, &str)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((segment, key)) = line.split_once(' ') else { continue };
        let (Ok(segment), true) = (segment.parse::<u32>(), is_key(key)) else { continue };
        raw.push((segment, key));
    }
    // A key's newest line is its place, wherever in the record it is: the
    // record is a union of runs, and a key drawn in another segment since
    // (another save, another area) belongs to that one and to no older one.
    let mut newest: HashMap<&str, usize> = HashMap::new();
    for (at, (_, key)) in raw.iter().enumerate() {
        newest.insert(key, at);
    }
    let mut by_segment: HashMap<u32, Vec<String>> = HashMap::new();
    let mut place = HashMap::new();
    for (at, &(segment, key)) in raw.iter().enumerate() {
        if newest.get(key) != Some(&at) {
            continue;
        }
        let keys = by_segment.entry(segment).or_default();
        place.insert(key.to_owned(), (segment, keys.len()));
        keys.push(key.to_owned());
    }
    (by_segment, place)
}

/// Whether `word` is one of our 32-hex pipeline keys.
fn is_key(word: &str) -> bool {
    word.len() == 32 && word.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The record cut back to its newest `most` lines (with the header), when it
/// holds more than that; `None` when it is short enough.
fn cut_back(text: &str, most: usize) -> Option<String> {
    let lines: Vec<&str> = text.lines().filter(|line| is_line(line)).collect();
    if lines.len() <= most {
        return None;
    }
    let mut out = String::from(HEADER);
    for line in &lines[lines.len() - most..] {
        out.push_str(line);
        out.push('\n');
    }
    Some(out)
}

/// Whether a line of the record is one of its entries: not blank, not a
/// comment.
fn is_line(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty() && !line.starts_with('#')
}

/// The keys of `segment` in the record, in order.
fn segment_of(state: &State, segment: u32) -> &[String] {
    state.by_segment.get(&segment).map(Vec::as_slice).unwrap_or_default()
}

/// The keys the record puts after `key` in its own segment: what the title is
/// likely to draw next.
fn window_after(state: &State, key: &str, window: usize) -> Vec<String> {
    let Some(&(segment, at)) = state.place.get(key) else { return Vec::new() };
    segment_of(state, segment).iter().skip(at + 1).take(window).cloned().collect()
}

/// A key was first drawn this run, with whether its pipeline was made and
/// whether anything had started it.
pub(crate) fn drawn(key: &str, made: bool, started: bool) {
    if !record_on() && !forecast_on() {
        return;
    }
    {
        let mut guard = state();
        let Some(state) = guard.as_mut() else { return };
        let ahead = state.forecast.contains(key);
        let segment = state.segment;
        if state.seen.insert(key.to_owned()) {
            let stats = &mut state.stats;
            stats.drew += 1;
            stats.forecast += u64::from(ahead);
            if made {
                stats.made += 1;
            } else {
                stats.missed += 1;
                stats.nothing_started += u64::from(!started);
            }
        }
        if record_on() && !key.is_empty() {
            let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            pending.extend_from_slice(format!("{segment} {key}\n").as_bytes());
        }
    }
    send(Job::Drawn { key: key.to_owned() });
}

/// A frame reached our window, `gap` after the one before it (None: the
/// run's first), so a gap over [`load_gap`] starts a segment.
pub(crate) fn presented(gap: Option<Duration>) {
    if !record_on() && !forecast_on() {
        return;
    }
    if gap.is_some_and(|gap| gap < load_gap()) {
        return;
    }
    let (closed, segment) = {
        let mut guard = state();
        let Some(state) = guard.as_mut() else { return };
        let closed = (state.stats.drew > 0).then(|| (state.segment, state.stats, state.at.elapsed().as_secs()));
        state.run.add(state.stats);
        state.stats = Stats::default();
        state.at = Instant::now();
        state.segment = state.segment.wrapping_add(1);
        (closed, state.segment)
    };
    if let Some((closed_segment, stats, secs)) = closed {
        log_segment(closed_segment, stats, secs);
    }
    if forecast_on() {
        send(Job::Boundary { segment });
    }
}

fn log_segment(segment: u32, stats: Stats, secs: u64) {
    tracing::info!(
        segment,
        secs,
        drew = stats.drew,
        made = stats.made,
        missed = stats.missed,
        nothing_started = stats.nothing_started,
        forecast = stats.forecast,
        "draw record: segment {} first drew {} pipelines in {} s: {} made when drawn, {} missed ({} of them nothing had started, {} started by the forecast)",
        segment,
        stats.drew,
        secs,
        stats.made,
        stats.missed,
        stats.nothing_started,
        stats.forecast
    );
}

/// The queue of the record's and the forecast's work.
enum Job {
    Drawn { key: String },
    Boundary { segment: u32 },
}

static SENDER: OnceLock<Option<Sender<Job>>> = OnceLock::new();

fn send(job: Job) {
    if let Some(sender) = SENDER.get_or_init(start).as_ref() {
        let _ = sender.send(job);
    }
}

fn start() -> Option<Sender<Job>> {
    let dir = library::folder()?;
    let (sender, jobs) = mpsc::channel::<Job>();
    std::thread::Builder::new()
        .name("victory-forecast".into())
        .spawn(move || work(dir, jobs))
        .ok()
        .map(|_| sender)
}

/// Keeps the record, and starts what it says a scene is about to draw.
fn work(dir: std::path::PathBuf, jobs: mpsc::Receiver<Job>) {
    let mut plan: Option<known::Plan> = None;
    let mut told = false;
    loop {
        match jobs.recv_timeout(Duration::from_secs(2)) {
            Ok(Job::Drawn { key }) => {
                // (The line itself is in `PENDING`, written by the flush below.)
                if forecast_on() {
                    let wanted = candidates(&dir, &mut plan, &key, &mut told);
                    start_keys(&mut plan, wanted);
                }
            }
            Ok(Job::Boundary { segment }) => {
                if forecast_on() {
                    let next = {
                        let state = STATE.lock().unwrap_or_else(|e| e.into_inner());
                        state.as_ref().map_or_else(Vec::new, |state| segment_of(state, segment.saturating_add(1)).to_vec())
                    };
                    let _ = open_plan(&dir, &mut plan, &mut told);
                    start_keys(&mut plan, next.into_iter().take(most_segment()).collect());
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        flush();
    }
    flush();
}

/// What to start because `key` was just drawn: the keys after it in the
/// record, and its family.
fn candidates(dir: &std::path::Path, plan: &mut Option<known::Plan>, key: &str, told: &mut bool) -> Vec<String> {
    let window = {
        let state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        state.as_ref().map_or_else(Vec::new, |state| window_after(state, key, window_keys()))
    };
    if window.is_empty() && sibling_keys() == 0 {
        return window;
    }
    let Some(plan) = open_plan(dir, plan, told) else { return window };
    let family = plan.family_of(key);
    let mut wanted = window;
    for other in family.into_iter().take(sibling_keys()) {
        if !wanted.contains(&other) {
            wanted.push(other);
        }
    }
    wanted
}

/// Starts the keys of `wanted` that an earlier run drew with and that nothing
/// has started yet, at [`FORECAST`].
fn start_keys(plan: &mut Option<known::Plan>, wanted: Vec<String>) {
    for key in wanted {
        if !library::wanted_early(&key) {
            continue;
        }
        {
            let state = STATE.lock().unwrap_or_else(|e| e.into_inner());
            let Some(state) = state.as_ref() else { return };
            if state.forecast.contains(&key) || state.forecast.len() >= most_keys() {
                continue;
            }
        }
        // (A key the prefetch, the title or an earlier prediction already has
        // a pending for is moved up without the book: only a key that must be
        // built needs its recipe.)
        let started = make::forecast_start(&key, || {
            let plan = plan.as_mut()?;
            plan.recipe(&key).map(|(shaders, graphics)| make::Pending::new(shaders, graphics))
        });
        if started {
            let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(state) = state.as_mut() {
                state.forecast.insert(key);
            }
            started_line();
        }
    }
}

/// Logs the forecast's first key and every doubling after it, so that a run
/// says it is predicting without a line per key.
fn started_line() {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static STARTED: AtomicU64 = AtomicU64::new(0);
    let n = STARTED.fetch_add(1, Relaxed) + 1;
    if n == 1 || n.is_power_of_two() {
        tracing::info!(
            keys = n,
            "forecast: pipelines a scene is about to draw are started before its draws ask for them (VICTORY_PIPELINE_FORECAST=0: not)"
        );
    }
}

/// The book's index of the pipelines the early list holds; logs once what a
/// forecast may start from.
fn open_plan<'a>(
    dir: &std::path::Path,
    plan: &'a mut Option<known::Plan>,
    told: &mut bool,
) -> Option<&'a mut known::Plan> {
    if !*told {
        *told = true;
        let wanted = library::early_keys();
        *plan = known::Plan::open(dir, &wanted);
        match &*plan {
            Some(open) => tracing::info!(
                pipelines = open.len(),
                early = wanted.len(),
                "forecast: the book says which pipelines share a shader, so a family can be started with it"
            ),
            None => tracing::info!(
                early = wanted.len(),
                "forecast: the book has no pipeline to start a scene from (`VICTORY_PIPELINE_BOOK=1` keeps it); the draw order is still recorded"
            ),
        }
    }
    plan.as_mut()
}

/// Appends `bytes` to the record (opened once, appended).
fn write(dir: &std::path::Path, bytes: &[u8]) {
    let mut file = RECORD_FILE.lock().unwrap_or_else(|e| e.into_inner());
    if file.is_none() {
        let path = dir.join(RECORD);
        let fresh = std::fs::metadata(&path).map_or(true, |m| m.len() == 0);
        if let Ok(mut opened) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            if fresh {
                let _ = opened.write_all(HEADER.as_bytes());
            }
            *file = Some(opened);
        }
    }
    if let Some(file) = file.as_mut() {
        let _ = file.write_all(bytes);
    }
}

/// Writes the record's lines noted since the last flush.
fn flush() {
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if pending.is_empty() {
        return;
    }
    if let Some(dir) = library::folder() {
        write(&dir, &pending);
    }
    pending.clear();
}

/// The shader progress for the window's caption (` | shaders 412/2436, 84 queued`),
/// while a worker has anything to make: the pipelines this run loaded or
/// made, of the set earlier runs drew with, and what is still queued. Nothing
/// while the queue is empty — a number that has stopped is not progress.
pub(crate) fn caption() -> Option<String> {
    use std::sync::atomic::Ordering::Relaxed;
    let waiting = make::waiting();
    if waiting == 0 {
        return None;
    }
    let expected = expected();
    let done = library::LOADED.load(Relaxed) + library::MADE.load(Relaxed);
    if expected == 0 {
        return Some(format!(" | shaders {waiting} queued"));
    }
    Some(format!(" | shaders {done}/{}, {waiting} queued", expected.max(done)))
}

/// The pipelines this run is expected to need: the ones earlier runs drew
/// with, or the record's, whichever is more.
fn expected() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static EARLY: AtomicU64 = AtomicU64::new(0);
    static RECORDED: AtomicU64 = AtomicU64::new(0);
    let mut early = EARLY.load(Relaxed);
    if early == 0 && library::folder().is_some() {
        early = library::early_keys().len() as u64;
        EARLY.store(early, Relaxed);
    }
    let mut recorded = RECORDED.load(Relaxed);
    if recorded == 0 {
        recorded = STATE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(0, |state| state.by_segment.values().map(|keys| keys.len() as u64).sum());
        RECORDED.store(recorded, Relaxed);
    }
    early.max(recorded)
}

/// At the end of a title's run: the last segment's line, the run's, and the
/// record written.
pub(crate) fn finish() {
    let (closed, run, forecast) = {
        let mut guard = state();
        let Some(state) = guard.as_mut() else { return };
        let closed = (state.stats.drew > 0).then(|| (state.segment, state.stats, state.at.elapsed().as_secs()));
        state.run.add(state.stats);
        state.stats = Stats::default();
        (closed, state.run, state.forecast.len() as u64)
    };
    if let Some((segment, stats, secs)) = closed {
        log_segment(segment, stats, secs);
    }
    if run.drew > 0 {
        tracing::info!(
            drew = run.drew,
            made = run.made,
            missed = run.missed,
            nothing_started = run.nothing_started,
            forecast_started = forecast,
            forecast_drawn = run.forecast,
            "draw record: this run first drew {} pipelines: {} made when drawn, {} missed ({} of them nothing had started); the forecast started {} keys, {} of them drawn at a key's first draw",
            run.drew,
            run.made,
            run.missed,
            run.nothing_started,
            forecast,
            run.forecast
        );
    }
    flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "2da2697fafe329e8664b71590f2d5efc";
    const B: &str = "7c40f0aa0d0b5ed1c4a3c0f0f0e0d0c0";
    const C: &str = "91ab3c4d5e6f708192a3b4c5d6e7f809";

    /// A record reads back as its segments in order, and a key drawn again
    /// keeps its newest place.
    #[test]
    fn a_record_reads_back_by_segment() {
        let text = format!("# a header\n1 {A}\n1 {B}\n2 {C}\n1 {B}\n");
        let (segments, place) = parse(&text);
        assert_eq!(segments.get(&1).map(Vec::as_slice), Some(&[A.to_owned(), B.to_owned()][..]));
        assert_eq!(segments.get(&2).map(Vec::as_slice), Some(&[C.to_owned()][..]));
        assert_eq!(place.get(B), Some(&(1, 1)));
        assert_eq!(place.get(C), Some(&(2, 0)));
    }

    /// A key drawn in another segment since belongs to that one alone: the
    /// record is a union of runs, and its older line is not a place.
    #[test]
    fn a_key_belongs_to_its_newest_segment() {
        let text = format!("1 {A}\n1 {B}\n2 {A}\n2 {C}\n");
        let (segments, place) = parse(&text);
        assert_eq!(segments.get(&1).map(Vec::as_slice), Some(&[B.to_owned()][..]));
        assert_eq!(segments.get(&2).map(Vec::as_slice), Some(&[A.to_owned(), C.to_owned()][..]));
        assert_eq!(place.get(A), Some(&(2, 0)));
    }

    /// Lines that are not a segment and a key are left out, not guessed at.
    #[test]
    fn a_torn_line_is_left_out() {
        let text = format!("1 {A}\nnot a line\n1 zz\n2\n3 {C}\n");
        let (segments, _) = parse(&text);
        assert_eq!(segments.get(&1).map(Vec::as_slice), Some(&[A.to_owned()][..]));
        assert_eq!(segments.get(&3).map(Vec::as_slice), Some(&[C.to_owned()][..]));
        assert_eq!(segments.len(), 2);
    }

    /// The window is the keys after a key's place, and stops at its segment.
    #[test]
    fn the_window_stops_at_its_segment() {
        let text = format!("1 {A}\n1 {B}\n2 {C}\n");
        let (by_segment, place) = parse(&text);
        let state = State {
            segment: 1,
            at: Instant::now(),
            stats: Stats::default(),
            run: Stats::default(),
            seen: HashSet::new(),
            forecast: HashSet::new(),
            by_segment,
            place,
        };
        assert_eq!(window_after(&state, A, 64), vec![B.to_owned()], "B, and not the next segment's C");
        assert!(window_after(&state, B, 64).is_empty());
        assert!(window_after(&state, C, 64).is_empty());
    }

    /// A record over its line limit is cut back to its newest lines, and one
    /// under it is left alone.
    #[test]
    fn a_long_record_is_cut_back() {
        let mut text = String::from(HEADER);
        for _ in 0..10 {
            text.push_str(&format!("1 {A}\n"));
        }
        assert!(cut_back(&text, 10).is_none());
        let cut = cut_back(&text, 4).expect("cut");
        assert!(cut.starts_with(HEADER));
        assert_eq!(cut.lines().filter(|line| !line.starts_with('#')).count(), 4);
    }

    /// A key is 32 hex digits: anything else in a record is not one.
    #[test]
    fn only_thirty_two_hex_digits_are_keys() {
        assert!(is_key(A));
        assert!(!is_key("zz"));
        assert!(!is_key(&A[..31]));
    }
}
