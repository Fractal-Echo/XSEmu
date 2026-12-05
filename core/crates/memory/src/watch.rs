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

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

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
    /// Whether the counts below are: diagnostics, off until the activity log turns them on.
    pub detail: AtomicBool,
    /// Those pages' bytes read and digested to see whether they changed.
    pub digests: AtomicU64,
    /// Time spent taking written pages, digests included.
    pub take_ns: AtomicU64,
    /// Pages the faults opened: each fault opens the armed pages around it in its 64 KiB unit.
    pub opened: AtomicU64,
    /// Of the time in those faults, the time they spent waiting before they could open their
    /// pages: for another's change of their unit under way, and for the tracker where only it can
    /// open the page.
    pub fault_wait_ns: AtomicU64,
    /// Write faults the handler passed on as not the tracker's (pages it doesn't watch, or
    /// that aren't writable).
    pub passed: AtomicU64,
    /// Time the handler spent on them before passing them on.
    pub passed_ns: AtomicU64,
    /// Of the pages faults opened, those in memory that records its writes, whose writes a take
    /// could read from that record instead of faulting.
    pub opened_logged: AtomicU64,
    /// Faults only the tracker could take, under its lock (a page armed with another protection
    /// than the rest of its unit).
    pub fault_locks: AtomicU64,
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
    opened: AtomicU64::new(0),
    fault_wait_ns: AtomicU64::new(0),
    passed: AtomicU64::new(0),
    passed_ns: AtomicU64::new(0),
    fault_locks: AtomicU64::new(0),
    opened_logged: AtomicU64::new(0),
};

/// Writes to watched pages the fault path passed on, each an access violation the title then
/// sees, with the newest few, and the opens that went another way than planned: kept whatever
/// the settings, as each is rare.
pub struct Refusals {
    count: AtomicU64,
    /// The newest refusals: each a page with why in its low bits ([`Refusals::WHY`]), and the
    /// page's protection then (`u64::MAX`: none).
    last: [AtomicU64; 4],
    protections: [AtomicU64; 4],
    /// Runs the OS wouldn't open in one change, opened a page alone.
    runs_refused: AtomicU64,
    /// Faults continued without opening anything, another fault having opened the page first:
    /// counted while [`Stats::detail`] is on.
    reruns: AtomicU64,
}

pub static REFUSALS: Refusals = Refusals {
    count: AtomicU64::new(0),
    last: [const { AtomicU64::new(0) }; 4],
    protections: [const { AtomicU64::new(0) }; 4],
    runs_refused: AtomicU64::new(0),
    reruns: AtomicU64::new(0),
};

impl Refusals {
    const WHY: [&str; 4] = ["?", "the OS refused to open it", "opened before but not writable now", "the tracker couldn't open it"];

    fn note(&self, at: u64, why: u64, protection: Option<u32>) {
        let k = (self.count.fetch_add(1, Ordering::Relaxed) % 4) as usize;
        self.last[k].store(at | why, Ordering::Relaxed);
        self.protections[k].store(protection.map_or(u64::MAX, u64::from), Ordering::Relaxed);
    }
}

/// Lines for the stop notes: what the fault path refused or did another way than planned.
pub fn status() -> Vec<String> {
    let r = &REFUSALS;
    let count = r.count.load(Ordering::Relaxed);
    let mut lines = vec![format!(
        "write tracking: {count} writes to watched pages passed on, {} runs opened a page alone, {} faults continued on a page opened first",
        r.runs_refused.load(Ordering::Relaxed),
        r.reruns.load(Ordering::Relaxed)
    )];
    for k in (count.saturating_sub(4)..count).map(|n| (n % 4) as usize) {
        let (last, protection) = (r.last[k].load(Ordering::Relaxed), r.protections[k].load(Ordering::Relaxed));
        let protection = if protection == u64::MAX { "none".to_owned() } else { format!("{protection:#x}") };
        lines.push(format!(
            "write tracking: passed on {:#x}: {}, protection {protection}",
            last & !(P - 1),
            Refusals::WHY[(last & 3) as usize]
        ));
    }
    lines
}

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
    /// [`Os::protection`] of each of `pages`.
    fn protections(&self, pages: &[u64]) -> Vec<Option<u32>> {
        pages.iter().map(|&p| self.protection(p)).collect()
    }
    /// Sets the protection of every page of `[start, start + len)` in one change; false when the
    /// OS refused (a page not committed, or a range across allocations or views).
    fn protect_run(&self, start: u64, len: u64, protection: u32) -> bool {
        let mut pages = (start..start + len).step_by(PAGE);
        pages.clone().all(|p| self.protection(p).is_some()) && pages.all(|p| self.protect(p, protection))
    }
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

/// Bits of a [`Unit`]'s word: bit k of each mask is the unit's k-th page.
const ARMED: u64 = 0xffff;
const ODD: u32 = 16;
const OPENED: u32 = 32;
const BUSY: u64 = 1 << 48;
const QUEUED: u64 = 1 << 49;
/// Counts the unit's protection changes begun, in the word's top bits.
const CHANGE: u64 = 1 << 50;
/// Units in a leaf of [`Units`] (256 MiB of addresses), and leaves in the console's address space.
const LEAF: usize = 4096;
const LEAVES: usize = (crate::console::ADDRESS_END >> 16) as usize / LEAF;
const NONE: u32 = u32::MAX;

/// What the fault path knows of one 64 KiB unit, read and changed without the tracker's lock.
#[derive(Default)]
struct Unit {
    /// Its pages armed to open to `protection`, those armed with another protection (which only
    /// the tracker opens), the pages faults opened that the tracker hasn't seen yet, whether a
    /// protection change of the unit is under way ([`BUSY`]), whether it is queued, and how many
    /// changes have begun ([`CHANGE`]).
    word: AtomicU64,
    protection: AtomicU32,
    /// Its pages armed or written: a write to one that faults runs again once it is writable.
    open: AtomicU32,
    /// The unit queued after it.
    next: AtomicU32,
}

fn wait(spins: &mut u32) {
    *spins += 1;
    if *spins < 64 { std::hint::spin_loop() } else { std::thread::yield_now() }
}

impl Unit {
    /// Takes the unit for a protection change of the tracker's, once no fault's is under way.
    fn lock(&self) {
        let mut spins = 0;
        loop {
            let w = self.word.load(Ordering::Relaxed);
            let to = (w | BUSY).wrapping_add(CHANGE);
            if w & BUSY == 0 && self.word.compare_exchange_weak(w, to, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                return;
            }
            wait(&mut spins);
        }
    }

    fn unlock(&self) {
        self.word.fetch_and(!BUSY, Ordering::Release);
    }

    /// Changes the word by `f`, giving what it was: at once while the tracker holds the unit, else
    /// once no fault's change is under way, so the tracker never sees or undoes half of one.
    fn update(&self, held: bool, f: impl Fn(u64) -> u64) -> u64 {
        let mut spins = 0;
        loop {
            let w = self.word.load(Ordering::Acquire);
            if !held && w & BUSY != 0 {
                wait(&mut spins);
                continue;
            }
            if self.word.compare_exchange_weak(w, f(w), Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                return w;
            }
        }
    }
}

