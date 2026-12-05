//! `gpu.cpu_times` (diagnostics, off by default): the CPU time the title's own threads spend inside the Core's
//! D3D12.X entry points, by kind of call: recording draws and dispatches (with the binding they resolve),
//! `ExecuteIndirect`, setting pipelines and root arguments, barriers, copies and clears, `ExecuteCommandLists` with
//! the descriptor sync and texture fills it runs, page remaps and presents. Only the outermost entry on a thread is
//! timed, so an `ExecuteIndirect` that records draws counts once. `gpu.activity`'s thread logs each kind's calls, time,
//! time a call and longest call every 10 seconds, so the per-call cost of the translation is a number, not a guess.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

static ON: AtomicBool = AtomicBool::new(false);

pub fn set_on(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    Draw,
    Dispatch,
    Indirect,
    Pipeline,
    RootArgs,
    Barrier,
    Copy,
    Clear,
    Submit,
    Remap,
    Present,
}

const CALLS: usize = Call::Present as usize + 1;
const NAMES: [&str; CALLS] = [
    "draws",
    "dispatches",
    "ExecuteIndirect",
    "pipeline sets",
    "root arguments",
    "barriers",
    "copies",
    "clears",
    "ExecuteCommandLists",
    "page remaps",
    "presents",
];

struct Sums {
    calls: [AtomicU64; CALLS],
    ns: [AtomicU64; CALLS],
    longest_ns: [AtomicU64; CALLS],
}

static SUMS: Sums = Sums {
    calls: [const { AtomicU64::new(0) }; CALLS],
    ns: [const { AtomicU64::new(0) }; CALLS],
    longest_ns: [const { AtomicU64::new(0) }; CALLS],
};

thread_local! {
    static INSIDE: Cell<bool> = const { Cell::new(false) };
}

/// Times the call until dropped, while `gpu.cpu_times` is on and no outer entry on this thread is being timed.
#[must_use = "the call is timed until the guard drops"]
pub struct Timed(Option<(Call, Instant)>);

pub fn time(call: Call) -> Timed {
    if !on() || INSIDE.with(|i| i.replace(true)) {
        return Timed(None);
    }
    Timed(Some((call, Instant::now())))
}

impl Drop for Timed {
    fn drop(&mut self) {
        if let Some((call, start)) = self.0 {
            add(call, start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64);
            INSIDE.with(|i| i.set(false));
        }
    }
}

fn add(call: Call, ns: u64) {
    let k = call as usize;
    SUMS.calls[k].fetch_add(1, Ordering::Relaxed);
    SUMS.ns[k].fetch_add(ns, Ordering::Relaxed);
    SUMS.longest_ns[k].fetch_max(ns, Ordering::Relaxed);
}

/// The line for the calls since the last one: each kind's calls, milliseconds, microseconds a call and longest call,
/// most time first. None while off or with no calls.
pub fn take_line() -> Option<String> {
    if !on() {
        return None;
    }
    let taken: [(u64, u64, u64); CALLS] = std::array::from_fn(|k| {
        (SUMS.calls[k].swap(0, Ordering::Relaxed), SUMS.ns[k].swap(0, Ordering::Relaxed), SUMS.longest_ns[k].swap(0, Ordering::Relaxed))
    });
    line(&taken)
}

fn line(taken: &[(u64, u64, u64); CALLS]) -> Option<String> {
    let mut kinds: Vec<usize> = (0..CALLS).filter(|&k| taken[k].0 > 0).collect();
    if kinds.is_empty() {
        return None;
    }
    kinds.sort_by(|&a, &b| taken[b].1.cmp(&taken[a].1).then(a.cmp(&b)));
    let calls: u64 = taken.iter().map(|t| t.0).sum();
    let ns: u64 = taken.iter().map(|t| t.1).sum();
    let named: Vec<String> = kinds
        .iter()
        .map(|&k| {
            let (n, ns, longest) = taken[k];
            format!(
                "{} {n} in {:.1} ms ({:.2} us a call, longest {:.2} ms)",
                NAMES[k],
                ns as f64 / 1e6,
                ns as f64 / 1e3 / n as f64,
                longest as f64 / 1e6
            )
        })
        .collect();
    Some(format!("{calls} calls in {:.1} ms on the title's threads; {}", ns as f64 / 1e6, named.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_names_each_kind_most_time_first_with_its_cost_a_call() {
        let mut taken = [(0, 0, 0); CALLS];
        taken[Call::Draw as usize] = (4, 8_000, 3_000);
        taken[Call::Submit as usize] = (2, 3_000_000, 2_500_000);
        let line = line(&taken).unwrap();
        assert_eq!(
            line,
            "6 calls in 3.0 ms on the title's threads; ExecuteCommandLists 2 in 3.0 ms (1500.00 us a call, longest 2.50 ms); draws 4 in 0.0 ms (2.00 us a call, longest 0.00 ms)"
        );
        assert_eq!(super::line(&[(0, 0, 0); CALLS]), None);
    }

    #[test]
    fn only_the_outermost_entry_on_a_thread_is_timed() {
        xsemu_telemetry::thread::spawn("cpu_times test", xsemu_telemetry::thread::Role::Other, || {
            set_on(true);
            let before = SUMS.calls[Call::Indirect as usize].load(Ordering::Relaxed);
            let draws = SUMS.calls[Call::Clear as usize].load(Ordering::Relaxed);
            {
                let _outer = time(Call::Indirect);
                let inner = time(Call::Clear);
                assert!(inner.0.is_none());
            }
            assert_eq!(SUMS.calls[Call::Indirect as usize].load(Ordering::Relaxed), before + 1);
            assert_eq!(SUMS.calls[Call::Clear as usize].load(Ordering::Relaxed), draws);
            let again = time(Call::Clear);
            assert!(again.0.is_some());
        })
        .expect("a test thread")
        .join()
        .unwrap();
    }
}
