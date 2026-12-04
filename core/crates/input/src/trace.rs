//! The input trace (setting `input.trace`, off by default): each distinct kind of call a title
//! makes on the Core's GameInput, and of callback the Core makes with the script's devices, logged
//! the first time and at every power of ten, so one run shows how a title finds its devices and
//! reads them. Diagnostics only.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

static ON: AtomicBool = AtomicBool::new(false);
static SEEN: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

/// Turns the trace on or off, before the title starts.
pub fn set(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Counts one call, described by `what` (made only while the trace is on); the count, when it is
/// one to log.
pub fn call(what: impl FnOnce() -> String) -> Option<(String, u64)> {
    if !on() {
        return None;
    }
    let what = what();
    let n = {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        match seen.iter_mut().find(|(w, _)| *w == what) {
            Some((_, n)) => {
                *n += 1;
                *n
            }
            None => {
                seen.push((what.clone(), 1));
                1
            }
        }
    };
    let logged = n.checked_ilog10().is_some_and(|p| 10u64.pow(p) == n);
    if logged {
        eprintln!("xsemu-core: input trace: {what} x{n}");
    }
    logged.then_some((what, n))
}

/// Every kind of call so far, with its count, in the order first seen.
pub fn calls() -> Vec<(String, u64)> {
    SEEN.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_of_call_is_logged_first_and_at_powers_of_ten() {
        assert_eq!(call(|| unreachable!("not made while off")), None);
        set(true);
        let logged: Vec<u64> = (0..120).filter_map(|_| call(|| "test: GetCurrentReading kind 0x10".into()).map(|(_, n)| n)).collect();
        assert_eq!(logged, [1, 10, 100]);
        assert_eq!(call(|| "test: GetNextReading".into()), Some(("test: GetNextReading".into(), 1)));
        let ours: Vec<(String, u64)> = calls().into_iter().filter(|(w, _)| w.starts_with("test:")).collect();
        assert_eq!(
            ours,
            [("test: GetCurrentReading kind 0x10".to_string(), 120), ("test: GetNextReading".to_string(), 1)],
            "in the order first seen"
        );
        set(false);
    }
}