/// The run of set bits of `mask` around bit `k`.
fn run_around(mask: u64, k: u32) -> u64 {
    let (mut lo, mut hi) = (k, k + 1);
    while lo > 0 && mask & (1 << (lo - 1)) != 0 {
        lo -= 1;
    }
    while hi < 16 && mask & (1 << hi) != 0 {
        hi += 1;
    }
    ((1 << (hi - lo)) - 1) << lo
}

/// The fault path's view of the watched pages, so a fault never waits for the tracker: a
/// [`Unit`] per 64 KiB of the console's address space, in leaves made as pages are armed and
/// kept while this lives, and the units whose pages faults opened, queued for the tracker.
pub struct Units {
    leaves: Box<[AtomicPtr<Unit>]>,
    queue: AtomicU32,
}

impl Default for Units {
    fn default() -> Units {
        let _scope = owner_scope(Owner::CoreHeap);
        Units { leaves: (0..LEAVES).map(|_| AtomicPtr::new(std::ptr::null_mut())).collect(), queue: AtomicU32::new(NONE) }
    }
}

impl Drop for Units {
    fn drop(&mut self) {
        for leaf in self.leaves.iter().map(|l| l.load(Ordering::Acquire)).filter(|l| !l.is_null()) {
            // SAFETY: made by `make` from a boxed slice of LEAF units, dropped once here.
            drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(leaf, LEAF)) });
        }
    }
}

impl Units {
    fn index(at: u64) -> Option<usize> {
        let index = (at >> 16) as usize;
        (index < LEAVES * LEAF).then_some(index)
    }

    fn get(&self, index: usize) -> Option<&Unit> {
        let leaf = self.leaves[index / LEAF].load(Ordering::Acquire);
        // SAFETY: a leaf once made holds LEAF units and lives as long as `self`.
        (!leaf.is_null()).then(|| unsafe { &*leaf.add(index % LEAF) })
    }

    /// The unit at `index`, its leaf made if it has none; only the tracker makes leaves.
    fn make(&self, index: usize) -> &Unit {
        let slot = &self.leaves[index / LEAF];
        let mut leaf = slot.load(Ordering::Acquire);
        if leaf.is_null() {
            let _scope = owner_scope(Owner::CoreHeap);
            leaf = Box::into_raw((0..LEAF).map(|_| Unit::default()).collect::<Box<[Unit]>>()).cast::<Unit>();
            slot.store(leaf, Ordering::Release);
        }
        // SAFETY: as in `get`.
        unsafe { &*leaf.add(index % LEAF) }
    }

    fn push(&self, index: usize, unit: &Unit) {
        let mut head = self.queue.load(Ordering::Relaxed);
        loop {
            unit.next.store(head, Ordering::Relaxed);
            match self.queue.compare_exchange_weak(head, index as u32, Ordering::Release, Ordering::Relaxed) {
                Ok(_) => return,
                Err(now) => head = now,
            }
        }
    }

    /// A write to `address` faulted. `Some(true)` when it opened the run of armed pages around
    /// it in its unit, each to the unit's protection in one change (the page alone where the OS
    /// refuses the run), or found its page opened since: the write runs again. `Some(false)` when
    /// the page isn't the tracker's to open. `None` when only the tracker can say: a page armed
    /// with another protection, or an address past the console's.
    pub fn open(&self, os: &impl Os, address: u64) -> Option<bool> {
        let mut waited = 0;
        let opened = self.open_waiting(os, address, &mut waited);
        if opened == Some(true) && waited != 0 {
            STATS.fault_wait_ns.fetch_add(waited, Ordering::Relaxed);
        }
        opened
    }

