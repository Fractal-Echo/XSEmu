//! Write tracking for title memory the OS's write watch can't see. `GetWriteWatch` only covers
//! private `VirtualAlloc` memory, and title memory is views of pagefile sections
//! ([`crate::sections`]). So a consumer arms the ranges it wants watched: each writable page of
//! them becomes read-only, keeping its other bits (a guard page stays one, the cache mode stays).
//! The first write to an armed page faults, and the handler records the page, gives it its write
//! access back and resumes the write. [`take_written`] hands the written pages over and arms them
//! again. A write that faults isn't on an armed page, or wasn't a write, goes on to the next
//! handler, so the crash handler still sees every real access violation.
//!
//! The handler catches writes from every thread, the Core's own included. A write the OS makes
//! from the kernel (`ReadFile` into an armed page) doesn't fault: it fails. The Core's own
//! such writers hold a [`writing`] guard across the write: the range counts as written, gets its
//! write access back, and isn't handed over or armed again until the guard drops; the kernel's
//! `ReadFile` stand-ins do the same for the title's own reads. Memory committed on use
//! ([`crate::commit`]) is committed before it is armed or written that way. The kernel's `VirtualProtect` goes
//! through [`virtual_protect`], which keeps a page armed through the title's own protection
//! changes and tells the title its own protection, as [`title_view`] does for queries. Mapping or
//! unmapping a view counts its pages written ([`replaced`]).
//!
//! A page the OS won't make read-only (memory the GPU driver holds open as a heap refuses protection
//! changes) is watched by its bytes instead: [`take_written`] hands it over when a digest of them
//! differs from the one taken last time.
//!
//! One memory can be mapped at several addresses (a physical page and its aliases). xmem says
//! which 64 KiB page holds which memory ([`mapped`], [`unmapped`]), and while any address of a
//! memory is watched, every other address of it is armed too, as a shadow nobody takes from: a
//! write through any of them counts as written at every watched one.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::protect::PAGE;

const P: u64 = PAGE as u64;

/// What tracking costs, for the overlay and the log.
pub struct Stats {
    /// First writes taken as faults.
    pub faults: AtomicU64,
    /// Time spent in those faults.
    pub fault_ns: AtomicU64,
    /// Pages currently armed (read-only, waiting for their first write).
    pub armed: AtomicU64,
    /// Pages currently written and not yet taken.
    pub written: AtomicU64,
    /// Pages watched, in any state.
    pub watched: AtomicU64,
    /// Watched pages the OS won't make read-only, watched by their bytes.
    pub compared: AtomicU64,
    /// Watched pages the OS won't make read-only, watched by its record of their writes.
    pub logged: AtomicU64,
    /// Whether the two below are counted: diagnostics, off until the activity log turns them on.
    pub detail: AtomicBool,
    /// Those pages' bytes read and digested to see whether they changed.
    pub digests: AtomicU64,
    /// Time spent taking written pages, digests included.
    pub take_ns: AtomicU64,
}

pub static STATS: Stats = Stats {
    faults: AtomicU64::new(0),
    fault_ns: AtomicU64::new(0),
    armed: AtomicU64::new(0),
    written: AtomicU64::new(0),
    watched: AtomicU64::new(0),
    compared: AtomicU64::new(0),
    logged: AtomicU64::new(0),
    detail: AtomicBool::new(false),
    digests: AtomicU64::new(0),
    take_ns: AtomicU64::new(0),
};

/// What the OS says of a page, and what it sets.
pub trait Os {
    /// The page's current protection, or `None` when nothing is committed there.
    fn protection(&self, page: u64) -> Option<u32>;
    /// Sets the page's protection; false when the OS refused.
    fn protect(&self, page: u64, protection: u32) -> bool;
    /// A digest of the page's bytes; `None` when they can't be read (no longer committed, or no
    /// longer readable), found without faulting.
    fn digest(&self, page: u64) -> Option<u64>;
    /// The pages of `[start, start + len)` written since this was last asked of them, and the
    /// record of them cleared; `None` where the OS keeps no such record (memory not reserved
    /// with write watching) or the range spans more than one allocation.
    fn take_log(&self, start: u64, len: u64) -> Option<Vec<u64>>;
    /// As [`Os::take_log`], clearing nothing.
    fn peek_log(&self, start: u64, len: u64) -> Option<Vec<u64>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Not writable (or not committed) when last looked at: writes to it are real faults.
    Unarmed,
    /// Read-only until its first write.
    Armed,
    /// Written since it was last taken, with its write access back.
    Written,
    /// Writable, and the OS refused to make it read-only: written when its bytes no longer have
    /// this digest.
    Compared(u64),
    /// Writable, the OS refused to make it read-only, and it records the page's writes: written
    /// when that record says so. Pages a heap opened in place pins are these, where their
    /// allocation was reserved with write watching.
    Logged,
}

#[derive(Clone, Copy, Debug)]
struct Page {
    /// The protection the page has when it isn't armed.
    protection: u32,
    state: State,
    /// How many armed ranges hold the page; none for a shadow, armed only because another
    /// address of its memory is watched.
    arms: u32,
}

/// What [`mapped`] groups by: 64 KiB of memory at each of its addresses.
const UNIT: u64 = 0x1_0000;

/// The read-only form of a writable protection, other bits kept; `None` when it isn't writable.
pub fn read_only(protection: u32) -> Option<u32> {
    let rest = protection & !0xff;
    match protection & 0xff {
        0x04 | 0x08 => Some(rest | 0x02),
        0x40 | 0x80 => Some(rest | 0x20),
        _ => None,
    }
}

const GUARD: u32 = 0x100;

/// A digest of a page's words in order: each step is a bijection of the state, so a change to any
/// one word always changes it.
pub fn digest_of(words: impl Iterator<Item = u64>) -> u64 {
    let h = words.fold(0x243f_6a88_85a3_08d3_u64, |h, w| (h.rotate_left(5) ^ w).wrapping_mul(0x517c_c1b7_2722_0a95));
    h ^ (h >> 31)
}

/// Whether a write of the Core's own that outlived its call has finished.
type Done = Box<dyn FnMut() -> bool + Send>;

/// The watched pages, by address, and the written ones among them.
#[derive(Default)]
pub struct Pages {
    pages: BTreeMap<u64, Page>,
    written: BTreeSet<u64>,
    /// The pages watched by their bytes ([`State::Compared`]).
    compared: BTreeSet<u64>,
    /// The pages watched by the OS's record of their writes ([`State::Logged`]).
    logged: BTreeSet<u64>,
    /// Those pages as runs the OS is asked about whole, each inside one allocation as far as it
    /// has said; rebuilt from them when they change.
    logged_runs: Vec<std::ops::Range<u64>>,
    runs_stale: bool,
    armed: u64,
    /// Whether this is the process's tracker, whose counts are [`STATS`].
    global: bool,
    /// The Core's own writes under way ([`writing`]), by id: the pages each covers, watched or
    /// not, since a range armed while one runs mustn't take its pages away.
    writes: BTreeMap<u64, std::ops::Range<u64>>,
    next_write: u64,
    /// The writes still under way after their call returned (an overlapped read), each with what
    /// it belongs to (its `OVERLAPPED`) and how to tell it is done.
    pending: Vec<(u64, u64, Done)>,
    /// The memory each mapped 64 KiB unit holds, and the units holding each memory.
    memory: BTreeMap<u64, u64>,
    units: BTreeMap<u64, Vec<u64>>,
    /// Takes of every range so far ([`Pages::take_all_written`]): the clock pages are hot or cold by.
    takes: u64,
    /// Pages written by the last take of every range, with how many such takes in a row they were written by.
    streaks: HashMap<u64, (u64, u32)>,
    /// Pages written by [`HOT`] takes in a row, left writable and watched by the OS's record of their writes or by
    /// their bytes, with the take they were last written by; armed again once [`COOL`] takes find them unwritten.
    hot: BTreeMap<u64, u64>,
}

/// Rounds, each at most [`SPAN`] after the one before, that find a page written before it is left writable: a page
/// the title writes between most submits costs a fault and a protection change at each, and a look at its record or
/// bytes costs less.
const HOT: u32 = 4;

/// Rounds a hot streak spans between writes: a title writes a page once a frame, and a frame has a submit, so a take
/// of every range, on each of its queues.
const SPAN: u64 = 4;

/// Rounds that find a hot page unwritten before it is armed again, and how often that is looked at.
const COOL: u64 = 64;

/// Runs of consecutive pages.
fn runs(pages: &BTreeSet<u64>) -> Vec<std::ops::Range<u64>> {
    let mut runs: Vec<std::ops::Range<u64>> = Vec::new();
    for &at in pages {
        match runs.last_mut() {
            Some(r) if r.end == at => r.end = at + P,
            _ => runs.push(at..at + P),
        }
    }
    runs
}

fn span(address: u64, len: u64) -> std::ops::Range<u64> {
    let start = address & !(P - 1);
    let end = address.saturating_add(len).saturating_add(P - 1) & !(P - 1);
    start..end.max(start)
}

impl Pages {
    /// Moves the page at `at` to `to`, keeping the counts; a page written there is written until
    /// it is taken, whatever its state is later (an alias's arming can make it read-only again).
    fn set(&mut self, at: u64, to: State) {
        let Some(page) = self.pages.get_mut(&at) else { return };
        if page.state == State::Armed {
            self.armed -= 1;
        }
        page.state = to;
        if !matches!(to, State::Compared(_)) {
            self.compared.remove(&at);
        }
        if to != State::Logged && self.logged.remove(&at) {
            self.runs_stale = true;
        }
        match to {
            State::Armed => self.armed += 1,
            State::Written => {
                self.written.insert(at);
            }
            State::Compared(_) => {
                self.compared.insert(at);
            }
            State::Logged => {
                self.runs_stale |= self.logged.insert(at);
            }
            State::Unarmed => {}
        }
    }

    /// Stops tracking the page at `at`, as it is.
    fn forget(&mut self, at: u64) {
        self.streaks.remove(&at);
        self.hot.remove(&at);
        self.set(at, State::Unarmed);
        self.written.remove(&at);
        self.pages.remove(&at);
    }

    fn publish(&self) {
        if self.global {
            STATS.armed.store(self.armed, Ordering::Relaxed);
            STATS.written.store(self.written.len() as u64, Ordering::Relaxed);
            STATS.watched.store(self.pages.len() as u64, Ordering::Relaxed);
            STATS.compared.store(self.compared.len() as u64, Ordering::Relaxed);
            STATS.logged.store(self.logged.len() as u64, Ordering::Relaxed);
        }
    }

    /// Lets go of the pending writes that have finished.
    fn settle(&mut self) {
        let mut pending = std::mem::take(&mut self.pending);
        pending.retain_mut(|(write, _, done)| {
            let finished = done();
            if finished {
                self.written(*write);
            }
            !finished
        });
        self.pending = pending;
    }

