//! A queue's order. Requests complete in any order, but a status, a fence signal or an event
//! fires only once it is submitted and every request enqueued before it has completed. A status
//! gets the first failure, in enqueue order, among the requests since the status before it, else
//! `S_OK`. Requests stay in the queue until `Submit`, or until half the queue is waiting
//! (`auto_submit`). Plain data: the Windows side issues the requests and fires what comes back.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::abi::S_OK;

enum Command<R, W> {
    /// A request and its number; `None` once cancelled before it was submitted.
    Request(u64, Option<R>),
    Wait {
        wait: W,
        status: bool,
    },
}

/// A wait that fired, and the result it carries (a status's; `S_OK` for the others).
#[derive(Debug, PartialEq, Eq)]
pub struct Fired<W> {
    pub wait: W,
    pub hresult: i32,
}

/// What a submit hands on: the requests to start, and the waits that fired already.
pub struct Submitted<R, W> {
    pub requests: Vec<(u64, R)>,
    pub fired: Vec<Fired<W>>,
}

pub struct Ledger<R, W> {
    unsubmitted: VecDeque<Command<R, W>>,
    /// Submitted waits, each with the number of requests enqueued before it.
    waits: VecDeque<(u64, W, bool)>,
    /// Requests enqueued so far: the next request's number.
    requests: u64,
    /// Every request numbered below this has completed.
    done: u64,
    /// Completed requests at or above `done`.
    beyond: BTreeSet<u64>,
    /// Failed requests no status has reported yet, by number.
    failures: BTreeMap<u64, i32>,
    /// Commands enqueued and not yet completed or fired: the slots in use.
    outstanding: usize,
}

impl<R, W> Default for Ledger<R, W> {
    fn default() -> Self {
        Ledger {
            unsubmitted: VecDeque::new(),
            waits: VecDeque::new(),
            requests: 0,
            done: 0,
            beyond: BTreeSet::new(),
            failures: BTreeMap::new(),
            outstanding: 0,
        }
    }
}

