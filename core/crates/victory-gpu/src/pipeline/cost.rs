//! What each host pipeline cost to make, and where a run's time went: the
//! translation, the library's load and the driver's compile, per key, kept
//! beside the library between runs (`pipeline-costs.txt`).
//!
//! `slow-pipelines.txt` says which pipelines took over a second and the
//! library's trail says, per pipeline, whether it was loaded or made; neither
//! splits that second into our translator and the driver's compiler, and the
//! trail is a ring in memory that a crash ends. This keeps the split, per
//! key, and one summary line per run, so that "a second run compiles
//! nothing" is a line to read rather than a guess:
//!
//! ```text
//! shader run 4: 1,903 loaded, 0 made, 2 translated; 41 ms loading,
//!   0 ms making; 0 ms waited on the title's threads, 0 draws dropped
//! ```
//!
//! `VICTORY_SHADER_GATE=1` turns the end of the run into `SHADER GATE: PASS`
//! when nothing was compiled and `SHADER GATE: FAIL` (an error line) when
//! something was, which is what the two-run check on a PC greps for.
//!
//! A translation made outside a pipeline build — the title's own thread on a
//! first draw — is counted apart (`inline`), because it is spent inside a
//! frame that no wait budget covers.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// A load from the library that takes this long gets a line of its own: a
/// warm run must not write thousands of lines about its fast ones.
const SLOW_LOAD_MS: u32 = 50;

const COSTS_FILE: &str = "pipeline-costs.txt";
const RUNS_FILE: &str = "pipeline-runs.txt";

/// What one pipeline cost: whether the library had it, and of what was left
/// over, how much was our translation and how much was the driver's compiler.
#[derive(Clone, Copy, Default)]
struct Cost {
    loaded: bool,
    translate_ms: u32,
    load_ms: u32,
    make_ms: u32,
    dxil: u64,
}

impl Cost {
    fn total_ms(self) -> u64 {
        u64::from(self.translate_ms) + u64::from(self.load_ms) + u64::from(self.make_ms)
    }

    /// `key loaded translate_ms load_ms make_ms dxil_bytes`
    fn line(self, key: &str) -> String {
        format!(
            "{key} {} {} {} {} {}",
            u8::from(self.loaded),
            self.translate_ms,
            self.load_ms,
            self.make_ms,
            self.dxil
        )
    }

    fn parse(key: &str, rest: &str) -> Option<(String, Cost)> {
        let mut words = rest.split(' ');
        let loaded = words.next()? == "1";
        let translate_ms = words.next()?.parse().ok()?;
        let load_ms = words.next()?.parse().ok()?;
        let make_ms = words.next()?.parse().ok()?;
        let dxil = words.next()?.parse().ok()?;
        Some((
            key.to_owned(),
            Cost {
                loaded,
                translate_ms,
                load_ms,
                make_ms,
                dxil,
            },
        ))
    }
}

/// A pipeline being built on this thread: what the library answered, and the
/// translations it had to make. Reset by [`begin_build`], taken by [`note`].
#[derive(Clone, Copy)]
struct Building {
    active: bool,
    loaded: bool,
    load_ms: u32,
    make_ms: u32,
    translate_ms: u32,
}

const IDLE: Building = Building {
    active: false,
    loaded: false,
    load_ms: 0,
    make_ms: 0,
    translate_ms: 0,
};

thread_local! {
    static BUILDING: Cell<Building> = const { Cell::new(IDLE) };
}

static FOLDER: OnceLock<PathBuf> = OnceLock::new();
static COSTS: Mutex<Option<BTreeMap<String, Cost>>> = Mutex::new(None);