    /// `write` goes on after its call returned, until `done`; one still held for the same `owner`
    /// has finished, since the owner is in use again.
    pub fn pending(&mut self, write: u64, owner: u64, done: Done) {
        let _scope = owner_scope(Owner::CoreHeap);
        let mut pending = std::mem::take(&mut self.pending);
        pending.retain(|&(earlier, of, _)| {
            if of == owner {
                self.written(earlier);
            }
            of != owner
        });
        pending.push((write, owner, done));
        self.pending = pending;
    }

    /// Whether one of the Core's own writes is under way on the page at `at`, through any address
    /// of its memory.
    fn held(&self, at: u64) -> bool {
        if self.writes.is_empty() {
            return false;
        }
        let twins = self.twins(at);
        self.writes.values().any(|w| w.contains(&at) || twins.iter().any(|t| w.contains(t)))
    }

    /// The other addresses of the memory at the page `at`.
    fn twins(&self, at: u64) -> Vec<u64> {
        let unit = at & !(UNIT - 1);
        let Some(memory) = self.memory.get(&unit) else { return Vec::new() };
        self.units[memory].iter().filter(|&&u| u != unit).map(|&u| u + (at - unit)).collect()
    }

    /// Whether a range armed the page at `at`, or another address of its memory.
    fn watched(&self, at: u64) -> bool {
        let armed = |a: u64| self.pages.get(&a).is_some_and(|p| p.arms > 0);
        armed(at) || self.twins(at).into_iter().any(armed)
    }

    /// Every address of the memory at `at`, watched: one nobody armed becomes a shadow, and one
    /// open since a write is armed again, still written for whoever armed it.
    fn guard(&mut self, os: &impl Os, at: u64) {
        for page in std::iter::once(at).chain(self.twins(at)) {
            match self.pages.get(&page).copied() {
                None => {
                    self.pages.insert(page, Page { protection: 0, state: State::Unarmed, arms: 0 });
                    self.arm_page(os, page);
                }
                Some(p) if p.state == State::Written && !self.held(page) => {
                    if p.arms == 0 {
                        self.written.remove(&page);
                        self.arm_page(os, page);
                    } else if let Some(ro) = read_only(p.protection).filter(|_| os.protection(page) == Some(p.protection))
                        && os.protect(page, ro)
                    {
                        self.set(page, State::Armed);
                    }
                }
                Some(_) => {}
            }
        }
    }

    /// The page at `at` was written: so was every watched address of its memory, read-only or not.
    fn written_through(&mut self, at: u64) {
        for twin in self.twins(at) {
            if self.pages.get(&twin).is_some_and(|p| p.arms > 0 && p.state != State::Unarmed) {
                self.written.insert(twin);
            }
        }
    }

    /// Stops watching the page at `at`, giving it its protection back.
    fn release(&mut self, os: &impl Os, at: u64) {
        let Some(page) = self.pages.get(&at).copied() else { return };
        if page.state == State::Armed {
            os.protect(at, page.protection);
        }
        self.forget(at);
    }

    /// Lets the shadows of the memory at `at` go once none of its addresses is watched.
    fn drop_shadows(&mut self, os: &impl Os, at: u64) {
        if self.watched(at) {
            return;
        }
        for page in std::iter::once(at).chain(self.twins(at)) {
            if self.pages.get(&page).is_some_and(|p| p.arms == 0) {
                self.release(os, page);
            }
        }
    }

    /// Arms the page at `at` from what the OS says it is now; one the Core is writing stays
    /// writable and counts as written. One the OS won't make read-only is watched by its bytes,
    /// and counts as written if they changed since it was last so.
    fn arm_page(&mut self, os: &impl Os, at: u64) {
        let page = self.pages.get_mut(&at).expect("watched");
        let was = page.state;
        let to = match os.protection(at) {
            None => State::Unarmed,
            Some(now) => {
                page.protection = now;
                match read_only(now) {
                    Some(_) if self.held(at) => State::Written,
                    Some(ro) if os.protect(at, ro) => State::Armed,
                    Some(_) if now & GUARD != 0 => State::Written,
                    Some(_) => match os.take_log(at, P) {
                        Some(log) => {
                            if was == State::Logged && !log.is_empty() {
                                self.written.insert(at);
                            }
                            State::Logged
                        }
                        None => os.digest(at).map_or(State::Written, State::Compared),
                    },
                    None => State::Unarmed,
                }
            }
        };
        if let (State::Compared(before), State::Compared(after)) = (was, to)
            && before != after
        {
            self.written.insert(at);
        }
        self.set(at, to);
    }

    /// Watches every page of `[address, address + len)` for writes.
    pub fn arm(&mut self, os: &impl Os, address: u64, len: u64) {
        let _scope = owner_scope(Owner::CoreHeap);
        self.settle();
        for at in span(address, len).step_by(PAGE) {
            let page = self.pages.entry(at).or_insert(Page { protection: 0, state: State::Unarmed, arms: 0 });
            page.arms += 1;
            if page.arms == 1 {
                // A shadow already armed stays as it is, and starts with nothing written.
                let armed = page.state == State::Armed;
                self.written.remove(&at);
                if !armed {
                    self.arm_page(os, at);
                }
                self.guard(os, at);
            }
        }
        self.publish();
    }

    /// Stops watching `[address, address + len)` for one of the ranges that armed it.
    pub fn disarm(&mut self, os: &impl Os, address: u64, len: u64) {
        for at in span(address, len).step_by(PAGE) {
            let Some(page) = self.pages.get_mut(&at).filter(|p| p.arms > 0) else { continue };
            page.arms -= 1;
            if page.arms == 0 {
                if !self.watched(at) {
                    self.release(os, at);
                }
                self.drop_shadows(os, at);
            }
        }
        self.publish();
    }

    /// The written pages of `[address, address + len)`, armed again, and those watched by their
    /// bytes whose bytes changed; a page the Core is still writing ([`writing`]) waits for the
    /// next time.
    pub fn take_written(&mut self, os: &impl Os, address: u64, len: u64) -> Vec<u64> {
        self.take(os, span(address, len))
    }

    /// As [`Pages::take_written`] for every armed range at once: what it costs follows the pages
    /// written and those watched by their bytes, not how many ranges are armed. A shadow written
    /// is armed again on the way, its writes already counted at its armed addresses.
    pub fn take_all_written(&mut self, os: &impl Os) -> Vec<u64> {
        self.take(os, 0..u64::MAX)
    }

    fn take(&mut self, os: &impl Os, range: std::ops::Range<u64>) -> Vec<u64> {
        let _scope = owner_scope(Owner::CoreHeap);
        self.settle();
        let shadows: Vec<u64> = self.written.range(range.clone()).copied().filter(|a| self.pages[a].arms == 0 && !self.held(*a)).collect();
        for at in shadows {
            self.guard(os, at);
        }
        let takes = |a: &u64| !self.held(*a) && self.pages[a].arms > 0;
        let mut taken: Vec<u64> = self.written.range(range.clone()).copied().filter(takes).collect();
        let compared: Vec<u64> = self.compared.range(range.clone()).copied().filter(takes).collect();
        // The OS is asked one run of logged pages at a time without clearing anything, and only
        // the pages taken have their record cleared: what it costs follows the runs and the pages
        // written, not the pages logged. A run the OS refuses spans allocations: it is split until
        // each piece is inside one, and kept split. A page whose record can't be read any more is
        // written, and armed again from what it is now.
        if self.runs_stale {
            self.logged_runs = runs(&self.logged);
            self.runs_stale = false;
        }
        let (mut reported, mut lost) = (Vec::new(), BTreeSet::new());
        let mut kept = Vec::with_capacity(self.logged_runs.len());
        for run in std::mem::take(&mut self.logged_runs) {
            let part = run.start.max(range.start)..run.end.min(range.end);
            if part.is_empty() {
                kept.push(run);
                continue;
            }
            let whole = part == run;
            let (mut pending, mut pieces) = (vec![part], Vec::new());
            while let Some(r) = pending.pop() {
                match os.peek_log(r.start, r.end - r.start) {
                    Some(w) => {
                        reported.extend(w);
                        pieces.push(r);
                    }
                    None if r.end - r.start > P => {
                        let mid = r.start + (r.end - r.start) / P / 2 * P;
                        pending.push(mid..r.end);
                        pending.push(r.start..mid);
                    }
                    None => {
                        lost.insert(r.start);
                    }
                }
            }
            if whole {
                kept.extend(pieces);
            } else {
                kept.push(run);
            }
        }
        kept.sort_unstable_by_key(|r| r.start);
        self.logged_runs = kept;
        // A lost page left out of the runs that this take doesn't arm again (one the Core is
        // writing) is asked about again once they are rebuilt.
        self.runs_stale |= !lost.is_empty();
        let takes = |a: &u64| !self.held(*a) && self.pages[a].arms > 0;
        let logged: Vec<u64> = reported.into_iter().filter(|a| self.logged.contains(a) && takes(a)).collect();
        taken.extend(logged.iter().chain(&lost).copied().filter(|a| takes(a) && !self.written.contains(a)));
        taken.sort_unstable();
        taken.dedup();
        let clear: Vec<u64> = taken.iter().copied().filter(|a| self.logged.contains(a) && !lost.contains(a)).collect();
        for group in clear.chunk_by(|a, b| b - a == P) {
            if os.take_log(group[0], group.len() as u64 * P).is_none() {
                group.iter().for_each(|&at| _ = os.take_log(at, P));
            }
        }
        let mut digests = BTreeMap::new();
        for at in compared {
            let now = os.digest(at);
            digests.insert(at, now);
            if now.map(State::Compared) != Some(self.pages[&at].state) && !self.written.contains(&at) {
                taken.push(at);
            }
        }
        taken.sort_unstable();
        let all = range == (0..u64::MAX);
        self.takes += u64::from(all);
        let round = self.takes + u64::from(!all);
        for &at in &taken {
            self.written.remove(&at);
            if let Some(last) = self.hot.get_mut(&at) {
                *last = round;
            }
            let state = self.pages[&at].state;
            match state {
                State::Armed | State::Written if self.heats(at, round) && self.keep_open(os, at) => {}
                State::Armed => {}
                State::Logged if !lost.contains(&at) => {}
                State::Compared(_) => match digests.get(&at).copied().unwrap_or_else(|| os.digest(at)) {
                    Some(now) => self.set(at, State::Compared(now)),
                    None => self.arm_page(os, at),
                },
                _ => self.arm_page(os, at),
            }
            self.guard(os, at);
        }
        if all {
            self.cool(os, round);
        }
        self.publish();
        taken
    }

    /// Whether the page at `at`, taken written in `round` (the takes up to and including the `round`th take of every
    /// range), at its own address or another of its memory's, has been taken written in [`HOT`] rounds, each at most
    /// [`SPAN`] after the one before.
    fn heats(&mut self, at: u64, round: u64) -> bool {
        let streak = match self.streaks.get(&at) {
            Some(&(last, _)) if last == round => return false,
            Some(&(last, n)) if round - last <= SPAN => n + 1,
            _ => 1,
        };
        if streak < HOT {
            self.streaks.insert(at, (round, streak));
            return false;
        }
        self.streaks.remove(&at);
        true
    }