    /// [`Units::open`], adding the time it waited for another's change of the unit to `waited`
    /// where [`Stats::detail`] is on.
    fn open_waiting(&self, os: &impl Os, address: u64, waited_ns: &mut u64) -> Option<bool> {
        let index = Self::index(address)?;
        let Some(unit) = self.get(index) else { return Some(false) };
        let at = address & !(P - 1);
        let k = ((at >> 12) & 15) as u32;
        let (mut spins, mut waited) = (0, None);
        let mut counted = |waited: &mut Option<std::time::Instant>| {
            if let Some(since) = waited.take() {
                *waited_ns += since.elapsed().as_nanos() as u64;
            }
        };
        loop {
            let w = unit.word.load(Ordering::Acquire);
            if w & BUSY != 0 {
                if waited.is_none() && STATS.detail.load(Ordering::Relaxed) {
                    waited = Some(std::time::Instant::now());
                }
                wait(&mut spins);
                continue;
            }
            if w & (1 << k) == 0 {
                counted(&mut waited);
                if w >> ODD & (1 << k) != 0 {
                    return None;
                }
                // Opened by another fault: the write runs again if the page is writable, unless a
                // change of the unit began meanwhile (armed again), when it is asked again.
                let open = unit.open.load(Ordering::Acquire) & (1 << k) != 0;
                let protection = if open { os.protection(at) } else { None };
                let writable = protection.is_some_and(|p| read_only(p).is_some());
                let now = unit.word.load(Ordering::Acquire);
                if now & BUSY != 0 || now / CHANGE != w / CHANGE {
                    continue;
                }
                if open && !writable {
                    REFUSALS.note(at, 2, protection);
                } else if writable && STATS.detail.load(Ordering::Relaxed) {
                    REFUSALS.reruns.fetch_add(1, Ordering::Relaxed);
                }
                return Some(writable);
            }
            // The run counts as opened, and its unit as queued, before any of it is writable: a
            // take that begins once another thread's write landed on it waits for this change and
            // hands the run over.
            let run = run_around(w & ARMED, k);
            let claimed = ((w | BUSY | QUEUED | run << OPENED) & !run).wrapping_add(CHANGE);
            if unit.word.compare_exchange_weak(w, claimed, Ordering::AcqRel, Ordering::Relaxed).is_err() {
                continue;
            }
            if w & QUEUED == 0 {
                self.push(index, unit);
            }
            counted(&mut waited);
            let protection = unit.protection.load(Ordering::Relaxed);
            let first = (at & !(UNIT - 1)) + u64::from(run.trailing_zeros()) * P;
            let len = u64::from(run.count_ones()) * P;
            let whole = len > P && os.protect_run(first, len, protection);
            if len > P && !whole {
                REFUSALS.runs_refused.fetch_add(1, Ordering::Relaxed);
            }
            let opened = if whole {
                run
            } else if os.protect(at, protection) {
                1 << k
            } else {
                REFUSALS.note(at, 1, os.protection(at));
                0
            };
            let back = run & !opened;
            if back != 0 {
                unit.word.fetch_or(back, Ordering::Relaxed);
            }
            unit.word.fetch_and(!(back << OPENED | BUSY), Ordering::Release);
            if STATS.detail.load(Ordering::Relaxed) {
                STATS.opened.fetch_add(u64::from(opened.count_ones()), Ordering::Relaxed);
            }
            return Some(opened != 0);
        }
    }
}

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
    /// The units at addresses of the Core's own ([`Pages::core_mapped`]): never armed, since only
    /// the Core writes through them, under [`Pages::writing`].
    quiet: BTreeSet<u64>,
    /// What faults read of the armed pages without the tracker's lock, kept by [`Pages::set`].
    fast: Arc<Units>,
    /// The units this tracker holds for a protection change of its own ([`Pages::holding`]).
    held: BTreeSet<usize>,
}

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
        let (was, protection) = (page.state, page.protection);
        if was == State::Armed {
            self.armed -= 1;
        }
        page.state = to;
        self.mark(at, was, to, protection);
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

    /// Keeps the fault path's unit of the page at `at` up to date as it moves from `from` to
    /// `to`: one entering [`State::Armed`] is read-only already, under a unit held for the change,
    /// and one leaving it has its access back already.
    fn mark(&mut self, at: u64, from: State, to: State, protection: u32) {
        let (was, now) = (from == State::Armed, to == State::Armed);
        let open = |s: State| matches!(s, State::Armed | State::Written);
        let Some(index) = Units::index(at).filter(|_| was || now || open(from) != open(to)) else { return };
        let unit = self.fast.make(index);
        let held = self.held.contains(&index);
        debug_assert!(held || !now, "a page is armed only in a unit held for it");
        let bit = 1_u64 << ((at >> 12) & 15);
        if open(to) {
            unit.open.fetch_or(bit as u32, Ordering::Release);
        } else {
            unit.open.fetch_and(!(bit as u32), Ordering::Release);
        }
        if !was && !now {
            return;
        }
        let to = if !now {
            0
        } else if unit.word.load(Ordering::Acquire) & ARMED & !bit == 0 {
            unit.protection.store(protection, Ordering::Relaxed);
            bit
        } else if unit.protection.load(Ordering::Relaxed) == protection {
            bit
        } else {
            bit << ODD
        };
        unit.update(held, |w| (w & !(bit | bit << ODD)) | to);
    }

    /// Runs `f` holding the units of the watched pages of `range`, so no fault changes their
    /// protection meanwhile; units held already stay held.
    fn holding<R>(&mut self, range: std::ops::Range<u64>, f: impl FnOnce(&mut Self) -> R) -> R {
        let units = Arc::clone(&self.fast);
        let mut took: Vec<usize> = Vec::new();
        for &at in self.pages.range(range).map(|(a, _)| a) {
            if let Some(index) = Units::index(at)
                && took.last() != Some(&index)
                && !self.held.contains(&index)
            {
                took.push(index);
            }
        }
        for &index in &took {
            units.make(index).lock();
            self.held.insert(index);
        }
        let r = f(self);
        for &index in &took {
            self.held.remove(&index);
            units.make(index).unlock();
        }
        r
    }

    /// Takes in what faults opened since the tracker last looked: each page is written, and
    /// written through to every watched address of its memory.
    fn drain(&mut self, os: &impl Os) {
        let _scope = owner_scope(Owner::CoreHeap);
        let units = Arc::clone(&self.fast);
        let mut index = units.queue.swap(NONE, Ordering::AcqRel);
        while index != NONE {
            let unit = units.get(index as usize).expect("queued");
            let next = unit.next.load(Ordering::Relaxed);
            let w = unit.update(self.held.contains(&(index as usize)), |w| w & !(QUEUED | ARMED << OPENED));
            let base = u64::from(index) << 16;
            let mut opened = (w >> OPENED) & ARMED;
            if opened != 0
                && STATS.detail.load(Ordering::Relaxed)
                && os.peek_log(base + u64::from(opened.trailing_zeros()) * P, P).is_some()
            {
                STATS.opened_logged.fetch_add(u64::from(opened.count_ones()), Ordering::Relaxed);
            }
            while opened != 0 {
                let k = opened.trailing_zeros();
                opened &= opened - 1;
                let at = base + u64::from(k) * P;
                let armed = unit.word.load(Ordering::Acquire) & (1 << k) != 0;
                match self.pages.get(&at) {
                    Some(p) if p.state == State::Armed && !armed => self.set(at, State::Written),
                    Some(_) => {
                        self.written.insert(at);
                    }
                    None => {}
                }
                self.written_through(at);
            }
            index = next;
        }
    }

    /// Stops tracking the page at `at`, as it is.
    fn forget(&mut self, at: u64) {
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
            if self.quiet.contains(&(page & !(UNIT - 1))) {
                continue;
            }
            match self.pages.get(&page).copied() {
                None => {
                    self.pages.insert(page, Page { protection: 0, state: State::Unarmed, arms: 0 });
                    self.arm_page(os, page);
                }
                Some(p) if p.state == State::Written && !self.held(page) => {
                    if p.arms == 0 {
                        self.written.remove(&page);
                        self.arm_page(os, page);
                    } else {
                        self.holding(page..page + P, |s| {
                            if let Some(ro) = read_only(p.protection).filter(|_| os.protection(page) == Some(p.protection))
                                && os.protect(page, ro)
                            {
                                s.set(page, State::Armed);
                            }
                        });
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
        self.holding(at..at + P, |s| s.arm_held(os, at));
    }

    fn arm_held(&mut self, os: &impl Os, at: u64) {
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

    /// Whether the page at `at` starts a 64 KiB unit that is mapped ([`Pages::mapped`]) or follows one: each mapped
    /// view is an allocation of its own, which one protection change can't span.
    fn view_edge(&self, at: u64) -> bool {
        at.is_multiple_of(UNIT) && (self.memory.contains_key(&at) || self.memory.contains_key(&(at - UNIT)))
    }

    /// [`Pages::arm_page`] for each of `pages`, in address order: the OS is asked about them
    /// all at once, and each run of adjoining pages with one protection is made read-only in one
    /// change, page by page only where the OS refuses the run.
    fn arm_pages(&mut self, os: &impl Os, pages: &[u64]) {
        if pages.is_empty() {
            return;
        }
        let now = os.protections(pages);
        let read_only_at = |s: &Self, k: usize| now[k].and_then(read_only).filter(|_| !s.held(pages[k]));
        let mut i = 0;
        while i < pages.len() {
            let Some(to) = read_only_at(self, i) else {
                self.arm_page(os, pages[i]);
                i += 1;
                continue;
            };
            let mut j = i + 1;
            while j < pages.len()
                && pages[j] == pages[j - 1] + P
                && !self.view_edge(pages[j])
                && now[j] == now[i]
                && read_only_at(self, j).is_some()
            {
                j += 1;
            }
            let run = &pages[i..j];
            let open = now[i].expect("writable");
            self.holding(run[0]..run[run.len() - 1] + P, |s| {
                let whole = run.len() > 1 && os.protect_run(run[0], run.len() as u64 * P, to);
                for &at in run {
                    if whole || os.protect(at, to) {
                        s.pages.get_mut(&at).expect("watched").protection = open;
                        s.set(at, State::Armed);
                    } else {
                        s.arm_page(os, at);
                    }
                }
            });
            i = j;
        }
    }

    /// Watches every page of `[address, address + len)` for writes.
    pub fn arm(&mut self, os: &impl Os, address: u64, len: u64) {
        let _scope = owner_scope(Owner::CoreHeap);
        self.settle();
        self.drain(os);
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
        self.drain(os);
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
    /// is armed again on the way and let go of, its writes already counted at its armed addresses.
    pub fn take_all_written(&mut self, os: &impl Os) -> Vec<u64> {
        self.take(os, 0..u64::MAX)
    }

    fn take(&mut self, os: &impl Os, range: std::ops::Range<u64>) -> Vec<u64> {
        let _scope = owner_scope(Owner::CoreHeap);
        self.settle();
        self.drain(os);
        let shadows: Vec<u64> = self.written.range(range.clone()).copied().filter(|a| self.pages[a].arms == 0 && !self.held(*a)).collect();
        let open: Vec<u64> = shadows.iter().copied().filter(|a| self.pages[a].state == State::Written).collect();
        for at in &open {
            self.written.remove(at);
        }
        self.arm_pages(os, &open);
        for at in shadows {
            self.guard(os, at);
            if self.pages.get(&at).is_some_and(|p| p.state != State::Written) {
                self.written.remove(&at);
            }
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
        let mut rearm = Vec::new();
        for &at in &taken {
            self.written.remove(&at);
            match self.pages[&at].state {
                State::Armed => {}
                State::Logged if !lost.contains(&at) => {}
                State::Compared(_) => match digests.get(&at).copied().unwrap_or_else(|| os.digest(at)) {
                    Some(now) => self.set(at, State::Compared(now)),
                    None => self.arm_page(os, at),
                },
                _ => rearm.push(at),
            }
        }
        self.arm_pages(os, &rearm);
        for &at in &taken {
            self.guard(os, at);
        }
        self.publish();
        taken
    }

    /// A write to `address` faulted: true when it was the first write to an armed page, which is
    /// now written and writable again with the armed pages around it in its unit, so the write
    /// can run again. What the fault path does: [`Units::open`] without the tracker's lock, and
    /// [`Pages::fault_locked`] under it only where that can't say.
    pub fn fault(&mut self, os: &impl Os, address: u64) -> bool {
        let units = Arc::clone(&self.fast);
        units.open(os, address).unwrap_or_else(|| self.fault_locked(os, address))
    }

    /// [`Pages::fault`] for a page only the tracker can open: one armed with another protection
    /// than the rest of its unit, or past the console's addresses.
    pub fn fault_locked(&mut self, os: &impl Os, address: u64) -> bool {
        let _scope = owner_scope(Owner::CoreHeap);
        let at = address & !(P - 1);
        self.holding(at..at + P, |s| {
            s.drain(os);
            s.open_locked(os, at)
        })
    }

    fn open_locked(&mut self, os: &impl Os, at: u64) -> bool {
        let Some(page) = self.pages.get(&at).copied() else { return false };
        match page.state {
            State::Armed => {
                let run = self.armed_run(at, page.protection);
                let opened = if run.end - run.start > P && os.protect_run(run.start, run.end - run.start, page.protection) {
                    run
                } else if os.protect(at, page.protection) {
                    at..at + P
                } else {
                    REFUSALS.note(at, 3, os.protection(at));
                    return false;
                };
                if STATS.detail.load(Ordering::Relaxed) {
                    STATS.opened.fetch_add((opened.end - opened.start) / P, Ordering::Relaxed);
                }
                for at in opened.step_by(PAGE) {
                    self.set(at, State::Written);
                    self.written_through(at);
                }
                self.publish();
                true
            }
            State::Written => os.protection(at).is_some_and(|p| read_only(p).is_some()),
            _ => false,
        }
    }

    /// The armed pages around the page at `at` inside its 64 KiB unit that have `protection`
    /// when open: a fault opens them all at once, as one write into a unit is mostly followed by
    /// others into it.
    fn armed_run(&self, at: u64, protection: u32) -> std::ops::Range<u64> {
        let unit = at & !(UNIT - 1);
        let armed = |a: u64| self.pages.get(&a).is_some_and(|p| p.state == State::Armed && p.protection == protection);
        let mut start = at;
        while start > unit && armed(start - P) {
            start -= P;
        }
        let mut end = at + P;
        while end < unit + UNIT && armed(end) {
            end += P;
        }
        start..end
    }

    /// The Core is about to write `[address, address + len)` from outside the fault path (the
    /// OS's kernel, for a read into it): its watched pages are written now, writable, and its
    /// pages stay that way, armed later or not, until [`Pages::written`] with the id this returns.
    pub fn writing(&mut self, os: &impl Os, address: u64, len: u64) -> u64 {
        let _scope = owner_scope(Owner::CoreHeap);
        self.settle();
        self.drain(os);
        let pages = span(address, len);
        let armed: Vec<(u64, u32)> =
            self.pages.range(pages.clone()).filter(|(_, p)| p.state == State::Armed).map(|(&a, p)| (a, p.protection)).collect();
        for (at, protection) in armed {
            if os.protect(at, protection) {
                self.set(at, State::Written);
            }
        }
        for at in pages.clone().step_by(PAGE) {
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
        self.drain(os);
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
        let at = address & !(P - 1);
        let opened = || {
            let unit = Units::index(at).and_then(|i| self.fast.get(i));
            let bit = 1 << ((at >> 12) & 15);
            unit.is_some_and(|u| u.word.load(Ordering::Acquire) & (bit | bit << ODD) == 0)
        };
        self.pages.get(&at).filter(|p| p.state == State::Armed && !opened()).map(|p| p.protection)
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
        self.drain(os);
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
        self.drain(os);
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

    /// `[address, address + len)`, an address of the Core's own, holds the memory `memory` from now
    /// on: it is never armed, and a write through it under [`Pages::writing`] counts at every
    /// watched address of the memory.
    pub fn core_mapped(&mut self, address: u64, len: u64, memory: u64) {
        let _scope = owner_scope(Owner::CoreHeap);
        for offset in (0..len).step_by(UNIT as usize) {
            let unit = address + offset;
            self.memory.insert(unit, memory + offset);
            self.units.entry(memory + offset).or_default().push(unit);
            self.quiet.insert(unit);
        }
    }

    /// The memory `[memory, memory + len)` was just committed where it was only reserved
    /// ([`crate::commit`]): the OS couldn't make it read-only before, so every watched address
    /// holding it, and every shadow, is armed now.
    pub fn backed(&mut self, os: &impl Os, memory: u64, len: u64) {
        let _scope = owner_scope(Owner::CoreHeap);
        self.drain(os);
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
        self.drain(os);
        for unit in (address..address.saturating_add(len)).step_by(UNIT as usize) {
            let Some(memory) = self.memory.remove(&unit) else { continue };
            self.quiet.remove(&unit);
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

/// The process's tracker's [`Units`], which the fault path reads without [`PAGES`].
static UNITS: OnceLock<Arc<Units>> = OnceLock::new();

fn with<R>(f: impl FnOnce(&mut Pages) -> R) -> R {
    let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
    f(pages.get_or_insert_with(|| {
        let units = Arc::clone(UNITS.get_or_init(Arc::default));
        Pages { global: true, fast: units, ..Pages::default() }
    }))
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
        // The units held, so no fault opens a page to its old protection over the title's change.
        p.holding(span(address, len), |p| {
            let before = p.title_protection(address);
            let mut was = PAGE_PROTECTION_FLAGS::default();
            // SAFETY: the host's VirtualProtect with the title's own arguments.
            unsafe { VirtualProtect(address as *const std::ffi::c_void, len as usize, PAGE_PROTECTION_FLAGS(new), &mut was) }?;
            p.protected(&windows_os::Host, address, len);
            Ok(before.unwrap_or(was.0))
        })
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

/// xmem mapped the memory `memory` at `[address, address + len)`, an address of the Core's own
/// ([`Pages::core_mapped`]).
#[cfg(windows)]
pub fn core_mapped(address: u64, len: u64, memory: u64) {
    with(|p| p.core_mapped(address, len, memory));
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

    use super::{Os, PAGES, STATS, UNITS};
    use crate::protect::PAGE;

    pub struct Host;

    impl Os for Host {
        /// A resident page's protection comes from its page table entry, one page's worth of work.
        fn protection(&self, page: u64) -> Option<u32> {
            resident_protection(page).or_else(|| queried_protection(page))
        }

        /// One working-set query for every page, `VirtualQuery` only for those not resident.
        fn protections(&self, pages: &[u64]) -> Vec<Option<u32>> {
            resident_protections(pages)
                .into_iter()
                .zip(pages)
                .map(|(resident, &page)| resident.or_else(|| queried_protection(page)))
                .collect()
        }

        fn protect(&self, page: u64, protection: u32) -> bool {
            self.protect_run(page, PAGE as u64, protection)
        }

        fn protect_run(&self, start: u64, len: u64, protection: u32) -> bool {
            let mut was = PAGE_PROTECTION_FLAGS::default();
            // SAFETY: changes committed pages of this process's own memory.
            unsafe { VirtualProtect(start as *const c_void, len as usize, PAGE_PROTECTION_FLAGS(protection), &mut was) }.is_ok()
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
        resident_protections(&[page])[0]
    }

    /// [`resident_protection`] of each of `pages`, in one query.
    fn resident_protections(pages: &[u64]) -> Vec<Option<u32>> {
        const VALID: usize = 1;
        let mut entries: Vec<PSAPI_WORKING_SET_EX_INFORMATION> = pages
            .iter()
            .map(|&page| PSAPI_WORKING_SET_EX_INFORMATION { VirtualAddress: page as *mut c_void, ..Default::default() })
            .collect();
        let size = (entries.len() * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32;
        // SAFETY: `entries` holds `size` bytes of entries, each for a page of this process; reads
        // its own page tables.
        if !unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), entries.as_mut_ptr().cast(), size) }.as_bool() {
            return vec![None; pages.len()];
        }
        entries
            .iter()
            .map(|e| {
                // SAFETY: every bit pattern is a valid `usize`.
                let flags = unsafe { e.VirtualAttributes.Flags };
                Some(((flags >> 4) & 0x7FF) as u32).filter(|&p| flags & VALID != 0 && p != 0)
            })
            .collect()
    }

    /// `VirtualQuery` walks on from the page to where its attributes change to size the run,
    /// milliseconds in a large one: asked only for pages that aren't resident.
    fn queried_protection(page: u64) -> Option<u32> {
        let mut m = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: queries this process's own address space into `m`.
        let n = unsafe { VirtualQuery(Some(page as *const c_void), &mut m, size_of::<MEMORY_BASIC_INFORMATION>()) };
        (n != 0 && m.State == MEM_COMMIT).then_some(m.Protect.0)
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
        let Some(units) = UNITS.get() else { return CONTINUE_SEARCH };
        let started = Instant::now();
        let address = record.ExceptionInformation[1] as u64;
        let detail = STATS.detail.load(Ordering::Relaxed);
        let taken = units.open(&Host, address).unwrap_or_else(|| {
            let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
            let waited = started.elapsed().as_nanos() as u64;
            let taken = pages.as_mut().is_some_and(|p| p.fault_locked(&Host, address));
            if detail && taken {
                STATS.fault_wait_ns.fetch_add(waited, Ordering::Relaxed);
                STATS.fault_locks.fetch_add(1, Ordering::Relaxed);
            }
            taken
        });
        if !taken {
            if detail {
                STATS.passed.fetch_add(1, Ordering::Relaxed);
                STATS.passed_ns.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            return CONTINUE_SEARCH;
        }
        STATS.faults.fetch_add(1, Ordering::Relaxed);
        STATS.fault_ns.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        CONTINUE_EXECUTION
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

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
        let fake = os(&[(0xf000, RW), (0x10000, RW), (0x11000, RO)]);
        let mut p = Pages::default();
        p.arm(&fake, 0xf800, 0x2000);
        assert_eq!((fake.protection(0xf000), fake.protection(0x10000), fake.protection(0x11000)), (Some(RO), Some(RO), Some(RO)));
        assert!(p.fault(&fake, 0x10010), "the first write");
        assert_eq!(fake.protection(0x10000), Some(RW), "writable again");
        assert!(p.fault(&fake, 0x10020), "a racing write on the same page runs again");
        fake.protect(0x10000, 0x01);
        assert!(!p.fault(&fake, 0x10020), "unless the page isn't writable: then it's a real fault");
        fake.protect(0x10000, RW);
        assert!(!p.fault(&fake, 0x11000), "a page that was read-only before arming is a real fault");
        assert!(!p.fault(&fake, 0x9000), "and so is one nobody armed");
        assert_eq!(p.take_written(&fake, 0, 0x20000), [0x10000]);
        assert_eq!(fake.protection(0x10000), Some(RO), "armed again");
        assert_eq!(p.take_written(&fake, 0, 0x20000), Vec::<u64>::new());
    }

    /// A [`Fake`] counting the protection changes it is asked for, which can refuse every change
    /// of more than one page, as the OS does across views.
    struct Counted {
        fake: Fake,
        changes: Cell<usize>,
        refuse_runs: bool,
    }

    impl Os for Counted {
        fn protection(&self, page: u64) -> Option<u32> {
            self.fake.protection(page)
        }

        fn protect(&self, page: u64, protection: u32) -> bool {
            self.changes.set(self.changes.get() + 1);
            self.fake.protect(page, protection)
        }

        fn protect_run(&self, start: u64, len: u64, protection: u32) -> bool {
            self.changes.set(self.changes.get() + 1);
            !self.refuse_runs && self.fake.protect_run(start, len, protection)
        }

        fn digest(&self, page: u64) -> Option<u64> {
            self.fake.digest(page)
        }

        fn take_log(&self, start: u64, len: u64) -> Option<Vec<u64>> {
            self.fake.take_log(start, len)
        }

        fn peek_log(&self, start: u64, len: u64) -> Option<Vec<u64>> {
            self.fake.peek_log(start, len)
        }
    }

    #[test]
    fn written_pages_are_armed_again_a_run_at_a_time_and_page_by_page_where_the_os_refuses_the_run() {
        const RWX: u32 = 0x40;
        let written = [0x1000, 0x2000, 0x3000, 0x5000, 0x6000];
        for (refuse_runs, changes) in [(false, 3), (true, 6)] {
            let os = Counted {
                fake: os(&[(0x1000, RW), (0x2000, RW), (0x3000, RW), (0x5000, RW), (0x6000, RWX)]),
                changes: Cell::new(0),
                refuse_runs,
            };
            let mut p = Pages::default();
            p.arm(&os, 0x1000, 0x6000);
            assert!(written.iter().all(|&at| p.fault(&os, at)));
            os.changes.set(0);
            assert_eq!(p.take_all_written(&os), written);
            assert_eq!(os.changes.get(), changes, "the run of three, then each page apart or of another protection");
            let now: Vec<_> = written.iter().map(|&at| os.protection(at)).collect();
            assert_eq!(now, [Some(RO), Some(RO), Some(RO), Some(RO), Some(0x20)], "all armed again");
            assert!(written.iter().all(|&at| p.fault(&os, at)), "and each first write is seen again");
            assert_eq!(os.protection(0x6000), Some(RWX), "with its own protection back");
        }
    }

    #[test]
    fn a_run_armed_again_at_once_stops_where_a_mapped_view_does() {
        let pages = [A + UNIT - 0x2000, A + UNIT - 0x1000, A + UNIT, A + UNIT + 0x1000];
        let os = Counted { fake: os(&pages.map(|a| (a, RW))), changes: Cell::new(0), refuse_runs: false };
        let mut p = Pages::default();
        p.mapped(&os, A, 2 * UNIT, 0x100_0000);
        p.arm(&os, pages[0], 0x4000);
        assert!(pages.iter().all(|&at| p.fault(&os, at)));
        os.changes.set(0);
        assert_eq!(p.take_all_written(&os), pages);
        assert_eq!(os.changes.get(), 2, "one change in each view, none across them");
        assert!(pages.iter().all(|&at| os.protection(at) == Some(RO)));
    }

    #[test]
    fn written_shadows_are_armed_again_a_run_at_a_time() {
        let os = Counted { fake: os(&[(A, RW), (A + 0x1000, RW), (B, RW), (B + 0x1000, RW)]), changes: Cell::new(0), refuse_runs: false };
        let mut p = Pages::default();
        p.mapped(&os, A, UNIT, 0x100_0000);
        p.mapped(&os, B, UNIT, 0x100_0000);
        p.arm(&os, A, 0x2000);
        assert!(p.fault(&os, B) && p.fault(&os, B + 0x1000), "written through the shadows");
        os.changes.set(0);
        assert_eq!(p.take_all_written(&os), [A, A + 0x1000]);
        assert_eq!(os.changes.get(), 1, "one change for both shadows; the watched pages stayed read-only");
        assert_eq!((os.protection(B), os.protection(B + 0x1000)), (Some(RO), Some(RO)), "the shadows armed again");
        assert!(p.written.is_empty());
    }

    fn counted(pages: &[(u64, u32)], refuse_runs: bool) -> Counted {
        Counted { fake: os(pages), changes: Cell::new(0), refuse_runs }
    }

    #[test]
    fn a_fault_opens_every_armed_page_of_its_unit_in_one_change() {
        let unit: Vec<u64> = (A..A + UNIT).step_by(PAGE).collect();
        let os = counted(&unit.iter().chain(&[A + UNIT]).map(|&a| (a, RW)).collect::<Vec<_>>(), false);
        let mut p = Pages::default();
        p.arm(&os, A, UNIT + P);
        os.changes.set(0);
        assert!(p.fault(&os, A + 5 * P + 8));
        assert_eq!(os.changes.get(), 1, "one change for the unit");
        assert!(unit.iter().all(|&a| os.protection(a) == Some(RW)), "the whole unit is open");
        assert_eq!(os.protection(A + UNIT), Some(RO), "the next unit stays armed");
        assert!(p.fault(&os, A + 9 * P), "a write racing the opening runs again");
        assert_eq!(os.changes.get(), 1, "without another change");
        assert_eq!(p.take_all_written(&os), unit, "each page opened counts as written");
        assert!(unit.iter().chain(&[A + UNIT]).all(|&a| os.protection(a) == Some(RO)), "armed again");
    }

    #[test]
    fn a_unit_the_os_wont_open_at_once_is_opened_a_page_at_a_time() {
        let os = counted(&[(A, RW), (A + P, RW), (A + 2 * P, RW)], true);
        let mut p = Pages::default();
        p.arm(&os, A, 3 * P);
        os.changes.set(0);
        assert!(p.fault(&os, A + P));
        assert_eq!(os.changes.get(), 2, "the run refused, then the page alone");
        assert_eq!([A, A + P, A + 2 * P].map(|a| os.protection(a)), [Some(RO), Some(RW), Some(RO)]);
        assert_eq!(p.take_all_written(&os), [A + P]);
    }

    #[test]
    fn a_faults_run_stops_at_another_protection_an_unarmed_page_and_the_units_end() {
        const RWX: u32 = 0x40;
        let os =
            counted(&[(A, RW), (A + P, RW), (A + 2 * P, RWX), (A + 3 * P, RW), (A + 4 * P, RO), (A + 5 * P, RW), (A + UNIT, RW)], false);
        let mut p = Pages::default();
        p.arm(&os, A, UNIT + P);
        assert!(p.fault(&os, A + P));
        assert_eq!([A, A + P, A + 2 * P].map(|a| os.protection(a)), [Some(RW), Some(RW), Some(0x20)], "up to the other protection");
        assert!(p.fault(&os, A + 3 * P));
        assert_eq!(
            [A + 3 * P, A + 4 * P, A + 5 * P].map(|a| os.protection(a)),
            [Some(RW), Some(RO), Some(RO)],
            "up to the page that wasn't writable"
        );
        assert!(!p.fault(&os, A + 4 * P), "which is still a real fault");
        assert!(p.fault(&os, A + 2 * P) && p.fault(&os, A + 5 * P));
        assert_eq!(os.protection(A + UNIT), Some(RO), "never past the unit");
        assert_eq!(p.take_all_written(&os), [A, A + P, A + 2 * P, A + 3 * P, A + 5 * P]);
    }

    #[test]
    fn a_fault_through_an_alias_opens_its_unit_and_counts_at_every_watched_page_of_it() {
        let os = counted(&[A, A + P, B, B + P].map(|a| (a, RW)), false);
        let mut p = Pages::default();
        p.mapped(&os, A, UNIT, 0x100_0000);
        p.mapped(&os, B, UNIT, 0x100_0000);
        p.arm(&os, A, 2 * P);
        os.changes.set(0);
        assert!(p.fault(&os, B + P));
        assert_eq!(os.changes.get(), 1);
        assert_eq!((os.protection(B), os.protection(B + P)), (Some(RW), Some(RW)), "both shadows open");
        assert_eq!((os.protection(A), os.protection(A + P)), (Some(RO), Some(RO)), "the watched pages stay armed");
        assert_eq!(p.take_all_written(&os), [A, A + P]);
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
        let fake = os(&[(0xf000, RW), (0x10000, RW), (0x28000, RW)]);
        let mut p = Pages::default();
        p.arm(&fake, 0xf000, 0x2000);
        p.arm(&fake, 0x28000, 0x1000);
        assert!(p.fault(&fake, 0x10010) && p.fault(&fake, 0x28010));
        assert_eq!(p.take_all_written(&fake), [0x10000, 0x28000]);
        assert_eq!((fake.protection(0x10000), fake.protection(0x28000)), (Some(RO), Some(RO)), "armed again");
        assert_eq!(p.take_all_written(&fake), Vec::<u64>::new());
        let held = p.writing(&fake, 0xf000, 0x10);
        assert_eq!(p.take_all_written(&fake), Vec::<u64>::new(), "a page the Core is writing waits");
        p.written(held);
        assert_eq!(p.take_all_written(&fake), [0xf000]);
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
        let fake = os(&[(0xf000, RW), (0x10000, RW)]);
        let mut p = Pages::default();
        p.arm(&fake, 0xf000, 0x2000);
        assert!(p.fault(&fake, 0x10000));
        assert_eq!(p.title_protection(0xf000), Some(RW), "the title sees its own protection");
        assert_eq!(p.title_protection(0x10000), None, "a written page has it already");
        fake.protect(0xf000, RO);
        p.protected(&fake, 0xf000, 0x1000);
        assert_eq!(p.title_protection(0xf000), None, "made read-only by the title: not armed");
        assert!(!p.fault(&fake, 0xf000), "so its writes are real faults");
        fake.protect(0xf000, 0x40);
        fake.protect(0x10000, RO);
        p.protected(&fake, 0xf000, 0x2000);
        assert_eq!(fake.protection(0xf000), Some(0x20), "writable again: armed again");
        assert_eq!(p.title_protection(0xf000), Some(0x40));
        assert_eq!(p.take_written(&fake, 0xf000, 0x2000), [0x10000], "still written");
        assert_eq!(fake.protection(0x10000), Some(RO), "with the title's protection, not armed: it isn't writable");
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
    const C: u64 = 0x9_0000;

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
    fn a_shadow_once_written_for_an_address_no_longer_watched_is_let_go_by_a_take() {
        let (fake, mut p) = aliased();
        p.arm(&fake, A, 0x1000);
        p.arm(&fake, B, 0x1000);
        assert!(p.fault(&fake, A));
        p.disarm(&fake, B, 0x1000);
        assert_eq!(fake.protection(B), Some(RO), "a shadow while A is watched");
        assert_eq!(p.take_all_written(&fake), [A]);
        assert!(p.written.is_empty(), "nothing is left for later takes to look at again");
        assert!(p.fault(&fake, B));
        assert_eq!(p.take_all_written(&fake), [A], "the shadow still watches for A");
        assert!(p.written.is_empty());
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
    fn an_address_of_the_cores_own_is_never_armed_and_a_write_through_it_counts_at_the_watched_one() {
        let fake = os(&[(A, RW), (B, RW)]);
        let mut p = Pages::default();
        p.mapped(&fake, A, UNIT, 0x100_0000);
        p.core_mapped(B, UNIT, 0x100_0000);
        p.arm(&fake, A, 0x1000);
        assert_eq!((fake.protection(A), fake.protection(B)), (Some(RO), Some(RW)), "no shadow at the Core's address");
        let held = p.writing(&fake, B + 0x10, 0x10);
        assert_eq!(p.take_written(&fake, A, 0x1000), Vec::<u64>::new(), "waits for the write through B");
        p.written(held);
        assert_eq!(p.take_written(&fake, A, 0x1000), [A], "seen at the watched address");
        assert_eq!(fake.protection(B), Some(RW), "still never armed");
        p.unmapped(&fake, B, UNIT);
        let held = p.writing(&fake, B, 0x10);
        p.written(held);
        assert_eq!(p.take_written(&fake, A, 0x1000), Vec::<u64>::new(), "B holds other memory once unmapped");
        p.disarm(&fake, A, 0x1000);
        assert!(p.pages.is_empty() && p.quiet.is_empty());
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

    #[test]
    fn a_write_passed_on_is_named_in_the_stop_notes() {
        REFUSALS.note(0x7_7000, 2, Some(RO));
        let lines = status();
        assert!(lines[0].starts_with("write tracking: "), "{lines:?}");
        assert!(lines.iter().any(|l| l.ends_with("0x77000: opened before but not writable now, protection 0x2")), "{lines:?}");
    }

    #[test]
    fn a_page_armed_with_another_protection_than_its_unit_is_opened_by_the_tracker() {
        const RWX: u32 = 0x40;
        let fake = os(&[(A, RW), (A + P, RWX), (A + 2 * P, RW)]);
        let mut p = Pages::default();
        p.arm(&fake, A, 3 * P);
        assert_eq!(p.fast.open(&fake, A + P), None, "not the fault path's to open");
        assert!(p.fault(&fake, A + P));
        assert_eq!([A, A + P, A + 2 * P].map(|a| fake.protection(a)), [Some(RO), Some(RWX), Some(RO)]);
        assert_eq!(p.fast.open(&fake, A + 2 * P), Some(true), "the rest of the unit is");
        assert_eq!(p.take_all_written(&fake), [A + P, A + 2 * P]);
        assert_eq!([A, A + P, A + 2 * P].map(|a| fake.protection(a)), [Some(RO), Some(0x20), Some(RO)]);
        assert_eq!(p.fast.open(&fake, 0x9000), Some(false), "nobody armed it");
    }

    /// An OS threads share: each page's protection, and a word of what each page of memory
    /// holds, the units at A and B holding the same memory. A write lands only on a page that is
    /// writable as it lands, as the CPU checks it. `done` is the newest write each page holds
    /// whose writer has finished with it, and `holds` counts each page's Core writes begun and
    /// ended: odd while one is under way.
    struct Shared {
        protections: Mutex<HashMap<u64, u32>>,
        words: Vec<AtomicU64>,
        done: Vec<AtomicU64>,
        holds: Vec<AtomicU64>,
    }

    impl Shared {
        fn new(pages: &[(u64, u32)]) -> Arc<Shared> {
            let words = || (0..32).map(|_| AtomicU64::new(0)).collect();
            Arc::new(Shared { protections: Mutex::new(pages.iter().copied().collect()), words: words(), done: words(), holds: words() })
        }

        fn slot(at: u64) -> usize {
            let unit = if at & !(UNIT - 1) == C { 1 } else { 0 };
            (unit * 16 + ((at >> 12) & 15)) as usize
        }

        fn word(&self, at: u64) -> &AtomicU64 {
            &self.words[Self::slot(at)]
        }

        fn finished(&self, at: u64, value: u64) {
            self.done[Self::slot(at)].fetch_max(value, Ordering::Relaxed);
        }

        fn write(&self, at: u64, value: u64) -> bool {
            let protections = self.protections.lock().unwrap();
            let writable = protections.get(&at).is_some_and(|&p| read_only(p).is_some());
            if writable {
                self.word(at).fetch_max(value, Ordering::Relaxed);
            }
            writable
        }
    }

    impl Os for Shared {
        fn protection(&self, page: u64) -> Option<u32> {
            self.protections.lock().unwrap().get(&page).copied()
        }

        fn protect(&self, page: u64, protection: u32) -> bool {
            self.protections.lock().unwrap().get_mut(&page).map(|p| *p = protection).is_some()
        }

        fn digest(&self, _page: u64) -> Option<u64> {
            None
        }

        fn take_log(&self, _start: u64, _len: u64) -> Option<Vec<u64>> {
            None
        }

        fn peek_log(&self, _start: u64, _len: u64) -> Option<Vec<u64>> {
            None
        }
    }

    fn spawn(f: impl FnOnce() + Send + 'static) -> std::thread::JoinHandle<()> {
        xsemu_telemetry::thread::spawn("memory.watch-test", xsemu_telemetry::thread::Role::Other, f).unwrap()
    }

    #[test]
    fn a_fault_opens_its_pages_while_a_take_holds_the_tracker() {
        let os = Shared::new(&[(A, RW), (A + P, RW)]);
        let mut p = Pages::default();
        p.arm(&*os, A, 2 * P);
        let fast = Arc::clone(&p.fast);
        let pages = Mutex::new(p);
        let take = pages.lock().unwrap();
        let writer = {
            let os = Arc::clone(&os);
            spawn(move || {
                assert!(!os.write(A + P, 1), "armed");
                assert_eq!(fast.open(&*os, A + P), Some(true));
                assert!(os.write(A + P, 1));
            })
        };
        writer.join().unwrap();
        let mut p = take;
        assert_eq!(p.take_all_written(&*os), [A, A + P]);
    }

    #[test]
    fn a_fault_waits_only_for_a_change_of_its_own_unit_under_way() {
        let os = Shared::new(&[(A, RW), (C, RW)]);
        let mut p = Pages::default();
        p.arm(&*os, A, P);
        p.arm(&*os, C, P);
        let fast = Arc::clone(&p.fast);
        let opened = Arc::new(AtomicU64::new(0));
        p.holding(A..A + P, |_| {
            let writer = |at: u64| {
                let (os, fast, opened) = (Arc::clone(&os), Arc::clone(&fast), Arc::clone(&opened));
                spawn(move || {
                    assert_eq!(fast.open(&*os, at), Some(true));
                    opened.fetch_add(at, Ordering::SeqCst);
                })
            };
            let (a, c) = (writer(A), writer(C));
            c.join().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert_eq!(opened.load(Ordering::SeqCst), C, "another unit opens at once; this one waits for the change");
            a
        })
        .join()
        .unwrap();
        assert_eq!(opened.load(Ordering::SeqCst), A + C);
        assert_eq!(p.take_all_written(&*os), [A, C]);
    }

    /// Title threads write watched pages, their aliases and a page armed with another protection
    /// than its unit while takes and the Core's own writes run: no write to a watched page fails,
    /// and every take hands over every page written before it began.
    #[test]
    fn faults_on_many_threads_beside_takes_lose_no_write_and_never_fail() {
        const RWX: u32 = 0x40;
        let pages: Vec<u64> = [A, B, C].iter().flat_map(|&u| (u..u + UNIT).step_by(PAGE)).collect();
        let os = Shared::new(&pages.iter().map(|&a| (a, if a == C + 3 * P { RWX } else { RW })).collect::<Vec<_>>());
        let mut p = Pages::default();
        p.mapped(&*os, A, UNIT, 0x100_0000);
        p.mapped(&*os, B, UNIT, 0x100_0000);
        p.arm(&*os, A, UNIT);
        p.arm(&*os, C, UNIT);
        let fast = Arc::clone(&p.fast);
        let tracker = Arc::new(Mutex::new(p));
        let next = Arc::new(AtomicU64::new(1));
        let mut threads: Vec<_> = (0..4_u64)
            .map(|t| {
                let (os, fast, tracker, next, pages) =
                    (Arc::clone(&os), Arc::clone(&fast), Arc::clone(&tracker), Arc::clone(&next), pages.clone());
                spawn(move || {
                    let mut x = 0x9e37_79b9_7f4a_7c15_u64 ^ (t + 1);
                    for _ in 0..20_000 {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        let at = pages[(x % pages.len() as u64) as usize];
                        let value = next.fetch_add(1, Ordering::Relaxed);
                        while !os.write(at, value) {
                            let ok = fast.open(&*os, at).unwrap_or_else(|| tracker.lock().unwrap().fault_locked(&*os, at));
                            assert!(ok, "a write to the watched page {at:#x} failed");
                        }
                        os.finished(at, value);
                    }
                })
            })
            .collect();
        threads.push({
            let (os, tracker, next) = (Arc::clone(&os), Arc::clone(&tracker), Arc::clone(&next));
            spawn(move || {
                for k in 0..2_000_u64 {
                    let at = [A, B, C][(k % 3) as usize] + (k % 16) * P;
                    os.holds[Shared::slot(at)].fetch_add(1, Ordering::SeqCst);
                    let write = tracker.lock().unwrap().writing(&*os, at, 8);
                    let value = next.fetch_add(1, Ordering::Relaxed);
                    assert!(os.write(at, value), "the Core's own write to {at:#x} failed");
                    tracker.lock().unwrap().written(write);
                    os.finished(at, value);
                    os.holds[Shared::slot(at)].fetch_add(1, Ordering::SeqCst);
                }
            })
        });
        let watched: Vec<u64> = pages.iter().copied().filter(|&a| a & !(UNIT - 1) != B).collect();
        let mut copy: HashMap<u64, u64> = HashMap::new();
        // A page the Core was writing while the take ran waits for a later take, by design.
        let mut take = || {
            let holds = |a: u64| os.holds[Shared::slot(a)].load(Ordering::SeqCst);
            let before: Vec<(u64, u64)> = watched.iter().map(|&a| (holds(a), os.done[Shared::slot(a)].load(Ordering::SeqCst))).collect();
            for at in tracker.lock().unwrap().take_all_written(&*os) {
                copy.insert(at, os.word(at).load(Ordering::SeqCst));
            }
            for (&at, &(held, was)) in watched.iter().zip(&before) {
                let free = held % 2 == 0 && holds(at) == held;
                assert!(!free || copy.get(&at).copied().unwrap_or(0) >= was, "a write to {at:#x} before the take wasn't handed over");
            }
        };
        let mut takes = 0;
        while !threads.iter().all(|t| t.is_finished()) {
            take();
            takes += 1;
        }
        threads.into_iter().for_each(|t| t.join().unwrap());
        take();
        assert!(takes > 1);
        assert!(
            watched.iter().all(|&a| copy.get(&a).copied().unwrap_or(0) == os.word(a).load(Ordering::SeqCst)),
            "every write handed over"
        );
        let p = tracker.lock().unwrap();
        assert!(watched.iter().all(|&a| os.protection(a).is_some_and(|p| read_only(p).is_none())), "every page armed again");
        assert_eq!(p.armed, watched.len() as u64 + UNIT / P, "the shadows too");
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
        let view = View::new(2 * UNIT as usize);
        let base = view.1;
        let unit = |at: u64| (at..at + UNIT).step_by(PAGE).collect::<Vec<u64>>();
        arm(base, 2 * UNIT);
        assert_eq!(Host.protection(base).map(|p| p & 0xff), Some(0x02), "armed pages are read-only");
        let faults = STATS.faults.load(Ordering::Relaxed);
        view.write(10, 1);
        view.write(P + 20, 2);
        let at = base + UNIT + 5 * P + 7;
        xsemu_telemetry::thread::spawn("memory.watch-test", xsemu_telemetry::thread::Role::Other, move || {
            // SAFETY: inside the view, which outlives this thread (joined below).
            unsafe { (at as *mut u8).write_volatile(3) };
        })
        .unwrap()
        .join()
        .unwrap();
        assert!(STATS.faults.load(Ordering::Relaxed) >= faults + 2, "one fault per 64 KiB unit");
        assert_eq!(take_written(base, 2 * UNIT), [unit(base), unit(base + UNIT)].concat(), "each unit written whole");
        assert_eq!(Host.protection(base + UNIT + 5 * P).map(|p| p & 0xff), Some(0x02), "armed again");
        // SAFETY: inside the view.
        assert_eq!(unsafe { (at as *const u8).read_volatile() }, 3, "the write went through");
        view.write(UNIT + P + 1, 4);
        assert_eq!(take_written(base, 2 * UNIT), unit(base + UNIT));
        disarm(base, 2 * UNIT);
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