/// The run's counters, since the start.
static RUN: AtomicU32 = AtomicU32::new(0);
static LOADED: AtomicU64 = AtomicU64::new(0);
static MADE: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static LOAD_MS: AtomicU64 = AtomicU64::new(0);
static MAKE_MS: AtomicU64 = AtomicU64::new(0);
static TRANSLATIONS: AtomicU64 = AtomicU64::new(0);
static TRANSLATE_MS: AtomicU64 = AtomicU64::new(0);
static BUILT_TRANSLATE_MS: AtomicU64 = AtomicU64::new(0);
static WAITED_MS: AtomicU64 = AtomicU64::new(0);
static DROPS: AtomicU64 = AtomicU64::new(0);
/// The longest a pipeline took and its key, together: two workers may pass
/// a comparison at once, and the key must be the one the time belongs to.
static WORST: Mutex<(u64, String)> = Mutex::new((0, String::new()));
/// Builds begun, so that the end of a run can tell a compile still in flight
/// from one that never happened.
static STARTED: AtomicU64 = AtomicU64::new(0);

/// Keeps the cost record in `dir` from now on (the library's folder).
pub(crate) fn use_folder(dir: PathBuf) {
    let _ = FOLDER.set(dir);
}

fn folder() -> Option<&'static PathBuf> {
    FOLDER.get()
}

fn costs() -> MutexGuard<'static, Option<BTreeMap<String, Cost>>> {
    let mut costs = COSTS.lock().unwrap_or_else(|e| e.into_inner());
    if costs.is_none() {
        let listed = folder()
            .and_then(|d| std::fs::read_to_string(d.join(COSTS_FILE)).ok())
            .unwrap_or_default();
        let mut map = BTreeMap::new();
        for line in listed.lines() {
            let Some((key, rest)) = line.split_once(' ') else { continue };
            if let Some((key, cost)) = Cost::parse(key, rest) {
                map.insert(key, cost);
            }
        }
        *costs = Some(map);
    }
    costs
}

/// Number this run, so that a log says which of the two runs of the check it
/// is (0 when the folder is not writable: the rest still works).
pub(crate) fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Some(dir) = folder() else { return };
        let filed = dir.join(RUNS_FILE);
        let runs = std::fs::read_to_string(&filed)
            .ok()
            .and_then(|t| t.trim().parse::<u32>().ok())
            .unwrap_or(0);
        let run = runs.saturating_add(1);
        let _ = crate::pipeline::library::write_atomically(&filed, run.to_string().as_bytes());
        RUN.store(run, Ordering::Relaxed);
        tracing::info!(
            run,
            folder = %dir.display(),
            gate = gate(),
            "shader costs: this run's translations, loads and driver compiles are kept here"
        );
    });
}

pub(crate) fn run() -> u32 {
    RUN.load(Ordering::Relaxed)
}

/// A pipeline build begins on this thread.
pub(crate) fn begin_build() {
    STARTED.fetch_add(1, Ordering::Relaxed);
    BUILDING.with(|b| b.set(Building { active: true, ..IDLE }));
}

/// The library had the pipeline: `load_ms` to get it out.
pub(crate) fn loaded_in(load_ms: u32) {
    BUILDING.with(|b| b.set(Building { loaded: true, load_ms, ..b.get() }));
}

/// The driver compiled the pipeline: `load_ms` spent on the library's miss,
/// `make_ms` on the compile.
pub(crate) fn made_in(load_ms: u32, make_ms: u32) {
    BUILDING.with(|b| {
        b.set(Building {
            make_ms,
            load_ms,
            ..b.get()
        })
    });
}

/// A translation was made, on this thread or another.
pub(crate) fn translated(ms: u32) {
    TRANSLATIONS.fetch_add(1, Ordering::Relaxed);
    TRANSLATE_MS.fetch_add(u64::from(ms), Ordering::Relaxed);
    BUILDING.with(|b| {
        let mut building = b.get();
        building.translate_ms = building.translate_ms.saturating_add(ms);
        b.set(building);
    });
}