    /// Leaves the page at `at` writable, watched by the OS's record of its writes, cleared now, or else by its bytes
    /// as they are now; false when it has neither. Memory at other addresses too is writable at all of them and
    /// watched by its bytes: the OS records a write only at the address it was made at.
    fn keep_open(&mut self, os: &impl Os, at: u64) -> bool {
        let twins = self.twins(at);
        if twins.is_empty() && self.pages[&at].state == State::Written && os.take_log(at, P).is_some() {
            self.set(at, State::Logged);
        } else {
            let Some(now) = os.digest(at) else { return false };
            for page in std::iter::once(at).chain(twins) {
                let Some(p) = self.pages.get(&page).copied() else { continue };
                let open = match p.state {
                    State::Armed => os.protect(page, p.protection),
                    State::Written => true,
                    _ => false,
                };
                if open {
                    self.set(page, State::Compared(now));
                }
            }
        }
        self.hot.insert(at, self.takes);
        true
    }

    /// Every [`COOL`] takes of every range: arms again the hot pages none of the last [`COOL`] wrote, each written
    /// since it was last looked at still counted, and drops the streaks that ended.
    fn cool(&mut self, os: &impl Os, now: u64) {
        if !now.is_multiple_of(COOL) {
            return;
        }
        let cold: Vec<u64> = self.hot.iter().filter(|&(_, &last)| now.saturating_sub(last) >= COOL).map(|(&a, _)| a).collect();
        for at in cold {
            self.hot.remove(&at);
            let was = self.pages[&at].state;
            if !matches!(was, State::Logged | State::Compared(_)) {
                continue;
            }
            let twins: Vec<u64> =
                self.twins(at).into_iter().filter(|t| matches!(self.pages.get(t).map(|p| p.state), Some(State::Compared(_)))).collect();
            for &twin in &twins {
                self.arm_page(os, twin);
            }
            self.arm_page(os, at);
            if self.pages[&at].state != State::Armed {
                continue;
            }
            let written = match was {
                State::Compared(before) => os.digest(at) != Some(before),
                _ => os.take_log(at, P).is_none_or(|log| !log.is_empty()),
            };
            if written {
                self.written.insert(at);
                let armed: Vec<u64> = twins.into_iter().filter(|t| self.pages[t].arms > 0 && self.pages[t].state == State::Armed).collect();
                self.written.extend(armed);
            }
        }
        self.streaks.retain(|_, &mut (last, _)| last + SPAN >= now);
    }

    /// A write to `address` faulted: true when it was the first write to an armed page, which is
    /// now written and writable again, so the write can run again.
    pub fn fault(&mut self, os: &impl Os, address: u64) -> bool {
        let _scope = owner_scope(Owner::CoreHeap);
        let at = address & !(P - 1);
        let Some(page) = self.pages.get(&at).copied() else { return false };
        match page.state {
            State::Armed if os.protect(at, page.protection) => {
                self.set(at, State::Written);
                self.written_through(at);
                self.publish();
                true
            }
            State::Written => os.protection(at).is_some_and(|p| read_only(p).is_some()),
            _ => false,
        }
    }

    /// The Core is about to write `[address, address + len)` from outside the fault path (the
    /// OS's kernel, for a read into it): its watched pages are written now, writable, and its
    /// pages stay that way, armed later or not, until [`Pages::written`] with the id this returns.
    pub fn writing(&mut self, os: &impl Os, address: u64, len: u64) -> u64 {
        let _scope = owner_scope(Owner::CoreHeap);
        self.settle();
        let pages = span(address, len);
        let armed: Vec<(u64, u32)> =
            self.pages.range(pages.clone()).filter(|(_, p)| p.state == State::Armed).map(|(&a, p)| (a, p.protection)).collect();
        for (at, protection) in armed {
            if os.protect(at, protection) {
                self.set(at, State::Written);
            }
        }
        let watched: Vec<u64> = self.pages.range(pages.clone()).map(|(&a, _)| a).collect();
        for at in watched {
            self.written_through(at);
        }
        let write = self.next_write;
        self.next_write += 1;
        self.writes.insert(write, pages);
        self.publish();
        write
    }

    /// The Core's write `write` (from [`Pages::writing`]) is done.
    pub fn written(&mut self, write: u64) {
        self.writes.remove(&write);
    }

    /// The title set the protection of `[address, address + len)` itself: its watched pages
    /// that aren't written are armed again from what they are now, and written ones keep it as
    /// the protection they get back. A page that couldn't be read and now can counts as written:
    /// a fill meanwhile read it as zeros.
    pub fn protected(&mut self, os: &impl Os, address: u64, len: u64) {
        let _scope = owner_scope(Owner::CoreHeap);
        let hit: Vec<(u64, State)> = self.pages.range(span(address, len)).map(|(&a, p)| (a, p.state)).collect();
        for (at, state) in hit {
            if state == State::Written {
                if let Some(now) = os.protection(at) {
                    self.pages.get_mut(&at).expect("watched").protection = now;
                }
            } else {
                let readable = |p: Option<u32>| p.is_some_and(|p| p & 0xff != 0x01 && p & GUARD == 0);
                let before = self.pages[&at].protection;
                let unreadable = state == State::Unarmed && !readable(Some(before).filter(|&p| p != 0));
                self.arm_page(os, at);
                if unreadable && self.pages[&at].arms > 0 && readable(os.protection(at)) {
                    self.written.insert(at);
                }
            }
        }
        self.publish();
    }

    /// The protection the title gave the page at `address`, where arming changed what the OS
    /// says; `None` where it didn't.
    pub fn title_protection(&self, address: u64) -> Option<u32> {
        self.pages.get(&(address & !(P - 1))).filter(|p| p.state == State::Armed).map(|p| p.protection)
    }

    /// For a run of `len` bytes from the page `base` that the OS says are all `host`: the
    /// protection the title sees at `base`, and how far that lasts.
    pub fn title_view(&self, base: u64, len: u64, host: u32) -> (u32, u64) {
        let seen = |at: u64| self.title_protection(at).unwrap_or(host);
        let first = seen(base);
        let run = (base..base.saturating_add(len)).step_by(PAGE).take_while(|&at| seen(at) == first).count() as u64;
        (first, (run * P).min(len).max(len.min(P)))
    }

    /// A view of `[address, address + len)` was mapped or unmapped: its watched pages hold
    /// something else from now on, so they count as written, and are armed again when taken.
    /// One armed since (a take between the OS's change and this call) gets its access back,
    /// where it is still what the arming made it.
    pub fn replaced(&mut self, os: &impl Os, address: u64, len: u64) {
        let _scope = owner_scope(Owner::CoreHeap);
        let hit: Vec<(u64, State, u32)> = self.pages.range(span(address, len)).map(|(&a, p)| (a, p.state, p.protection)).collect();
        for (at, state, protection) in hit {
            if state == State::Armed && os.protection(at).is_some_and(|now| Some(now) == read_only(protection)) {
                os.protect(at, protection);
            }
            self.set(at, State::Written);
        }
        self.publish();
    }

    /// `[address, address + len)` now holds the memory `memory` (a physical page's own address
    /// space, one per 64 KiB, the same wherever it is mapped).
    pub fn mapped(&mut self, os: &impl Os, address: u64, len: u64, memory: u64) {
        let _scope = owner_scope(Owner::CoreHeap);
        for offset in (0..len).step_by(UNIT as usize) {
            let unit = address + offset;
            self.memory.insert(unit, memory + offset);
            self.units.entry(memory + offset).or_default().push(unit);
            for at in (unit..unit + UNIT).step_by(PAGE) {
                if self.watched(at) {
                    self.guard(os, at);
                }
            }
        }
        self.publish();
    }

    /// The memory `[memory, memory + len)` was just committed where it was only reserved
    /// ([`crate::commit`]): the OS couldn't make it read-only before, so every watched address
    /// holding it, and every shadow, is armed now.
    pub fn backed(&mut self, os: &impl Os, memory: u64, len: u64) {
        let _scope = owner_scope(Owner::CoreHeap);
        for offset in (0..len).step_by(UNIT as usize) {
            let Some(units) = self.units.get(&(memory + offset)).cloned() else { continue };
            for at in units.into_iter().flat_map(|unit| (unit..unit + UNIT).step_by(PAGE)) {
                if self.pages.get(&at).is_some_and(|p| p.state == State::Unarmed) {
                    self.arm_page(os, at);
                }
            }
        }
        self.publish();
    }

    /// `[address, address + len)` no longer holds what [`Pages::mapped`] said.
    pub fn unmapped(&mut self, os: &impl Os, address: u64, len: u64) {
        let _scope = owner_scope(Owner::CoreHeap);
        for unit in (address..address.saturating_add(len)).step_by(UNIT as usize) {
            let Some(memory) = self.memory.remove(&unit) else { continue };
            let units = self.units.get_mut(&memory).expect("grouped");
            units.retain(|&u| u != unit);
            let other = units.first().copied();
            if units.is_empty() {
                self.units.remove(&memory);
            }
            for at in (unit..unit + UNIT).step_by(PAGE) {
                if self.pages.get(&at).is_some_and(|p| p.arms == 0) {
                    self.forget(at);
                }
                if let Some(other) = other {
                    self.drop_shadows(os, other + (at - unit));
                }
            }
        }
        self.publish();
    }
}

static PAGES: Mutex<Option<Pages>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Pages) -> R) -> R {
    let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
    f(pages.get_or_insert_with(|| Pages { global: true, ..Pages::default() }))
}

/// Watches `[address, address + len)` for writes, until [`disarm`]; ranges may overlap.
#[cfg(windows)]
pub fn arm(address: u64, len: u64) {
    windows_os::install();
    crate::commit::range(address, len);
    with(|p| p.arm(&windows_os::Host, address, len));
}

#[cfg(windows)]
pub fn disarm(address: u64, len: u64) {
    with(|p| p.disarm(&windows_os::Host, address, len));
}

/// The pages of `[address, address + len)` written since they were armed or last taken, each
/// the address of a host page; they are armed again.
#[cfg(windows)]
pub fn take_written(address: u64, len: u64) -> Vec<u64> {
    timed(|| with(|p| p.take_written(&windows_os::Host, address, len)))
}