impl<R, W> Ledger<R, W> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Slots in use: commands enqueued and not completed or fired.
    pub fn outstanding(&self) -> usize {
        self.outstanding
    }

    /// Commands waiting for a submit.
    pub fn unsubmitted(&self) -> usize {
        self.unsubmitted.len()
    }

    /// Enqueues a request; its number.
    pub fn request(&mut self, request: R) -> u64 {
        let _scope = owner_scope(Owner::Storage);
        let n = self.requests;
        self.requests += 1;
        self.outstanding += 1;
        self.unsubmitted.push_back(Command::Request(n, Some(request)));
        n
    }

    /// Enqueues a wait: a status (which takes the failures since the status before it) or not.
    pub fn wait(&mut self, wait: W, status: bool) {
        let _scope = owner_scope(Owner::Storage);
        self.outstanding += 1;
        self.unsubmitted.push_back(Command::Wait { wait, status });
    }

    /// Cancels the unsubmitted requests `cancel` picks: they complete when submitted, as
    /// successes. The cancelled requests.
    pub fn cancel_unsubmitted(&mut self, cancel: impl Fn(&R) -> bool) -> Vec<R> {
        let _scope = owner_scope(Owner::Storage);
        let mut taken = Vec::new();
        for c in &mut self.unsubmitted {
            if let Command::Request(_, r) = c
                && r.as_ref().is_some_and(&cancel)
            {
                taken.extend(r.take());
            }
        }
        taken
    }

    /// Submits everything enqueued.
    pub fn submit(&mut self) -> Submitted<R, W> {
        let _scope = owner_scope(Owner::Storage);
        let mut requests = Vec::new();
        let mut cancelled = Vec::new();
        let mut before = self.requests - self.unsubmitted.iter().filter(|c| matches!(c, Command::Request(..))).count() as u64;
        for c in self.unsubmitted.drain(..) {
            match c {
                Command::Request(n, Some(r)) => {
                    requests.push((n, r));
                    before += 1;
                }
                Command::Request(n, None) => {
                    cancelled.push(n);
                    before += 1;
                }
                Command::Wait { wait, status } => self.waits.push_back((before, wait, status)),
            }
        }
        let mut fired = Vec::new();
        for n in cancelled {
            fired.extend(self.complete(n, S_OK));
        }
        fired.extend(self.fire());
        Submitted { requests, fired }
    }

    /// Records that request `n` completed with `hresult` (`S_OK` for a success or a cancellation);
    /// the waits that fire now, in order.
    pub fn complete(&mut self, n: u64, hresult: i32) -> Vec<Fired<W>> {
        let _scope = owner_scope(Owner::Storage);
        debug_assert!(n >= self.done && n < self.requests && !self.beyond.contains(&n), "request {n} completes once");
        self.outstanding -= 1;
        if hresult < 0 {
            self.failures.insert(n, hresult);
        }
        self.beyond.insert(n);
        while self.beyond.remove(&self.done) {
            self.done += 1;
        }
        self.fire()
    }

    fn fire(&mut self) -> Vec<Fired<W>> {
        let mut fired = Vec::new();
        while self.waits.front().is_some_and(|w| w.0 <= self.done) {
            let (before, wait, status) = self.waits.pop_front().expect("a front");
            self.outstanding -= 1;
            let hresult = if status {
                let first = self.failures.range(..before).next().map(|(_, &e)| e);
                self.failures = self.failures.split_off(&before);
                first.unwrap_or(S_OK)
            } else {
                S_OK
            };
            fired.push(Fired { wait, hresult });
        }
        fired
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAIL: i32 = 0x8924_0007_u32 as i32;
    const FAIL2: i32 = 0x8924_0032_u32 as i32;

    #[test]
    fn a_wait_fires_once_submitted_and_every_request_before_it_completed() {
        let mut l: Ledger<&str, &str> = Ledger::new();
        let a = l.request("a");
        let b = l.request("b");
        l.wait("status", true);
        let c = l.request("c");
        l.wait("fence", false);
        assert_eq!((l.outstanding(), l.unsubmitted()), (5, 5));
        let s = l.submit();
        assert_eq!(s.requests, [(a, "a"), (b, "b"), (c, "c")]);
        assert!(s.fired.is_empty());
        assert!(l.complete(b, S_OK).is_empty(), "a is still running");
        assert!(l.complete(c, S_OK).is_empty());
        assert_eq!(l.complete(a, S_OK), [Fired { wait: "status", hresult: S_OK }, Fired { wait: "fence", hresult: S_OK }]);
        assert_eq!(l.outstanding(), 0);
    }

    #[test]
    fn nothing_fires_before_submit() {
        let mut l: Ledger<(), &str> = Ledger::new();
        l.wait("status", true);
        assert_eq!(l.outstanding(), 1);
        assert_eq!(l.submit().fired, [Fired { wait: "status", hresult: S_OK }]);
    }

    #[test]
    fn a_status_takes_the_first_failure_in_enqueue_order_since_the_status_before() {
        let mut l: Ledger<(), u32> = Ledger::new();
        let a = l.request(());
        let b = l.request(());
        l.wait(1, true);
        let c = l.request(());
        l.wait(2, false);
        l.wait(3, true);
        l.wait(4, true);
        let _ = l.submit();
        assert!(l.complete(b, FAIL2).is_empty());
        assert_eq!(l.complete(a, FAIL), [Fired { wait: 1, hresult: FAIL }], "a was enqueued first");
        assert_eq!(
            l.complete(c, S_OK),
            [Fired { wait: 2, hresult: S_OK }, Fired { wait: 3, hresult: S_OK }, Fired { wait: 4, hresult: S_OK }],
            "a status reports only failures since the status before it"
        );
    }

    #[test]
    fn a_fence_leaves_failures_for_the_next_status() {
        let mut l: Ledger<(), u32> = Ledger::new();
        let a = l.request(());
        l.wait(1, false);
        l.wait(2, true);
        let _ = l.submit();
        assert_eq!(l.complete(a, FAIL), [Fired { wait: 1, hresult: S_OK }, Fired { wait: 2, hresult: FAIL }]);
    }

    #[test]
    fn requests_cancelled_before_submit_complete_as_successes() {
        let mut l: Ledger<u64, u32> = Ledger::new();
        l.request(7);
        let keep = l.request(8);
        l.wait(1, true);
        assert_eq!(l.cancel_unsubmitted(|&tag| tag == 7), [7]);
        let s = l.submit();
        assert_eq!(s.requests, [(keep, 8)]);
        assert!(s.fired.is_empty());
        assert_eq!(l.complete(keep, S_OK), [Fired { wait: 1, hresult: S_OK }]);
    }

    #[test]
    fn submits_in_batches_keep_numbering() {
        let mut l: Ledger<(), u32> = Ledger::new();
        let a = l.request(());
        let first = l.submit();
        assert_eq!(first.requests.len(), 1);
        let b = l.request(());
        l.wait(1, true);
        let second = l.submit();
        assert_eq!(second.requests, [(b, ())]);
        assert!(l.complete(b, S_OK).is_empty(), "a, enqueued before the status, is still running");
        assert_eq!(l.complete(a, S_OK), [Fired { wait: 1, hresult: S_OK }]);
    }
}