/// The build on this thread ended: count it, and keep its split if it was a
/// compile (or a load worth looking at), `dxil` being what the stages hold.
pub(crate) fn note(key: &str, dxil: u64, built: bool) {
    let building = BUILDING.with(|b| b.replace(IDLE));
    if !building.active {
        return;
    }
    // However this build ended: a translation made while it ran is not one a
    // title thread made inside a frame, whether the library loaded the
    // pipeline, the driver compiled it or the build failed.
    BUILT_TRANSLATE_MS.fetch_add(u64::from(building.translate_ms), Ordering::Relaxed);
    if !built {
        FAILED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let cost = Cost {
        loaded: building.loaded,
        translate_ms: building.translate_ms,
        load_ms: building.load_ms,
        make_ms: building.make_ms,
        dxil,
    };
    if building.loaded {
        LOADED.fetch_add(1, Ordering::Relaxed);
        LOAD_MS.fetch_add(u64::from(building.load_ms), Ordering::Relaxed);
    } else {
        MADE.fetch_add(1, Ordering::Relaxed);
        MAKE_MS.fetch_add(u64::from(building.make_ms), Ordering::Relaxed);
        let total = cost.total_ms();
        if total > 0 {
            let mut worst = WORST.lock().unwrap_or_else(|e| e.into_inner());
            if total > worst.0 {
                *worst = (total, key.to_owned());
            }
        }
    }
    let mut listed = costs();
    let map = listed.get_or_insert_default();
    // A pipeline the library holds is a load of milliseconds the next time,
    // even though this build compiled it: a store that took (this build's own,
    // or the one before, [`stored`]) leaves what the compile cost in the line
    // and stops the key being a giant to hold for a loading screen.
    let cost = Cost { loaded: building.loaded || map.get(key).is_some_and(|cost| cost.loaded), ..cost };
    // A compile is always worth a line; a load is when the record already
    // holds the key (it stops being a compile) or the load itself was slow.
    if !building.loaded || cost.load_ms >= SLOW_LOAD_MS || map.contains_key(key) {
        map.insert(key.to_owned(), cost);
    }
}

/// A duration as whole milliseconds, for the record.
pub(crate) fn ms(d: Duration) -> u32 {
    d.as_millis().min(u128::from(u32::MAX)) as u32
}

/// What the driver last took to compile the pipeline with this key, in ms
/// (0: never compiled here, or unknown).
pub(crate) fn make_ms(key: &str) -> u32 {
    costs().as_ref().and_then(|map| map.get(key)).map_or(0, |cost| cost.make_ms)
}

/// The library was given the pipeline with this key: recorded as loaded, so
/// that a run does not take a load of milliseconds for a compile of seconds
/// because of what the compile once cost. The compile stays in the line (the
/// warm-up lists and the giant hold read it), only `loaded` changes.
pub(crate) fn stored(key: &str) {
    let mut costs = costs();
    let Some(map) = costs.as_mut() else { return };
    map.entry(key.to_owned()).or_default().loaded = true;
}

/// Whether the library had the pipeline with this key the last time it was
/// built: the next build is a load of milliseconds, not a compile of seconds,
/// whatever the slow list says of the compile it once took.
pub(crate) fn loaded(key: &str) -> bool {
    costs().as_ref().and_then(|map| map.get(key)).is_some_and(|cost| cost.loaded)
}

/// A title thread waited `d` for a pipeline, in a frame.
pub(crate) fn waited(d: Duration) {
    WAITED_MS.fetch_add(d.as_millis() as u64, Ordering::Relaxed);
}

/// A draw was dropped because its pipeline was not made in time.
pub(crate) fn dropped() {
    DROPS.fetch_add(1, Ordering::Relaxed);
}

/// Writes the record beside the library. Whole, atomically: a reader sees
/// the last save or this one.
pub(crate) fn save() {
    let Some(dir) = folder() else { return };
    let mut lines = String::new();
    for (key, cost) in costs().iter().flatten() {
        lines.push_str(&cost.line(key));
        lines.push('\n');
    }
    if let Err(e) = crate::pipeline::library::write_atomically(&dir.join(COSTS_FILE), lines.as_bytes()) {
        tracing::warn!(error = %e, "shader costs not written");
    }
}

/// The run's summary, and at its end the gate: `end` also decides whether
/// anything was compiled in a run that must not have been.
pub(crate) fn log(end: bool) {
    let [loaded, made, failed] = [&LOADED, &MADE, &FAILED].map(|c| c.load(Ordering::Relaxed));
    if !end && loaded + made + failed == 0 {
        return;
    }
    let [load_ms, make_ms, translate_ms, built_ms, waited_ms] =
        [&LOAD_MS, &MAKE_MS, &TRANSLATE_MS, &BUILT_TRANSLATE_MS, &WAITED_MS].map(|c| c.load(Ordering::Relaxed));
    let inline = translate_ms.saturating_sub(built_ms);
    let translated = TRANSLATIONS.load(Ordering::Relaxed);
    let drops = DROPS.load(Ordering::Relaxed);
    let (worst, worst_key) = {
        let worst = WORST.lock().unwrap_or_else(|e| e.into_inner());
        (worst.0, worst.1.clone())
    };
    let run = run();
    tracing::info!(
        run,
        loaded,
        made,
        failed,
        translated,
        translate_ms,
        inline_translate_ms = inline,
        load_ms,
        make_ms,
        waited_ms,
        drops,
        worst_ms = worst,
        worst_key = %worst_key,
        "shader run: {} loaded, {} made, {} translated ({} ms of it outside a build), {} ms loading, {} ms making, {} ms waited, {} draws dropped",
        loaded,
        made,
        translated,
        inline,
        load_ms,
        make_ms,
        waited_ms,
        drops
    );
    if !end {
        return;
    }
    if !gate() {
        return;
    }
    // The workers are not joined when a run ends: a build begun and not yet
    // noted may have compiled something, so the gate cannot pass on it.
    let started = STARTED.load(Ordering::Relaxed);
    let noted = loaded + made + failed;
    if made == 0 && started > noted {
        tracing::error!(
            run,
            in_flight = started - noted,
            "SHADER GATE: INCOMPLETE, {} builds were still running at the end of the run; nothing they compiled is counted",
            started - noted
        );
    } else if made == 0 {
        tracing::info!(run, loaded, "SHADER GATE: PASS, nothing compiled this run");
    } else {
        tracing::error!(
            run,
            made,
            "SHADER GATE: FAIL, a run that should have compiled nothing compiled {} pipelines (worst {} ms, {})",
            made,
            worst,
            worst_key
        );
    }
}

/// `VICTORY_SHADER_GATE=1`: the end of the run says whether it compiled
/// anything ([The gate](self)).
fn gate() -> bool {
    crate::asked_for!("VICTORY_SHADER_GATE")
}

/// At the end of a title's run: the summary, the gate, and the record.
pub(crate) fn finish() {
    log(true);
    save();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line reads back as what was written.
    #[test]
    fn a_cost_reads_back() {
        let cost = Cost {
            loaded: false,
            translate_ms: 12,
            load_ms: 3,
            make_ms: 1832,
            dxil: 73_654,
        };
        let line = cost.line("abcdef0123456789abcdef0123456789");
        let (key, rest) = line.split_once(' ').unwrap();
        let (key, read) = Cost::parse(key, rest).unwrap();
        assert_eq!(key, "abcdef0123456789abcdef0123456789");
        assert_eq!(read.total_ms(), 1847);
        assert_eq!(read.dxil, 73_654);
        assert!(!read.loaded);
    }

    /// The record keeps a compile and drops what is loaded for good.
    #[test]
    fn a_loaded_cost_replaces_a_made_one() {
        let mut map = BTreeMap::new();
        map.insert(
            "k".to_owned(),
            Cost {
                make_ms: 900,
                ..Cost::default()
            },
        );
        assert_eq!(map.get("k").map(|c| c.make_ms), Some(900));
        map.insert(
            "k".to_owned(),
            Cost {
                loaded: true,
                load_ms: 2,
                ..Cost::default()
            },
        );
        assert_eq!(map.get("k").map(|c| c.loaded), Some(true));
    }
}