/// A take, its time counted when [`Stats::detail`] is on.
#[cfg(windows)]
fn timed(take: impl FnOnce() -> Vec<u64>) -> Vec<u64> {
    let started = STATS.detail.load(Ordering::Relaxed).then(std::time::Instant::now);
    let taken = take();
    if let Some(started) = started {
        STATS.take_ns.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
    taken
}

/// The allocations the title reserved with write watching itself, base to length: their record
/// of writes is the title's, so the tracker neither reads nor clears it there.
#[cfg(windows)]
static TITLES_OWN: Mutex<BTreeMap<u64, u64>> = Mutex::new(BTreeMap::new());

/// The title reserved `[base, base + len)` asking for its writes to be recorded.
#[cfg(windows)]
pub fn titles_own_log(base: u64, len: u64) {
    TITLES_OWN.lock().unwrap_or_else(|e| e.into_inner()).insert(base, len);
}

/// The title released what it reserved at `base`.
#[cfg(windows)]
pub fn titles_own_log_released(base: u64) {
    TITLES_OWN.lock().unwrap_or_else(|e| e.into_inner()).remove(&base);
}

#[cfg(windows)]
fn titles_own(start: u64, len: u64) -> bool {
    let own = TITLES_OWN.lock().unwrap_or_else(|e| e.into_inner());
    own.range(..start + len).next_back().is_some_and(|(&base, &l)| base + l > start)
}

/// [`Pages::take_all_written`] for the process's tracker.
#[cfg(windows)]
pub fn take_all_written() -> Vec<u64> {
    timed(|| with(|p| p.take_all_written(&windows_os::Host)))
}

/// A write of the Core's own that won't fault (the kernel's, for a `ReadFile` into title
/// memory) under way; its pages are handed over once it drops.
#[must_use]
pub struct Writing(Option<u64>);

impl Writing {
    /// The write goes on after the call that started it returned (an overlapped read of
    /// `owner`, its `OVERLAPPED`): its pages stay held until `done` says it finished, which the
    /// next [`writing`], [`arm`] or [`take_written`] asks, or until `owner` starts another.
    pub fn until(mut self, owner: u64, done: impl FnMut() -> bool + Send + 'static) {
        let _scope = owner_scope(Owner::CoreHeap);
        if let Some(write) = self.0.take() {
            with(|p| p.pending(write, owner, Box::new(done)));
        }
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        if let Some(write) = self.0 {
            with(|p| p.written(write));
        }
    }
}

/// The Core is about to write `[address, address + len)` without faulting: hold the guard until
/// the write is done.
#[cfg(windows)]
pub fn writing(address: u64, len: u64) -> Writing {
    crate::commit::range(address, len);
    Writing(Some(with(|p| p.writing(&windows_os::Host, address, len))))
}

/// The title's `VirtualProtect` of `[address, address + len)` to `new`, the host's call and the
/// arming kept in one step: the old protection as the title gave it, or the OS's error.
#[cfg(windows)]
pub fn virtual_protect(address: u64, len: u64, new: u32) -> windows::core::Result<u32> {
    use windows::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, VirtualProtect};
    with(|p| {
        let before = p.title_protection(address);
        let mut was = PAGE_PROTECTION_FLAGS::default();
        // SAFETY: the host's VirtualProtect with the title's own arguments.
        unsafe { VirtualProtect(address as *const std::ffi::c_void, len as usize, PAGE_PROTECTION_FLAGS(new), &mut was) }?;
        p.protected(&windows_os::Host, address, len);
        Ok(before.unwrap_or(was.0))
    })
}

/// What the title should be told the page at `address` is protected as, where arming changed it.
pub fn title_protection(address: u64) -> Option<u32> {
    PAGES.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|p| p.title_protection(address))
}

/// [`Pages::title_view`] of the process's tracker: what to tell the title of the `len` bytes from
/// the page `base`, all `host` to the OS.
pub fn title_view(base: u64, len: u64, host: u32) -> (u32, u64) {
    match PAGES.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(p) => p.title_view(base, len, host),
        None => (host, len),
    }
}

/// xmem mapped or unmapped a view at `[address, address + len)`.
#[cfg(windows)]
pub fn replaced(address: u64, len: u64) {
    if STATS.watched.load(Ordering::Relaxed) != 0 {
        with(|p| p.replaced(&windows_os::Host, address, len));
    }
}

/// xmem mapped the memory `memory` at `[address, address + len)` ([`Pages::mapped`]).
#[cfg(windows)]
pub fn mapped(address: u64, len: u64, memory: u64) {
    with(|p| p.mapped(&windows_os::Host, address, len, memory));
}

/// xmem committed the memory `[memory, memory + len)` where it was only reserved ([`Pages::backed`]).
#[cfg(windows)]
pub fn backed(memory: u64, len: u64) {
    if STATS.watched.load(Ordering::Relaxed) != 0 {
        with(|p| p.backed(&windows_os::Host, memory, len));
    }
}

/// xmem unmapped `[address, address + len)`.
#[cfg(windows)]
pub fn unmapped(address: u64, len: u64) {
    with(|p| p.unmapped(&windows_os::Host, address, len));
}

