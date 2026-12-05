//! Address ranges whose mapping is being changed. The thread changing a mapping holds a span over the addresses
//! while it changes them; a fault handler that reads the mapping does so only outside every span, and a fault inside
//! one waits for it to end. So a fault never waits on the lock the changer holds for a whole batch of changes, only on
//! the change to its own address.

use std::sync::{Condvar, Mutex, RwLock};
use std::time::Duration;

#[derive(Default)]
struct List {
    next: u64,
    /// Each held span's ranges, `[start, end)`, by its token.
    held: Vec<(u64, Vec<(u64, u64)>)>,
}

impl List {
    fn covers(&self, at: u64) -> bool {
        self.held.iter().any(|(_, ranges)| ranges.iter().any(|&(start, end)| start <= at && at < end))
    }
}

pub struct Spans {
    list: RwLock<List>,
    /// How many spans have ended, for a waiter to see one end.
    ended: Mutex<u64>,
    signal: Condvar,
}

/// A span, held until dropped.
#[must_use = "dropping a Held ends its span at once"]
pub struct Held<'a> {
    spans: &'a Spans,
    token: u64,
}

impl Spans {
    pub const fn new() -> Spans {
        Spans { list: RwLock::new(List { next: 0, held: Vec::new() }), ended: Mutex::new(0), signal: Condvar::new() }
    }

    /// Holds `ranges` (`[start, end)` each) until the result drops. Waits for the readers inside [`Spans::outside`]
    /// to finish first, so none of them reads a mapping the caller is about to change.
    pub fn hold(&self, ranges: Vec<(u64, u64)>) -> Held<'_> {
        let mut list = self.list.write().unwrap_or_else(|e| e.into_inner());
        let token = list.next;
        list.next += 1;
        list.held.push((token, ranges));
        Held { spans: self, token }
    }

    /// Runs `read` once no span covers `at`, with none able to start until it returns; waits while one does.
    pub fn outside<R>(&self, at: u64, read: impl FnOnce() -> R) -> R {
        loop {
            let list = self.list.read().unwrap_or_else(|e| e.into_inner());
            if !list.covers(at) {
                return read();
            }
            let seen = *self.ended.lock().unwrap_or_else(|e| e.into_inner());
            drop(list);
            let mut ended = self.ended.lock().unwrap_or_else(|e| e.into_inner());
            while *ended == seen {
                let (now, waited) = self.signal.wait_timeout(ended, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner());
                ended = now;
                if waited.timed_out() {
                    break;
                }
            }
        }
    }

    /// Whether a span covers `at`.
    #[cfg(test)]
    pub fn covers(&self, at: u64) -> bool {
        self.list.read().unwrap_or_else(|e| e.into_inner()).covers(at)
    }
}

impl Default for Spans {
    fn default() -> Spans {
        Spans::new()
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut list = self.spans.list.write().unwrap_or_else(|e| e.into_inner());
        list.held.retain(|(token, _)| *token != self.token);
        drop(list);
        *self.spans.ended.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.spans.signal.notify_all();
    }
}

/// `[at, at + len)` ranges merged where they touch, from ranges in any order.
pub fn merged(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match out.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    use super::*;

    #[test]
    fn a_read_outside_every_span_runs_at_once_and_one_inside_waits_for_its_span_to_end() {
        let spans: &'static Spans = Box::leak(Box::new(Spans::new()));
        let held = spans.hold(vec![(0x1_0000, 0x3_0000)]);
        assert!(spans.covers(0x2_0000));
        assert!(!spans.covers(0x3_0000), "the end is outside");
        assert_eq!(spans.outside(0x4_0000, || 7), 7, "an address no span covers reads at once");
        let done = Arc::new(AtomicBool::new(false));
        let waiter = {
            let done = done.clone();
            std::thread::spawn(move || {
                spans.outside(0x1_8000, || done.store(true, Ordering::SeqCst));
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(!done.load(Ordering::SeqCst), "a read inside the span waits");
        let other = spans.hold(vec![(0x9_0000, 0xa_0000)]);
        std::thread::sleep(Duration::from_millis(100));
        assert!(!done.load(Ordering::SeqCst), "another span ending or starting doesn't let it through");
        let started = Instant::now();
        drop(held);
        waiter.join().unwrap();
        assert!(done.load(Ordering::SeqCst));
        assert!(started.elapsed() < Duration::from_secs(1), "it reads as soon as its span ends");
        assert!(spans.covers(0x9_8000));
        drop(other);
        assert!(!spans.covers(0x9_8000));
    }

    #[test]
    fn a_span_waits_for_the_reads_already_inside() {
        let spans: &'static Spans = Box::leak(Box::new(Spans::new()));
        let inside = Arc::new(AtomicBool::new(false));
        let reader = {
            let inside = inside.clone();
            std::thread::spawn(move || {
                spans.outside(0x1_0000, || {
                    inside.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(200));
                    inside.store(false, Ordering::SeqCst);
                })
            })
        };
        while !inside.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        let held = spans.hold(vec![(0x1_0000, 0x2_0000)]);
        assert!(!inside.load(Ordering::SeqCst), "the span starts only once the read inside is done");
        drop(held);
        reader.join().unwrap();
    }

    #[test]
    fn ranges_merge_where_they_touch() {
        assert_eq!(merged(vec![(5, 6), (0, 2), (2, 3), (1, 2), (8, 9)]), vec![(0, 3), (5, 6), (8, 9)]);
        assert_eq!(merged(Vec::new()), Vec::new());
    }
}
