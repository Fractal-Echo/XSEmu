//! `gpu.log_failures`: every failing HRESULT a `d3d12_xs` or `xg_xs` entry point or method returns
//! is logged with the slot it was called through and its inputs, once per slot and result, and
//! counted: the count is logged again each time it reaches a power of ten. A site whose failures
//! differ by what failed (a pipeline's program) logs each distinct reason once. On by default while
//! titles are brought up. A call the Core answers by a stated policy instead of the console's own
//! way isn't a failure: it is a note ([`noted`]), logged once and counted apart. Plain Rust.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

static ON: AtomicBool = AtomicBool::new(true);
static SEEN: Mutex<Option<HashMap<(&'static str, i32), u64>>> = Mutex::new(None);
type Reasons = HashSet<(&'static str, i32, String)>;
static REASONS: Mutex<Option<Reasons>> = Mutex::new(None);
static NOTES: Mutex<Option<HashMap<&'static str, u64>>> = Mutex::new(None);

pub fn set_log_failures(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// Passes `hr` back, logging it the first time `site` fails with it.
pub fn failed(hr: i32, site: &'static str, inputs: impl FnOnce() -> String) -> i32 {
    failed_in("d3d12_xs", hr, site, inputs)
}

/// [`failed`] for a site of the console module `module`.
pub fn failed_in(module: &str, hr: i32, site: &'static str, inputs: impl FnOnce() -> String) -> i32 {
    if hr < 0 && ON.load(Ordering::Relaxed) {
        let n = counted(site, hr);
        let _scope = owner_scope(Owner::TitleGraphics);
        if n == 1 {
            eprintln!("xsemu-core: {module}: {site} failed with {:#010x}: {}", hr as u32, inputs());
        } else if power_of_ten(n) {
            eprintln!("xsemu-core: {module}: {site} failed with {:#010x} {n} times", hr as u32);
        }
    }
    hr
}

/// [`failed`] for a site whose failures differ by `why`: each distinct reason is logged the first time it fails
/// with `hr`, and the site's count as [`failed`] counts it.
pub fn failed_each(hr: i32, site: &'static str, why: &str, inputs: impl FnOnce() -> String) -> i32 {
    if hr < 0 && ON.load(Ordering::Relaxed) {
        let n = counted(site, hr);
        let _scope = owner_scope(Owner::TitleGraphics);
        let new = REASONS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).insert((site, hr, why.to_owned()));
        if new {
            eprintln!("xsemu-core: d3d12_xs: {site} failed with {:#010x}: {}", hr as u32, inputs());
        }
        if n > 1 && power_of_ten(n) {
            eprintln!("xsemu-core: d3d12_xs: {site} failed with {:#010x} {n} times", hr as u32);
        }
    }
    hr
}

/// `site` answered by its stated policy (in `site`'s name) rather than the console's own way: logged the first time
/// with `inputs`, then counted.
pub fn noted(site: &'static str, inputs: impl FnOnce() -> String) {
    if ON.load(Ordering::Relaxed) {
        let _scope = owner_scope(Owner::TitleGraphics);
        let mut notes = NOTES.lock().unwrap_or_else(|e| e.into_inner());
        let n = notes.get_or_insert_with(HashMap::new).entry(site).or_insert(0);
        *n += 1;
        if *n == 1 {
            eprintln!("xsemu-core: d3d12_xs: {site}: {}", inputs());
        }
    }
}

/// Every noted site with its count, the most noted first.
pub fn notes() -> Vec<(&'static str, u64)> {
    let _scope = owner_scope(Owner::TitleGraphics);
    let notes = NOTES.lock().unwrap_or_else(|e| e.into_inner());
    let mut all: Vec<_> = notes.iter().flatten().map(|(&site, &n)| (site, n)).collect();
    all.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    all
}

pub fn log_failures() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Every site that failed while logging was on, with its result and count, the most failed first.
pub fn sites() -> Vec<(&'static str, i32, u64)> {
    let _scope = owner_scope(Owner::TitleGraphics);
    let seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let mut all: Vec<_> = seen.iter().flatten().map(|(&(site, hr), &n)| (site, hr, n)).collect();
    all.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(b.0)));
    all
}

/// How many times `site` has failed with `hr` while logging was on.
pub fn count(site: &'static str, hr: i32) -> u64 {
    SEEN.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&(site, hr)).copied()).unwrap_or(0)
}

fn counted(site: &'static str, hr: i32) -> u64 {
    let _scope = owner_scope(Owner::TitleGraphics);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let n = seen.get_or_insert_with(HashMap::new).entry((site, hr)).or_insert(0);
    *n += 1;
    *n
}

fn power_of_ten(mut n: u64) -> bool {
    while n >= 10 && n.is_multiple_of(10) {
        n /= 10;
    }
    n == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_logged_once_per_site_and_result() {
        let mut asked = 0;
        let mut ask = || {
            asked += 1;
            String::new()
        };
        assert_eq!(failed(-1, "test::A", &mut ask), -1);
        assert_eq!(failed(-1, "test::A", &mut ask), -1);
        assert_eq!(failed(-2, "test::A", &mut ask), -2);
        assert_eq!(failed(0, "test::B", &mut ask), 0);
        assert_eq!(failed(1, "test::B", &mut ask), 1);
        assert_eq!(asked, 2, "success never logs; a repeat doesn't");
        assert_eq!((count("test::A", -1), count("test::A", -2), count("test::B", 0)), (2, 1, 0));
        let ours: Vec<_> = sites().into_iter().filter(|s| s.0.starts_with("test::")).collect();
        assert_eq!(ours, [("test::A", -1, 2), ("test::A", -2, 1)], "the most failed first");
        assert!([1, 10, 100, 1000].into_iter().all(power_of_ten));
    }

    #[test]
    fn a_failure_with_a_reason_is_logged_once_per_reason() {
        let mut asked = 0;
        let mut ask = || {
            asked += 1;
            String::new()
        };
        for why in ["a", "b", "a", "b", "c"] {
            assert_eq!(failed_each(-1, "each::C", why, &mut ask), -1);
        }
        assert_eq!(failed_each(0, "each::C", "d", &mut ask), 0);
        assert_eq!(asked, 3, "each reason once; success never");
        assert_eq!(count("each::C", -1), 5);
        assert!(![0, 2, 11, 20, 110].into_iter().any(power_of_ten));
    }

    #[test]
    fn a_note_is_counted_apart_from_failures() {
        let mut asked = 0;
        for _ in 0..3 {
            noted("note::A", || {
                asked += 1;
                String::new()
            });
        }
        assert_eq!(asked, 1, "logged the first time only");
        assert!(notes().contains(&("note::A", 3)));
        assert!(!sites().iter().any(|s| s.0 == "note::A"), "not a failure");
    }
}