#[cfg(windows)]
pub(crate) mod windows_os {
    use std::ffi::c_void;
    use std::sync::Once;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    use windows::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
    use windows::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_POINTERS, ReadProcessMemory};
    use windows::Win32::System::Memory::{
        GetWriteWatch, MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_PROTECTION_FLAGS, VirtualProtect, VirtualQuery,
    };
    use windows::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
    use windows::Win32::System::Threading::GetCurrentProcess;

    use super::{Os, PAGES, STATS};
    use crate::protect::PAGE;

    pub struct Host;

    impl Os for Host {
        /// A resident page's protection comes from its page table entry, one page's worth of work;
        /// `VirtualQuery` walks on from the page to where its attributes change to size the run,
        /// milliseconds in a large one, and is asked only for pages that aren't resident.
        fn protection(&self, page: u64) -> Option<u32> {
            if let Some(protection) = resident_protection(page) {
                return Some(protection);
            }
            let mut m = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: queries this process's own address space into `m`.
            let n = unsafe { VirtualQuery(Some(page as *const c_void), &mut m, size_of::<MEMORY_BASIC_INFORMATION>()) };
            (n != 0 && m.State == MEM_COMMIT).then_some(m.Protect.0)
        }

        fn protect(&self, page: u64, protection: u32) -> bool {
            let mut was = PAGE_PROTECTION_FLAGS::default();
            // SAFETY: changes one committed page of this process's own memory.
            unsafe { VirtualProtect(page as *const c_void, PAGE, PAGE_PROTECTION_FLAGS(protection), &mut was) }.is_ok()
        }

        /// Copied with `ReadProcessMemory`, which fails where the page can't be read instead of
        /// faulting: the title can free or protect it without the tracker hearing first.
        fn digest(&self, page: u64) -> Option<u64> {
            if STATS.detail.load(Ordering::Relaxed) {
                STATS.digests.fetch_add(1, Ordering::Relaxed);
            }
            let mut words = [0_u64; PAGE / 8];
            let mut read = 0;
            // SAFETY: copies one page of this process into `words`, which holds a page.
            unsafe { ReadProcessMemory(GetCurrentProcess(), page as *const c_void, words.as_mut_ptr().cast(), PAGE, Some(&mut read)) }
                .ok()?;
            (read == PAGE).then(|| super::digest_of(words.into_iter()))
        }

        fn take_log(&self, start: u64, len: u64) -> Option<Vec<u64>> {
            write_watch(start, len, true)
        }

        fn peek_log(&self, start: u64, len: u64) -> Option<Vec<u64>> {
            write_watch(start, len, false)
        }
    }

    /// `GetWriteWatch`, clearing what it reports when `reset`; it fails on memory not reserved
    /// with `MEM_WRITE_WATCH` and on a range across allocations.
    fn write_watch(start: u64, len: u64, reset: bool) -> Option<Vec<u64>> {
        if super::titles_own(start, len) {
            return None;
        }
        let mut pages = vec![std::ptr::null_mut::<c_void>(); len.div_ceil(PAGE as u64) as usize];
        let (mut count, mut granularity) = (pages.len(), 0_u32);
        // SAFETY: `pages` holds `count` entries for the OS to fill; the range is this process's.
        let failed = unsafe {
            GetWriteWatch(
                u32::from(reset),
                start as *const c_void,
                len as usize,
                Some(pages.as_mut_ptr()),
                Some(&mut count),
                Some(&mut granularity),
            )
        };
        (failed == 0).then(|| pages[..count].iter().map(|&p| p as u64).collect())
    }

    /// The protection of the page at `page` from the working set, if the page is resident.
    pub fn resident_protection(page: u64) -> Option<u32> {
        const VALID: usize = 1;
        let mut e = PSAPI_WORKING_SET_EX_INFORMATION { VirtualAddress: page as *mut c_void, ..Default::default() };
        let size = size_of::<PSAPI_WORKING_SET_EX_INFORMATION>() as u32;
        // SAFETY: one entry, for a page of this process; reads its own page tables.
        if !unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), (&raw mut e).cast(), size) }.as_bool() {
            return None;
        }
        // SAFETY: every bit pattern is a valid `usize`.
        let flags = unsafe { e.VirtualAttributes.Flags };
        Some(((flags >> 4) & 0x7FF) as u32).filter(|&p| flags & VALID != 0 && p != 0)
    }

    pub const CONTINUE_EXECUTION: i32 = -1;
    pub const CONTINUE_SEARCH: i32 = 0;

    pub fn install() {
        static ADDED: Once = Once::new();
        // SAFETY: the handler has the signature Windows calls and lives for the process.
        ADDED.call_once(|| unsafe {
            AddVectoredExceptionHandler(1, Some(on_exception));
        });
    }

    /// Takes a write to an armed page; everything else goes on to the next handler.
    pub unsafe extern "system" fn on_exception(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: Windows hands the handler a valid record for the exception being dispatched.
        let record = unsafe { &*(*info).ExceptionRecord };
        if record.ExceptionCode != EXCEPTION_ACCESS_VIOLATION || record.NumberParameters < 2 || record.ExceptionInformation[0] != 1 {
            return CONTINUE_SEARCH;
        }
        let started = Instant::now();
        let taken = {
            let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
            pages.as_mut().is_some_and(|p| p.fault(&Host, record.ExceptionInformation[1] as u64))
        };
        if !taken {
            return CONTINUE_SEARCH;
        }
        STATS.faults.fetch_add(1, Ordering::Relaxed);
        STATS.fault_ns.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        CONTINUE_EXECUTION
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use super::*;

    /// Pages and their protections, as an OS would keep them.
    #[derive(Default)]
    struct Fake(RefCell<HashMap<u64, u32>>);

    impl Os for Fake {
        fn protection(&self, page: u64) -> Option<u32> {
            self.0.borrow().get(&page).copied()
        }

        fn protect(&self, page: u64, protection: u32) -> bool {
            self.0.borrow_mut().get_mut(&page).map(|p| *p = protection).is_some()
        }

        fn digest(&self, page: u64) -> Option<u64> {
            self.protection(page).map(|_| 0)
        }

        fn take_log(&self, _start: u64, _len: u64) -> Option<Vec<u64>> {
            None
        }

        fn peek_log(&self, _start: u64, _len: u64) -> Option<Vec<u64>> {
            None
        }
    }

    /// Pages the OS refuses to change the protection of, as when the GPU driver holds them open
    /// as a heap, with one word of contents each.
    #[derive(Default)]
    struct Pinned {
        protections: RefCell<HashMap<u64, u32>>,
        words: RefCell<HashMap<u64, u64>>,
        /// With write watching: the pages written since their record was last taken, and where
        /// one allocation ends and the next begins.
        log: Option<RefCell<BTreeSet<u64>>>,
        allocation_end: u64,
    }

    impl Pinned {
        fn write(&self, page: u64, word: u64) {
            self.words.borrow_mut().insert(page, word);
            if let Some(log) = &self.log {
                log.borrow_mut().insert(page);
            }
        }
    }

    impl Os for Pinned {
        fn protection(&self, page: u64) -> Option<u32> {
            self.protections.borrow().get(&page).copied()
        }

        fn protect(&self, _page: u64, _protection: u32) -> bool {
            false
        }

        fn digest(&self, page: u64) -> Option<u64> {
            self.protection(page)?;
            Some(digest_of(self.words.borrow().get(&page).copied().into_iter()))
        }

        fn take_log(&self, start: u64, len: u64) -> Option<Vec<u64>> {
            let log = self.log.as_ref()?;
            let end = start + len;
            if (start < self.allocation_end && end > self.allocation_end)
                || (start..end).step_by(PAGE).any(|p| self.protection(p).is_none())
            {
                return None;
            }
            let written = self.peek_log(start, len)?;
            log.borrow_mut().retain(|p| !(start..end).contains(p));
            Some(written)
        }

        fn peek_log(&self, start: u64, len: u64) -> Option<Vec<u64>> {
            let log = self.log.as_ref()?;
            let end = start + len;
            if (start < self.allocation_end && end > self.allocation_end)
                || (start..end).step_by(PAGE).any(|p| self.protection(p).is_none())
            {
                return None;
            }
            Some(log.borrow().range(start..end).copied().collect())
        }
    }

    fn pinned(pages: &[(u64, u32)]) -> Pinned {
        Pinned { protections: RefCell::new(pages.iter().copied().collect()), ..Pinned::default() }
    }

    fn logging(pages: &[(u64, u32)], allocation_end: u64) -> Pinned {
        Pinned { log: Some(RefCell::default()), allocation_end, ..pinned(pages) }
    }

    #[test]
    fn a_pinned_page_that_records_its_writes_is_taken_from_that_record_without_reading_it() {
        let os = logging(&[(0x1000, RW), (0x2000, RW), (0x3000, RW), (0x4000, RW)], 0x3000);
        let mut p = Pages::default();
        p.arm(&os, 0x1000, 0x4000);
        assert_eq!(p.logged.len(), 4);
        assert!(p.compared.is_empty(), "none is read to compare");
        assert_eq!(p.take_all_written(&os), Vec::<u64>::new());
        assert_eq!(p.logged_runs, [0x1000..0x3000, 0x3000..0x5000], "asked as one run, split at the allocation, and kept so");
        os.write(0x2000, 1);
        os.write(0x3000, 1);
        assert_eq!(p.take_all_written(&os), [0x2000, 0x3000], "a run across two allocations is asked page by page");
        assert_eq!(p.take_all_written(&os), Vec::<u64>::new(), "taken once");
        os.write(0x2000, 0);
        assert_eq!(p.take_written(&os, 0x1000, 0x1000), Vec::<u64>::new(), "only within the range asked");
        assert_eq!(p.take_written(&os, 0x2000, 0x1000), [0x2000]);
        os.write(0x4000, 2);
        p.protected(&os, 0x4000, 0x1000);
        assert_eq!(p.take_all_written(&os), [0x4000], "the title's protection change didn't lose the write");
        os.protections.borrow_mut().remove(&0x1000);
        assert_eq!(p.take_all_written(&os), [0x1000], "a page whose record is gone is written");
        assert!(!p.logged.contains(&0x1000));
        assert!(!p.fault(&os, 0x2000), "a write to it never faults");
        p.disarm(&os, 0x1000, 0x4000);
        assert!(p.pages.is_empty() && p.logged.is_empty());
    }

    #[test]
    fn a_page_the_os_wont_protect_is_taken_when_its_bytes_change() {
        let os = pinned(&[(0x1000, RW), (0x2000, RW), (0x3000, RO)]);
        let mut p = Pages::default();
        p.arm(&os, 0x1000, 0x3000);
        assert_eq!(p.take_written(&os, 0, 0x10000), Vec::<u64>::new(), "nothing changed");
        os.words.borrow_mut().insert(0x2000, 7);
        assert_eq!(p.take_written(&os, 0, 0x10000), [0x2000]);
        assert_eq!(p.take_written(&os, 0, 0x10000), Vec::<u64>::new(), "taken once");
        os.words.borrow_mut().insert(0x2000, 8);
        os.words.borrow_mut().insert(0x1000, 1);
        assert_eq!(p.take_written(&os, 0x2000, 0x1000), [0x2000], "only within the range asked");
        assert_eq!(p.take_written(&os, 0, 0x10000), [0x1000]);
        assert!(!p.fault(&os, 0x2000), "a write to it never faults");
    }

    #[test]
    fn a_compared_page_changed_before_it_is_armed_again_is_still_taken() {
        let os = pinned(&[(0x1000, RW)]);
        let mut p = Pages::default();
        p.arm(&os, 0x1000, 0x1000);
        os.words.borrow_mut().insert(0x1000, 3);
        p.protected(&os, 0x1000, 0x1000);
        assert_eq!(p.take_written(&os, 0, 0x10000), [0x1000], "the title's protection change didn't lose the write");
        os.words.borrow_mut().insert(0x1000, 4);
        p.replaced(&os, 0x1000, 0x1000);
        assert_eq!(p.take_written(&os, 0, 0x10000), [0x1000]);
        assert_eq!(p.take_written(&os, 0, 0x10000), Vec::<u64>::new());
    }

    #[test]
    fn a_compared_page_freed_under_the_tracker_is_taken_without_being_read() {
        let os = pinned(&[(0x1000, RW), (0x2000, RW)]);
        let mut p = Pages::default();
        p.arm(&os, 0x1000, 0x2000);
        os.protections.borrow_mut().remove(&0x2000);
        assert_eq!(p.take_written(&os, 0, 0x10000), [0x2000], "its bytes are gone: written");
        assert_eq!(p.take_written(&os, 0, 0x10000), Vec::<u64>::new(), "and no longer watched by them");
        os.protections.borrow_mut().insert(0x2000, RW);
        os.words.borrow_mut().insert(0x2000, 5);
        p.protected(&os, 0x2000, 0x1000);
        os.words.borrow_mut().insert(0x2000, 6);
        assert_eq!(p.take_written(&os, 0, 0x10000), [0x2000], "watched by its bytes again once committed");
    }

    #[test]
    fn a_guard_page_the_os_wont_protect_counts_as_written_every_time() {
        let os = pinned(&[(0x1000, RW | GUARD)]);
        let mut p = Pages::default();
        p.arm(&os, 0x1000, 0x1000);
        assert_eq!(p.take_written(&os, 0, 0x10000), [0x1000], "its bytes can't be read without firing it");
        assert_eq!(p.take_written(&os, 0, 0x10000), [0x1000]);
    }

    #[test]
    fn a_change_to_any_one_word_changes_a_pages_digest() {
        let page = vec![0_u64; 512];
        let base = digest_of(page.iter().copied());
        for i in 0..page.len() {
            for bit in [0, 31, 63] {
                let changed = digest_of(page.iter().enumerate().map(|(j, &w)| if j == i { w ^ (1 << bit) } else { w }));
                assert_ne!(changed, base, "word {i}, bit {bit}");
            }
        }
    }

    const RW: u32 = 0x04;
    const RO: u32 = 0x02;
    const GUARD: u32 = 0x100;

    fn os(pages: &[(u64, u32)]) -> Fake {
        Fake(RefCell::new(pages.iter().copied().collect()))
    }

    /// Pages whose protection the OS changes, with one word of contents each, and with write watching or not. A page
    /// in `same` is another address of the memory at the page it names.
    struct Open {
        protections: RefCell<HashMap<u64, u32>>,
        words: RefCell<HashMap<u64, u64>>,
        log: Option<RefCell<BTreeSet<u64>>>,
        same: HashMap<u64, u64>,
    }

    impl Open {
        fn new(pages: &[u64], logged: bool) -> Open {
            Open {
                protections: RefCell::new(pages.iter().map(|&p| (p, RW)).collect()),
                words: RefCell::default(),
                log: logged.then(RefCell::default),
                same: HashMap::new(),
            }
        }

        fn memory(&self, page: u64) -> u64 {
            self.same.get(&page).copied().unwrap_or(page)
        }

        /// The title writes `word` to the page at `at`: through a fault first where it is armed.
        fn write(&self, p: &mut Pages, at: u64, word: u64) {
            if self.protection(at) == Some(RO) {
                assert!(p.fault(self, at), "an armed page's first write");
            }
            assert_eq!(self.protection(at), Some(RW), "the write lands");
            self.words.borrow_mut().insert(self.memory(at), word);
            if let Some(log) = &self.log {
                log.borrow_mut().insert(at);
            }
        }
    }

    impl Os for Open {
        fn protection(&self, page: u64) -> Option<u32> {
            self.protections.borrow().get(&page).copied()
        }

        fn protect(&self, page: u64, protection: u32) -> bool {
            self.protections.borrow_mut().get_mut(&page).map(|p| *p = protection).is_some()
        }

        fn digest(&self, page: u64) -> Option<u64> {
            self.protection(page)?;
            Some(digest_of(self.words.borrow().get(&self.memory(page)).copied().into_iter()))
        }

        fn take_log(&self, start: u64, len: u64) -> Option<Vec<u64>> {
            let mut log = self.log.as_ref()?.borrow_mut();
            let taken: Vec<u64> = log.range(start..start + len).copied().collect();
            taken.iter().for_each(|a| _ = log.remove(a));
            Some(taken)
        }

        fn peek_log(&self, start: u64, len: u64) -> Option<Vec<u64>> {
            Some(self.log.as_ref()?.borrow().range(start..start + len).copied().collect())
        }
    }

    /// A page written between every take is left writable after [`HOT`] takes, its writes still taken once each from
    /// the OS's record or else its bytes, and armed again after [`COOL`] takes find it unwritten, with a write that
    /// lands just before still taken.
    #[test]
    fn a_page_written_between_every_take_is_left_open_until_it_cools() {
        for logged in [true, false] {
            let os = Open::new(&[0x1000, 0x2000], logged);
            let mut p = Pages::default();
            p.arm(&os, 0x1000, 0x2000);
            for word in 1..=HOT as u64 {
                os.write(&mut p, 0x1000, word);
                assert_eq!(p.take_all_written(&os), [0x1000], "take {word}, logged {logged}");
            }
            assert_eq!(os.protection(0x1000), Some(RW), "left open, logged {logged}");
            assert_eq!(os.protection(0x2000), Some(RO), "a page never written stays armed");
            for word in 10..20 {
                assert_eq!(os.protection(0x1000), Some(RW), "still open, logged {logged}");
                os.write(&mut p, 0x1000, word);
                assert_eq!(p.take_all_written(&os), [0x1000], "written while open, logged {logged}");
                assert_eq!(p.take_all_written(&os), Vec::<u64>::new(), "taken once, logged {logged}");
            }
            for _ in 0..COOL / 2 {
                assert_eq!(p.take_all_written(&os), Vec::<u64>::new());
            }
            assert_eq!(os.protection(0x1000), Some(RW), "not cold yet, logged {logged}");
            os.write(&mut p, 0x1000, 99);
            p.cool(&os, (p.takes / COOL + 2) * COOL);
            assert_eq!(os.protection(0x1000), Some(RO), "armed again once cold, logged {logged}");
            assert_eq!(p.take_all_written(&os), [0x1000], "the write before arming is taken, logged {logged}");
            assert_eq!(p.take_all_written(&os), Vec::<u64>::new());
            os.write(&mut p, 0x1000, 100);
            assert_eq!(p.take_all_written(&os), [0x1000], "and the next one faults, logged {logged}");
        }
    }

    /// Memory written at its other address between every take is left writable at both after [`HOT`] takes, watched
    /// by its bytes, which see writes at either address, and armed again at both once cold.
    #[test]
    fn memory_written_at_its_other_address_between_every_take_is_left_open_until_it_cools() {
        let mut os = Open::new(&[A, B], true);
        os.same.insert(B, A);
        let mut p = Pages::default();
        p.mapped(&os, A, UNIT, 0x100_0000);
        p.mapped(&os, B, UNIT, 0x100_0000);
        p.arm(&os, A, 0x1000);
        assert_eq!(os.protection(B), Some(RO), "the shadow is armed");
        for word in 1..=HOT as u64 {
            os.write(&mut p, B, word);
            assert_eq!(p.take_all_written(&os), [A], "take {word}");
        }
        assert_eq!((os.protection(A), os.protection(B)), (Some(RW), Some(RW)), "open at both addresses");
        for word in 10..20 {
            os.write(&mut p, B, word);
            assert_eq!(p.take_all_written(&os), [A], "written at the shadow while open");
            os.write(&mut p, A, word + 100);
            assert_eq!(p.take_all_written(&os), [A], "and at the watched address");
            assert_eq!(p.take_all_written(&os), Vec::<u64>::new(), "taken once");
        }
        os.write(&mut p, B, 99);
        p.cool(&os, (p.takes / COOL + 2) * COOL);
        assert_eq!((os.protection(A), os.protection(B)), (Some(RO), Some(RO)), "armed again once cold");
        assert_eq!(p.take_all_written(&os), [A], "the write before arming is taken");
        os.write(&mut p, B, 100);
        assert_eq!(p.take_all_written(&os), [A], "and the next one faults at the shadow");
    }

    /// A page is hot by the rounds between takes of every range it is written in, whichever take finds it: rounds
    /// without one of those takes don't count, and rounds further apart than [`SPAN`] start the streak again.
    #[test]
    fn a_page_is_hot_by_rounds_in_a_row_it_is_written_in() {
        let os = Open::new(&[0x1000], true);
        let mut p = Pages::default();
        p.arm(&os, 0x1000, 0x1000);
        for word in 0..2 * HOT as u64 {
            os.write(&mut p, 0x1000, word);
            assert_eq!(p.take_written(&os, 0x1000, 0x1000), [0x1000]);
        }
        assert_eq!(os.protection(0x1000), Some(RO), "takes of one range alone are one round");
        for word in 0..2 * HOT as u64 {
            os.write(&mut p, 0x1000, word);
            assert_eq!(p.take_all_written(&os), [0x1000]);
            for _ in 0..SPAN {
                assert_eq!(p.take_all_written(&os), Vec::<u64>::new());
            }
        }
        assert_eq!(os.protection(0x1000), Some(RO), "rounds further apart than a streak spans");
        for word in 0..HOT as u64 {
            os.write(&mut p, 0x1000, word);
            assert_eq!(p.take_written(&os, 0x1000, 0x1000), [0x1000], "a heap's own take");
            os.write(&mut p, 0x1000, word + 100);
            assert_eq!(p.take_written(&os, 0x1000, 0x1000), [0x1000], "twice in one round");
            assert_eq!(p.take_all_written(&os), Vec::<u64>::new());
        }
        assert_eq!(os.protection(0x1000), Some(RW), "written in every round by takes of one range");
        os.write(&mut p, 0x1000, 7);
        assert_eq!(p.take_written(&os, 0x1000, 0x1000), [0x1000], "taken while open");
        assert_eq!(p.take_all_written(&os), Vec::<u64>::new(), "once");

        let os = Open::new(&[0x1000], true);
        let mut p = Pages::default();
        p.arm(&os, 0x1000, 0x1000);
        for word in 0..HOT as u64 {
            os.write(&mut p, 0x1000, word);
            assert_eq!(p.take_all_written(&os), [0x1000]);
            assert_eq!(p.take_all_written(&os), Vec::<u64>::new());
        }
        assert_eq!(os.protection(0x1000), Some(RW), "written every other round, as with two submits a frame");
    }

    #[test]
    fn writable_protections_have_a_read_only_form_with_their_other_bits() {
        assert_eq!(read_only(RW), Some(RO));
        assert_eq!(read_only(0x40), Some(0x20), "execute-read-write");
        assert_eq!(read_only(RW | GUARD | 0x400), Some(RO | GUARD | 0x400), "guard and write-combine stay");
        assert_eq!(read_only(RO), None);
        assert_eq!(read_only(0x01), None);
    }

    #[test]
    fn a_first_write_is_taken_once_and_armed_again() {
        let fake = os(&[(0x1000, RW), (0x2000, RW), (0x3000, RO)]);
        let mut p = Pages::default();
        p.arm(&fake, 0x1800, 0x2000);
        assert_eq!((fake.protection(0x1000), fake.protection(0x2000), fake.protection(0x3000)), (Some(RO), Some(RO), Some(RO)));
        assert!(p.fault(&fake, 0x2010), "the first write");
        assert_eq!(fake.protection(0x2000), Some(RW), "writable again");
        assert!(p.fault(&fake, 0x2020), "a racing write on the same page runs again");
        fake.protect(0x2000, 0x01);
        assert!(!p.fault(&fake, 0x2020), "unless the page isn't writable: then it's a real fault");
        fake.protect(0x2000, RW);
        assert!(!p.fault(&fake, 0x3000), "a page that was read-only before arming is a real fault");
        assert!(!p.fault(&fake, 0x9000), "and so is one nobody armed");
        assert_eq!(p.take_written(&fake, 0, 0x10000), [0x2000]);
        assert_eq!(fake.protection(0x2000), Some(RO), "armed again");
        assert_eq!(p.take_written(&fake, 0, 0x10000), Vec::<u64>::new());
    }

    #[test]
    fn a_page_the_title_makes_readable_again_counts_as_written() {
        let fake = os(&[(0x1000, RW)]);
        let mut p = Pages::default();
        p.arm(&fake, 0x1000, 0x1000);
        fake.protect(0x1000, 0x01);
        p.protected(&fake, 0x1000, 0x1000);
        assert_eq!(p.take_written(&fake, 0, 0x10000), Vec::<u64>::new(), "no access: nothing to take");
        fake.protect(0x1000, RW);
        p.protected(&fake, 0x1000, 0x1000);
        assert_eq!(fake.protection(0x1000), Some(RO), "armed again");
        assert_eq!(p.take_written(&fake, 0, 0x10000), [0x1000], "what a fill read as zeros is filled again");
        assert_eq!(p.take_written(&fake, 0, 0x10000), Vec::<u64>::new());
    }

    #[test]
    fn taking_every_range_at_once_takes_each_ones_writes() {
        let fake = os(&[(0x1000, RW), (0x2000, RW), (0x8000, RW)]);
        let mut p = Pages::default();
        p.arm(&fake, 0x1000, 0x2000);
        p.arm(&fake, 0x8000, 0x1000);
        assert!(p.fault(&fake, 0x2010) && p.fault(&fake, 0x8010));
        assert_eq!(p.take_all_written(&fake), [0x2000, 0x8000]);
        assert_eq!((fake.protection(0x2000), fake.protection(0x8000)), (Some(RO), Some(RO)), "armed again");
        assert_eq!(p.take_all_written(&fake), Vec::<u64>::new());
        let held = p.writing(&fake, 0x1000, 0x10);
        assert_eq!(p.take_all_written(&fake), Vec::<u64>::new(), "a page the Core is writing waits");
        p.written(held);
        assert_eq!(p.take_all_written(&fake), [0x1000]);
    }

    #[test]
    fn a_shadow_written_while_its_watched_address_is_uncommitted_is_armed_again_by_a_take() {
        let fake = os(&[(B, RW)]);
        let mut p = Pages::default();
        p.mapped(&fake, A, UNIT, 0x100_0000);
        p.mapped(&fake, B, UNIT, 0x100_0000);
        p.arm(&fake, A, 0x1000);
        assert_eq!(fake.protection(B), Some(RO), "the shadow is armed");
        assert!(p.fault(&fake, B));
        assert_eq!(p.take_written(&fake, A, 0x1000), Vec::<u64>::new(), "nothing written at the watched address");
        assert_eq!(p.written.len(), 1, "a range's take leaves the shadow written");
        assert_eq!(p.take_all_written(&fake), Vec::<u64>::new());
        assert!(p.written.is_empty(), "taking them all arms it again");
        assert_eq!(fake.protection(B), Some(RO));
    }

    #[test]
    fn a_guard_page_stays_one_and_its_protection_comes_back_whole() {
        let fake = os(&[(0x1000, RW | GUARD)]);
        let mut p = Pages::default();
        p.arm(&fake, 0x1000, 1);
        assert_eq!(fake.protection(0x1000), Some(RO | GUARD));
        fake.protect(0x1000, RO);
        assert!(p.fault(&fake, 0x1000), "the guard fired (the OS cleared it), then the write faulted");
        assert_eq!(fake.protection(0x1000), Some(RW | GUARD), "the protection it had before arming");
    }

    #[test]
    fn the_titles_own_protection_changes_keep_the_arming() {
        let fake = os(&[(0x1000, RW), (0x2000, RW)]);
        let mut p = Pages::default();
        p.arm(&fake, 0x1000, 0x2000);
        assert!(p.fault(&fake, 0x2000));
        assert_eq!(p.title_protection(0x1000), Some(RW), "the title sees its own protection");
        assert_eq!(p.title_protection(0x2000), None, "a written page has it already");
        fake.protect(0x1000, RO);
        p.protected(&fake, 0x1000, 0x1000);
        assert_eq!(p.title_protection(0x1000), None, "made read-only by the title: not armed");
        assert!(!p.fault(&fake, 0x1000), "so its writes are real faults");
        fake.protect(0x1000, 0x40);
        fake.protect(0x2000, RO);
        p.protected(&fake, 0x1000, 0x2000);
        assert_eq!(fake.protection(0x1000), Some(0x20), "writable again: armed again");
        assert_eq!(p.title_protection(0x1000), Some(0x40));
        assert_eq!(p.take_written(&fake, 0x1000, 0x2000), [0x2000], "still written");
        assert_eq!(fake.protection(0x2000), Some(RO), "with the title's protection, not armed: it isn't writable");
    }

    #[test]
    fn a_write_still_under_way_holds_its_pages_until_it_says_it_is_done() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        let fake = os(&[(0x1000, RW)]);
        let mut p = Pages::default();
        p.arm(&fake, 0x1000, 0x1000);
        let held = p.writing(&fake, 0x1000, 0x10);
        let done = Arc::new(AtomicBool::new(false));
        let seen = done.clone();
        p.pending(held, 0x40, Box::new(move || seen.load(Ordering::Relaxed)));
        assert_eq!(p.take_written(&fake, 0x1000, 0x1000), Vec::<u64>::new(), "the read is still pending");
        assert_eq!(fake.protection(0x1000), Some(RW));
        done.store(true, Ordering::Relaxed);
        assert_eq!(p.take_written(&fake, 0x1000, 0x1000), [0x1000]);
        assert!(p.pending.is_empty());
    }

    #[test]
    fn a_range_armed_while_the_core_writes_it_waits_for_the_write() {
        let fake = os(&[(0x1000, RW), (0x2000, RW)]);
        let mut p = Pages::default();
        let held = p.writing(&fake, 0x1000, 0x1010);
        p.arm(&fake, 0x1000, 0x2000);
        assert_eq!((fake.protection(0x1000), fake.protection(0x2000)), (Some(RW), Some(RW)), "the OS can still write both");
        assert_eq!(p.take_written(&fake, 0x1000, 0x2000), Vec::<u64>::new(), "not handed over while written");
        p.written(held);
        assert_eq!(p.take_written(&fake, 0x1000, 0x2000), [0x1000, 0x2000], "counted written, then armed");
        assert_eq!((fake.protection(0x1000), fake.protection(0x2000)), (Some(RO), Some(RO)));
    }

    #[test]
    fn finished_writes_are_let_go_without_a_take() {
        let fake = os(&[(0x1000, RW)]);
        let mut p = Pages::default();
        for _ in 0..3 {
            let write = p.writing(&fake, 0x1000, 0x10);
            p.pending(write, 0x40, Box::new(|| true));
        }
        assert_eq!((p.pending.len(), p.writes.len()), (1, 1), "each new write settles the ones before it");
    }

    #[test]
    fn a_read_reusing_an_overlapped_lets_the_earlier_one_go() {
        let fake = os(&[(0x1000, RW), (0x2000, RW)]);
        let mut p = Pages::default();
        p.arm(&fake, 0x1000, 0x2000);
        let first = p.writing(&fake, 0x1000, 0x10);
        p.pending(first, 0x40, Box::new(|| false));
        let second = p.writing(&fake, 0x2000, 0x10);
        p.pending(second, 0x40, Box::new(|| false));
        assert_eq!(p.take_written(&fake, 0x1000, 0x2000), [0x1000], "the first read is done; the second still runs");
    }

    #[test]
    fn a_query_stops_where_what_the_title_sees_changes() {
        let fake = os(&[(0x1000, RW), (0x2000, RW), (0x3000, RO), (0x4000, RO)]);
        let mut p = Pages::default();
        p.arm(&fake, 0x1000, 0x2000);
        assert_eq!(p.title_view(0x1000, 0x4000, RO), (RW, 0x2000), "armed pages, then the title's own read-only one");
        assert_eq!(p.title_view(0x3000, 0x2000, RO), (RO, 0x2000));
        assert_eq!(p.title_view(0x1000, 0x10, RO), (RW, 0x10), "never past what the OS said");
    }

    #[test]
    fn overlapping_ranges_keep_a_page_armed_until_the_last_lets_go() {
        let fake = os(&[(0x1000, RW), (0x2000, RW)]);
        let mut p = Pages::default();
        p.arm(&fake, 0x1000, 0x2000);
        p.arm(&fake, 0x2000, 0x1000);
        p.disarm(&fake, 0x1000, 0x2000);
        assert_eq!((fake.protection(0x1000), fake.protection(0x2000)), (Some(RW), Some(RO)));
        p.disarm(&fake, 0x2000, 0x1000);
        assert_eq!(fake.protection(0x2000), Some(RW));
        assert!(p.pages.is_empty());
    }

    #[test]
    fn the_cores_own_writes_and_unmapped_views_count_as_written() {
        let fake = os(&[(0x1000, RW), (0x2000, RW), (0x3000, RW)]);
        let mut p = Pages::default();
        p.arm(&fake, 0x1000, 0x3000);
        let held = p.writing(&fake, 0x1000, 0x10);
        assert_eq!(fake.protection(0x1000), Some(RW), "the OS can write it now");
        p.replaced(&fake, 0x3000, 0x1000);
        fake.0.borrow_mut().remove(&0x3000);
        assert_eq!(p.take_written(&fake, 0x1000, 0x3000), [0x3000], "the page being written waits");
        assert_eq!(fake.protection(0x1000), Some(RW), "and stays writable");
        p.written(held);
        assert_eq!(p.take_written(&fake, 0x1000, 0x3000), [0x1000]);
        assert_eq!(fake.protection(0x1000), Some(RO));
        assert!(!p.fault(&fake, 0x3000), "nothing mapped there: not armed");
        fake.0.borrow_mut().insert(0x3000, RW);
        p.replaced(&fake, 0x3000, 0x1000);
        assert_eq!(p.take_written(&fake, 0x3000, 0x1000), [0x3000], "mapped again: new contents");
        assert_eq!(fake.protection(0x3000), Some(RO), "and armed");
        p.replaced(&fake, 0x3000, 0x1000);
        assert_eq!(fake.protection(0x3000), Some(RW), "armed by a take before the remap's notice: writable again");
        assert!(p.fault(&fake, 0x3000), "a write racing it runs again");
        assert_eq!(p.take_written(&fake, 0x3000, 0x1000), [0x3000]);
        fake.protect(0x3000, 0x01);
        p.replaced(&fake, 0x3000, 0x1000);
        assert_eq!(fake.protection(0x3000), Some(0x01), "a new view's own protection isn't overwritten with an old one");
    }

    const A: u64 = 0x1_0000;
    const B: u64 = 0x5_0000;

    /// One memory at A and B, a host page of it at each.
    fn aliased() -> (Fake, Pages) {
        let fake = os(&[(A, RW), (B, RW)]);
        let mut p = Pages::default();
        p.mapped(&fake, A, UNIT, 0x100_0000);
        p.mapped(&fake, B, UNIT, 0x100_0000);
        (fake, p)
    }

    #[test]
    fn a_write_through_an_alias_of_a_watched_page_is_seen() {
        let (fake, mut p) = aliased();
        p.arm(&fake, A, 0x1000);
        assert_eq!((fake.protection(A), fake.protection(B)), (Some(RO), Some(RO)), "the alias is armed too");
        assert!(p.fault(&fake, B + 0x10));
        assert_eq!(fake.protection(B), Some(RW));
        assert_eq!(p.take_written(&fake, 0, 0x10_0000), [A], "written at the watched address, the shadow never handed over");
        assert_eq!((fake.protection(A), fake.protection(B)), (Some(RO), Some(RO)), "both armed again");
        assert!(p.fault(&fake, A));
        assert_eq!(fake.protection(B), Some(RO), "a write here leaves the alias armed");
        assert_eq!(p.take_written(&fake, A, 0x1000), [A]);
        p.disarm(&fake, A, 0x1000);
        assert_eq!((fake.protection(A), fake.protection(B)), (Some(RW), Some(RW)));
        assert!(p.pages.is_empty());
    }

    #[test]
    fn two_watched_addresses_of_one_memory_each_see_every_write() {
        let (fake, mut p) = aliased();
        p.arm(&fake, A, 0x1000);
        p.arm(&fake, B, 0x1000);
        assert!(p.fault(&fake, A));
        assert_eq!(p.take_written(&fake, B, 0x1000), [B], "seen at B");
        assert_eq!(fake.protection(A), Some(RO), "B's take arms A again, still written for A");
        assert!(p.fault(&fake, A), "the next write through A");
        assert_eq!(p.take_written(&fake, A, 0x1000), [A], "A's first write isn't lost to B's take");
        assert_eq!(p.take_written(&fake, B, 0x1000), [B]);
        p.disarm(&fake, A, 0x1000);
        assert_eq!(fake.protection(A), Some(RO), "a shadow while B is watched");
        p.disarm(&fake, B, 0x1000);
        assert!(p.pages.is_empty());
        assert_eq!((fake.protection(A), fake.protection(B)), (Some(RW), Some(RW)));
    }

    #[test]
    fn a_page_written_through_its_alias_is_still_the_trackers_to_give_back() {
        let (fake, mut p) = aliased();
        p.arm(&fake, A, 0x1000);
        assert!(p.fault(&fake, B));
        assert_eq!(fake.protection(A), Some(RO), "written, still armed");
        assert_eq!(p.title_protection(A), Some(RW), "the title is told its own protection");
        let held = p.writing(&fake, A, 0x10);
        assert_eq!(fake.protection(A), Some(RW), "the OS can write it");
        p.written(held);
        p.disarm(&fake, A, 0x1000);
        assert_eq!((fake.protection(A), fake.protection(B)), (Some(RW), Some(RW)), "disarmed written, both writable again");
        assert!(p.pages.is_empty() && p.written.is_empty());
    }

    #[test]
    fn a_write_under_way_through_an_alias_holds_the_watched_page() {
        let (fake, mut p) = aliased();
        p.arm(&fake, A, 0x1000);
        let held = p.writing(&fake, B, 0x10);
        assert_eq!(p.take_written(&fake, A, 0x1000), Vec::<u64>::new(), "waits for the write through B");
        p.written(held);
        assert_eq!(p.take_written(&fake, A, 0x1000), [A]);
    }

    #[test]
    fn the_title_protecting_a_page_written_through_its_alias_keeps_it_watched() {
        let (fake, mut p) = aliased();
        p.arm(&fake, A, 0x1000);
        p.arm(&fake, B, 0x1000);
        assert!(p.fault(&fake, A));
        assert_eq!(p.take_written(&fake, B, 0x1000), [B]);
        assert_eq!(fake.protection(A), Some(RO), "armed again by B's take");
        fake.protect(A, RW);
        p.protected(&fake, A, 0x1000);
        assert_eq!(fake.protection(A), Some(RO), "the title's change keeps it armed");
        assert_eq!(p.take_written(&fake, A, 0x1000), [A], "and still written");
    }

    #[test]
    fn an_alias_mapped_or_unmapped_while_watched_joins_or_leaves() {
        let fake = os(&[(A, RW), (B, RW)]);
        let mut p = Pages::default();
        p.mapped(&fake, A, UNIT, 0x100_0000);
        p.arm(&fake, A, 0x1000);
        assert_eq!(fake.protection(B), Some(RW), "nothing else holds it yet");
        p.mapped(&fake, B, UNIT, 0x100_0000);
        assert_eq!(fake.protection(B), Some(RO), "a new alias is armed");
        assert!(p.fault(&fake, B));
        p.unmapped(&fake, B, UNIT);
        assert_eq!(p.take_written(&fake, A, 0x1000), [A]);
        assert!(!p.pages.contains_key(&B), "the shadow goes with its view");
        p.disarm(&fake, A, 0x1000);
        p.unmapped(&fake, A, UNIT);
        assert!(p.pages.is_empty() && p.units.is_empty() && p.memory.is_empty());
    }

    /// Memory committed on use can't be armed while it's only reserved: once it's committed, at
    /// any address holding it, the watched address and its alias are armed, and a write through the
    /// alias is seen where it is watched.
    #[test]
    fn memory_committed_after_it_was_watched_is_armed_then() {
        let fake = os(&[]);
        let mut p = Pages::default();
        p.mapped(&fake, A, UNIT, 0x100_0000);
        p.mapped(&fake, B, UNIT, 0x100_0000);
        p.arm(&fake, A, 0x1000);
        assert_eq!(p.pages[&A].state, State::Unarmed, "reserved, nothing to arm");
        fake.0.borrow_mut().extend([(A, RW), (B, RW)]);
        p.backed(&fake, 0x100_0000, UNIT);
        assert_eq!((fake.protection(A), fake.protection(B)), (Some(RO), Some(RO)), "armed once committed");
        assert!(p.fault(&fake, B));
        assert_eq!(p.take_written(&fake, A, 0x1000), [A]);
        p.disarm(&fake, A, 0x1000);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::ffi::c_void;
    use std::sync::atomic::Ordering;

    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::{CloseHandle, EXCEPTION_ACCESS_VIOLATION, HANDLE, INVALID_HANDLE_VALUE};
    use windows::Win32::Storage::FileSystem::ReadFile;
    use windows::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_POINTERS, EXCEPTION_RECORD};
    use windows::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
    };

    use super::windows_os::{CONTINUE_SEARCH, Host, on_exception, resident_protection};
    use super::*;

    /// A view of a pagefile section, as xmem maps title memory.
    struct View(HANDLE, u64);

    impl View {
        fn new(len: usize) -> View {
            // SAFETY: a pagefile-backed section and a view of all of it, released on drop.
            unsafe {
                let section = CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, len as u32, None).unwrap();
                let view = MapViewOfFile(section, FILE_MAP_ALL_ACCESS, 0, 0, len);
                assert!(!view.Value.is_null());
                View(section, view.Value as u64)
            }
        }

        fn write(&self, offset: u64, value: u8) {
            // SAFETY: inside the view, which is mapped read-write (armed pages fault once, then run again).
            unsafe { ((self.1 + offset) as *mut u8).write_volatile(value) };
        }
    }

    impl Drop for View {
        fn drop(&mut self) {
            // SAFETY: the view and section this value made.
            unsafe {
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.1 as *mut c_void });
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// A page's protection reads the same from the working set as from `VirtualQuery`, for
    /// resident pages of a view and of private memory, write-combined too, and for ones that aren't
    /// resident.
    #[test]
    fn a_pages_protection_is_what_virtual_query_says() {
        use windows::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_PROTECTION_FLAGS, PAGE_READONLY, PAGE_WRITECOMBINE,
            VirtualAlloc, VirtualFree, VirtualProtect, VirtualQuery,
        };
        let queried = |at: u64| {
            let mut m = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: queries this process's own address space into `m`.
            unsafe { VirtualQuery(Some(at as *const c_void), &mut m, size_of::<MEMORY_BASIC_INFORMATION>()) };
            (m.State == MEM_COMMIT).then_some(m.Protect.0)
        };
        let view = View::new(4 * PAGE);
        view.write(0, 1);
        let mut was = PAGE_PROTECTION_FLAGS::default();
        // SAFETY: one page of the view, made read-only and then read.
        unsafe {
            VirtualProtect((view.1 + 2 * P) as *const c_void, PAGE, PAGE_READONLY, &mut was).unwrap();
            ((view.1 + 2 * P) as *const u8).read_volatile();
        }
        // SAFETY: a private write-combined page, written, released below.
        let wc = unsafe { VirtualAlloc(None, PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE | PAGE_WRITECOMBINE) } as u64;
        assert_ne!(wc, 0);
        // SAFETY: committed read-write above.
        unsafe { (wc as *mut u8).write_volatile(1) };
        for (at, what) in [(view.1, "written"), (view.1 + P, "never touched"), (view.1 + 2 * P, "read-only"), (wc, "write-combined")] {
            assert_eq!(Host.protection(at), queried(at), "{what}");
        }
        for at in [view.1, view.1 + 2 * P, wc] {
            assert_eq!(resident_protection(at), queried(at), "read from the working set");
        }
        assert_eq!(resident_protection(view.1 + P), None, "a page never touched isn't resident");
        assert_eq!(Host.protection(wc), Some(PAGE_READWRITE.0 | PAGE_WRITECOMBINE.0));
        // SAFETY: the page allocated above.
        unsafe { VirtualFree(wc as *mut c_void, 0, MEM_RELEASE).unwrap() };
    }

    #[test]
    fn writes_to_a_section_view_from_any_thread_are_seen_once_each() {
        let view = View::new(8 * PAGE);
        let base = view.1;
        arm(base, 8 * P);
        assert_eq!(Host.protection(base).map(|p| p & 0xff), Some(0x02), "armed pages are read-only");
        let faults = STATS.faults.load(Ordering::Relaxed);
        view.write(10, 1);
        view.write(20, 2);
        let at = base + 5 * P + 7;
        xsemu_telemetry::thread::spawn("memory.watch-test", xsemu_telemetry::thread::Role::Other, move || {
            // SAFETY: inside the view, which outlives this thread (joined below).
            unsafe { (at as *mut u8).write_volatile(3) };
        })
        .unwrap()
        .join()
        .unwrap();
        assert!(STATS.faults.load(Ordering::Relaxed) >= faults + 2, "one fault per page");
        assert_eq!(take_written(base, 8 * P), [base, base + 5 * P]);
        assert_eq!(Host.protection(base + 5 * P).map(|p| p & 0xff), Some(0x02), "armed again");
        // SAFETY: inside the view.
        assert_eq!(unsafe { ((base + 5 * P + 7) as *const u8).read_volatile() }, 3, "the write went through");
        view.write(P + 1, 4);
        assert_eq!(take_written(base, 8 * P), [base + P]);
        disarm(base, 8 * P);
        assert_eq!(Host.protection(base).map(|p| p & 0xff), Some(0x04));
    }

    #[test]
    fn a_read_into_an_armed_page_by_the_os_needs_writing_first() {
        let view = View::new(2 * PAGE);
        let base = view.1;
        let path = std::env::temp_dir().join(format!("xsemu-watch-{}", std::process::id()));
        std::fs::write(&path, [7u8; 64]).unwrap();
        let opened = std::fs::File::open(&path).unwrap();
        let file = HANDLE(opened.as_raw_handle());
        // SAFETY: the view's first 64 bytes, committed.
        let into = unsafe { std::slice::from_raw_parts_mut(base as *mut u8, 64) };
        arm(base, 2 * P);
        // SAFETY: a synchronous read of an open file into memory this test owns.
        assert!(unsafe { ReadFile(file, Some(into), None, None) }.is_err(), "the kernel can't write a read-only page");
        let held = writing(base, 64);
        assert_eq!(take_written(base, 2 * P), Vec::<u64>::new(), "not handed over while the Core writes it");
        // SAFETY: as above.
        unsafe { ReadFile(file, Some(into), None, None) }.unwrap();
        assert_eq!(into[63], 7);
        drop(held);
        assert_eq!(take_written(base, 2 * P), [base]);
        disarm(base, 2 * P);
        drop(opened);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn faults_that_arent_first_writes_go_on_to_the_crash_handler() {
        let view = View::new(2 * PAGE);
        let base = view.1;
        arm(base, P);
        let ask = |kind: usize, address: u64| {
            let mut record = EXCEPTION_RECORD { ExceptionCode: EXCEPTION_ACCESS_VIOLATION, NumberParameters: 2, ..Default::default() };
            record.ExceptionInformation[0] = kind;
            record.ExceptionInformation[1] = address as usize;
            let mut context = CONTEXT::default();
            let mut pointers = EXCEPTION_POINTERS { ExceptionRecord: &mut record, ContextRecord: &mut context };
            // SAFETY: a well-formed record and context that outlive the call.
            unsafe { on_exception(&mut pointers) }
        };
        assert_eq!(ask(0, base), CONTINUE_SEARCH, "a read");
        assert_eq!(ask(8, base), CONTINUE_SEARCH, "an execute");
        assert_eq!(ask(1, base + P), CONTINUE_SEARCH, "a write to a page nobody armed");
        assert_eq!(ask(1, 0x10), CONTINUE_SEARCH, "a null-page write");
        disarm(base, P);
    }

    #[test]
    fn a_titles_own_write_record_is_never_read_or_cleared_by_the_tracker() {
        use windows::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, VIRTUAL_ALLOCATION_TYPE, VirtualAlloc, VirtualFree};
        // SAFETY: a fresh allocation of our own, with its writes recorded.
        let base =
            unsafe { VirtualAlloc(None, 0x2000, MEM_RESERVE | MEM_COMMIT | VIRTUAL_ALLOCATION_TYPE(0x20_0000), PAGE_READWRITE) } as u64;
        assert_ne!(base, 0);
        // SAFETY: a committed, writable page of it.
        unsafe { (base as *mut u8).write_volatile(1) };
        assert_eq!(Host.peek_log(base, 0x2000), Some(vec![base]), "the Core's to read");
        titles_own_log(base, 0x2000);
        assert_eq!(Host.take_log(base, 0x1000), None, "the title's: left alone");
        titles_own_log_released(base);
        assert_eq!(Host.take_log(base, 0x2000), Some(vec![base]), "and still there");
        // SAFETY: the allocation above.
        unsafe { VirtualFree(base as *mut c_void, 0, MEM_RELEASE) }.unwrap();
    }

    #[test]
    fn an_armed_guard_page_stays_a_guard_page() {
        let view = View::new(PAGE);
        let base = view.1;
        assert!(Host.protect(base, 0x04 | 0x100));
        arm(base, P);
        assert_eq!(Host.protection(base), Some(0x02 | 0x100));
        disarm(base, P);
        assert_eq!(Host.protection(base), Some(0x04 | 0x100));
        assert!(Host.protect(base, 0x04));
    }
}
