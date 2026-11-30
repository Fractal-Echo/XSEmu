//! The card's own memory as a budget: page out what nothing uses, spill what does not fit.
//!
//! The layer holds a host copy of every title texture a frame uses, and a committed host copy
//! takes the card's memory from the moment it is made (`CREATE_NOT_RESIDENT`, then a
//! `MakeResident`). When the title's total passes what the card has, Windows pages memory out on
//! its own: it picks the victim, at a moment of its own choosing, and the frame that wanted the
//! memory is the one that waits. The title believes it has more than the card has — its budget is
//! patched up to the console's 13,312 MiB (`victory-game`'s `heap_budget`) against a 10 GB card the
//! user runs. Here the layer picks the victim instead, among memory nothing asked for in a while,
//! and D3D12 keeps what it pages out: paging it back costs a `MakeResident` (or a fault), never
//! another upload.
//!
//! `VICTORY_VRAM_EVICT=1`: before memory is made resident, and again when the card refused one
//! (`E_OUTOFMEMORY`), the coldest host copies are paged out (`ID3D12Device::Evict`) while the
//! card's own usage is above `VICTORY_VRAM_HIGH_PCT` (90) of its budget, down to
//! `VICTORY_VRAM_LOW_PCT` (80). A creation the card still refuses is made in shared memory
//! instead (`D3D12_HEAP_TYPE_CUSTOM`, `D3D12_MEMORY_POOL_L0`) and said so. The card is always asked
//! first: Windows then keeps what the card uses on it and pages out what it does not, where a
//! creation sent to shared memory by a reading of the budget stays there however hot it is (a run
//! that did so put 246 textures, render targets among them, in shared memory, and the passes that
//! wrote them took 8-9 ms each).
//!
//! `VICTORY_VRAM_BUDGET=1`: a pass over the budget once a second, whether or not anything is
//! allocated: above `VICTORY_VRAM_HIGH_PCT` (90) down to `VICTORY_VRAM_LOW_PCT` (85), least
//! recently used first. A pass that finds less than 80% of what it paged out still gone (a
//! submission made it resident again) did not help; three of those in a row stand it down for
//! [`BACKOFF`].
//!
//! Both switches are on by default (`=0` turns each off): the PC runs of a58775ed measured them
//! fps-neutral (21.0 fps, the card's time 28.7 ms against 28.9 without them).
//! `VICTORY_VRAM_BUDGET_MB` caps the budget that both measure against (`Host::video_memory`).
//!
//! What is tracked is what the layer itself makes for a texture: its host copy, once it exists
//! (`resource::hosted`). Heaps and buffers the layer makes are not, so a run under pressure
//! relieves the texture half. Nothing of the title's own memory is paged: the title's allocations
//! are its resource descriptions, and a title texture's host copy is the card's memory the layer
//! decides about.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Win32::Foundation::E_OUTOFMEMORY;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_CUSTOM,
    D3D12_HEAP_TYPE_DEFAULT, D3D12_MEMORY_POOL_L0, ID3D12Device, ID3D12Pageable, ID3D12Resource,
};

#[cfg(test)]
const MIB: u64 = 1 << 20;
/// How long a reading of the card's memory is used for: the queries are DXGI calls, and the
/// allocation path asks on every texture.
const POLL_EVERY: Duration = Duration::from_millis(200);
/// The budget pass's period.
const PASS_EVERY: Duration = Duration::from_secs(1);
/// How long a pass that keeps being undone stands down.
const BACKOFF: Duration = Duration::from_secs(15);
/// How cold a host copy must be to be paged out for an allocation that needs room now: three
/// frames begun and a second since a submission last named it (`ensure_resident` marks it then),
/// so a submission still running on the card behind a queued frame or two is not paged out from
/// under it (`long_ago` wants both).
const PRESSURE_IDLE_MS: u64 = 1000;
const PRESSURE_IDLE_FRAMES: u64 = 3;
/// How cold one must be for the pass, which can afford to wait for memory genuinely moved on from.
const PASS_IDLE_MS: u64 = 1500;
const PASS_IDLE_FRAMES: u64 = 4;
/// Above this share of the budget an allocation first pages out what is cold
/// (`VICTORY_VRAM_EVICT`).
const FITS_PCT: u64 = 90;

/// `VICTORY_VRAM_EVICT` (on; `=0` off): page out host copies for an allocation that needs room,
/// and spill one the card will not take. Off: nothing evicts under pressure.
#[inline]
pub(crate) fn eviction_on() -> bool {
    crate::toggled!("VICTORY_VRAM_EVICT")
}

/// `VICTORY_VRAM_BUDGET` (on; `=0` off): the once-a-second pass of [`start_pass`]. Off: no pass.
#[inline]
pub(crate) fn pass_on() -> bool {
    crate::toggled!("VICTORY_VRAM_BUDGET")
}

#[inline]
fn on() -> bool {
    eviction_on() || pass_on()
}

/// Whether anything may page host copies out: a submission then makes sure of what it names.
#[inline]
pub(crate) fn eviction_active() -> bool {
    on()
}

/// `VICTORY_VRAM_HIGH_PCT` (90) and `VICTORY_VRAM_LOW_PCT` (85): where a pass starts and stops,
/// as whole percents of the card's budget. A value that is not 1 to 100, or a low that is not
/// below the high, is refused and the defaults are used: a pass that stops where it starts either
/// pages out everything or nothing, and neither is a mistake worth starting a run with.
fn pass_pcts() -> (u64, u64) {
    static PCTS: OnceLock<(u64, u64)> = OnceLock::new();
    *PCTS.get_or_init(|| {
        let high = std::env::var("VICTORY_VRAM_HIGH_PCT").ok();
        let low = std::env::var("VICTORY_VRAM_LOW_PCT").ok();
        pcts(high.as_deref(), low.as_deref())
    })
}

fn pcts(high: Option<&str>, low: Option<&str>) -> (u64, u64) {
    let read = |raw: Option<&str>, default: u64| match raw.map(str::trim).map(str::parse::<u64>) {
        None => default,
        Some(Ok(v)) if (1..=100).contains(&v) => v,
        Some(_) => default,
    };
    let (high, low) = (read(high, 90), read(low, 85));
    if low >= high { (90, 85) } else { (high, low) }
}

fn percent(bytes: u64, percent: u64) -> u64 {
    bytes / 100 * percent + bytes % 100 * percent / 100
}

/// Whether a pass that paged out `moved` bytes was undone: less than 80% of it is still out
/// (`kept`: what [`EVICTED_BYTES`] holds now less what it held before the pass). The share is of
/// what the pass moved, not of the budget, so a title that allocates a lot after the pass does not
/// make it look undone; a submission that makes resident what it uses does.
fn undone(kept: u64, moved: u64) -> bool {
    moved != 0 && kept.saturating_mul(5) < moved.saturating_mul(4)
}

/// A host copy the layer may page out.
struct Entry {
    object: ID3D12Resource,
    bytes: u64,
    /// Where its last use is noted, shared with the resource that holds it
    /// (`resource::Hosted::used`), so a use costs no lock here.
    used: Arc<AtomicU64>,
    /// A render target, depth texture or unordered-access one: paged out after plain textures,
    /// whatever their age (a shader of the next frame is likelier to write one than to sample a
    /// texture of many frames ago).
    high: bool,
    /// On the card now.
    resident: bool,
    /// The last submission that named it (`crate::host::submissions` numbering; 0: none): it is
    /// not paged out until that submission has finished on the card, whatever its age.
    last_submission: u64,
}

impl Entry {
    fn cold(&self, ms: u64, frames: u64) -> bool {
        crate::host::long_ago(self.used.load(Relaxed), ms, frames)
    }
}

fn registry() -> &'static Mutex<HashMap<usize, Entry>> {
    static TRACKED: OnceLock<Mutex<HashMap<usize, Entry>>> = OnceLock::new();
    TRACKED.get_or_init(Default::default)
}

fn lock() -> std::sync::MutexGuard<'static, HashMap<usize, Entry>> {
    registry().lock().unwrap_or_else(|e| e.into_inner())
}

/// The host copies paged out now, and their bytes: what a pass that moved `moved` bytes leaving
/// this as high as it was shows it was not undone.
static EVICTED_BYTES: AtomicU64 = AtomicU64::new(0);
/// Host copies paged out now. Read before a lock (a use asks whether anything is out at all).
static EVICTED: AtomicU64 = AtomicU64::new(0);
/// What this run paged out and back in, spilled, and how many passes moved memory
/// (`[paged out, bytes paged out, paged in, spills, bytes spilled, passes that moved, passes
/// undone, refused]`).
pub(crate) static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// Whether a use has to look: nothing paged out, nothing to page in.
#[inline]
pub(crate) fn any_evicted() -> bool {
    EVICTED.load(Relaxed) != 0
}

/// Tracks a host copy as memory the layer may page out, for the resource that holds it.
/// `bytes`: what it takes of the card (`0`: it has no memory of its own, as a host copy cut into
/// tiles has not). `used`: the moment of its last use, `resource::Hosted::used`.
pub(crate) fn track(object: &ID3D12Resource, bytes: u64, high: bool, used: &Arc<AtomicU64>) {
    if !on() || bytes == 0 {
        return;
    }
    let key = object.as_raw() as usize;
    let mut g = lock();
    let (resident, last_submission) = g.get(&key).map_or((true, 0), |e| (e.resident, e.last_submission));
    g.insert(
        key,
        Entry { object: object.clone(), bytes, used: Arc::clone(used), high, resident, last_submission },
    );
}

/// The host copy is gone (the title released its resource, or the sweep let it go): what it held
/// is not memory this module may page out any more.
pub(crate) fn forget(object: &ID3D12Resource) {
    if !on() {
        return;
    }
    let key = object.as_raw() as usize;
    let Some(gone) = lock().remove(&key) else {
        return;
    };
    if !gone.resident {
        EVICTED.fetch_sub(1, Relaxed);
        EVICTED_BYTES.fetch_sub(gone.bytes, Relaxed);
    }
}

/// `object`'s host copy is on the card again before it is used. A no-op unless something is paged
/// out, and unless this one is: the lock is not taken otherwise.
pub(crate) fn restore(device: &ID3D12Device, object: &ID3D12Resource) {
    if !any_evicted() {
        return;
    }
    let mut g = lock();
    back_on_card(device, &mut g, object.as_raw() as usize);
}

/// Pages `key`'s host copy back in if this module paged it out, under the registry's lock, so no
/// round can take it between the check and the `MakeResident`. Answers whether it is on the card.
fn back_on_card(device: &ID3D12Device, g: &mut HashMap<usize, Entry>, key: usize) -> bool {
    let Some(entry) = g.get_mut(&key) else { return true };
    if entry.resident {
        return true;
    }
    let Ok(pageable) = entry.object.cast::<ID3D12Pageable>() else { return false };
    // SAFETY: a live resource of the device's, one pageable object.
    if unsafe { device.MakeResident(&[Some(pageable)]) }.is_err() {
        STATS[7].fetch_add(1, Relaxed);
        return false;
    }
    entry.resident = true;
    EVICTED.fetch_sub(1, Relaxed);
    EVICTED_BYTES.fetch_sub(entry.bytes, Relaxed);
    STATS[2].fetch_add(1, Relaxed);
    true
}

/// How many references `object` has, less the one this registry holds: what the tree's own
/// reclamation tests ask before a host copy is let go (`host::references(…) == 1` meant "only the
/// resource holds it", and the registry's own reference must not be read as a holder).
pub(crate) fn references(object: &ID3D12Resource) -> u32 {
    let held = crate::host::references(object);
    if on() && lock().contains_key(&(object.as_raw() as usize)) { held.saturating_sub(1) } else { held }
}

/// `object`'s host copy is on the card before a submission that names it runs, and stays there
/// until it has: asked where a list of the submission names it (`HostList::prelude`), which is
/// the only way a host copy reaches the GPU. Under the registry's lock, the copy is marked used
/// now (no round picks a copy used this frame) and paged back in if a round took it, so a round
/// either ran before this and its eviction is undone here, or runs after and finds the copy hot.
pub(crate) fn ensure_resident(object: &ID3D12Resource, submission: u64) {
    if !on() {
        return;
    }
    let Some(device) = crate::host::host().map(|h| &h.device) else { return };
    let key = object.as_raw() as usize;
    let mut g = lock();
    let Some(entry) = g.get_mut(&key) else { return };
    entry.used.store(crate::host::moment(), Relaxed);
    entry.last_submission = entry.last_submission.max(submission);
    for _ in 0..3 {
        if back_on_card(device, &mut g, key) {
            return;
        }
    }
    tracing::warn!("card memory: a host copy a submission names could not be paged back on the card; the driver pages it in on its first use");
}

/// What one eviction round asks for: the water marks, and how cold a host copy must be.
#[derive(Clone, Copy)]
struct Relief {
    high_pct: u64,
    low_pct: u64,
    idle_ms: u64,
    idle_frames: u64,
    pass: bool,
}

impl Relief {
    /// Making room for an allocation now: 90% down to 80%, three frames and a second
    /// idle. The submission that follows makes resident what it uses, so this is not where
    /// coldness matters — only that nothing is taken that a list of this frame already names.
    fn pressure() -> Self {
        Self {
            high_pct: 90,
            low_pct: 80,
            idle_ms: PRESSURE_IDLE_MS,
            idle_frames: PRESSURE_IDLE_FRAMES,
            pass: false,
        }
    }

    /// The budget pass: `VICTORY_VRAM_HIGH_PCT` down to `VICTORY_VRAM_LOW_PCT`, only memory cold
    /// for [`PASS_IDLE_MS`] and [`PASS_IDLE_FRAMES`].
    fn budget() -> Self {
        let (high_pct, low_pct) = pass_pcts();
        Self { high_pct, low_pct, idle_ms: PASS_IDLE_MS, idle_frames: PASS_IDLE_FRAMES, pass: true }
    }
}

/// One host copy, as an eviction round sees it.
#[derive(Clone, Copy)]
struct Candidate {
    key: usize,
    used: u64,
    high: bool,
    bytes: u64,
}

/// The host copies to page out, coldest first (least recently used, plain textures before
/// protected targets, the bigger before the smaller, then by address), until `usage` is back at
/// `low` percent of `budget`.
fn pick(cold: &mut Vec<Candidate>, usage: u64, budget: u64, low_pct: u64) -> Vec<usize> {
    cold.sort_unstable_by_key(|c| (c.used, c.high, std::cmp::Reverse(c.bytes), c.key));
    let floor = percent(budget, low_pct);
    let mut left = usage;
    cold.iter()
        .take_while(|c| {
            if left <= floor {
                return false;
            }
            left = left.saturating_sub(c.bytes);
            true
        })
        .map(|c| c.key)
        .collect()
}

/// `[budget, in use, shared budget, shared in use]` and when they were read (`crate::host::coarse_ms`
/// plus [`POLL_EVERY`]), from [`reading`]: what the allocation path asks on every texture.
static READING: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// The card's own memory as the system counts it (`[budget, in use, shared budget, shared in
/// use]`), read at most every [`POLL_EVERY`] and answered from what was read otherwise: no lock,
/// so the allocation path may ask as often as it likes.
fn reading() -> Option<[u64; 4]> {
    const POLL_MS: u64 = POLL_EVERY.as_millis() as u64;
    let now = crate::host::coarse_ms();
    let at = READING[4].load(Relaxed);
    let cached = || Some([READING[0].load(Relaxed), READING[1].load(Relaxed), READING[2].load(Relaxed), READING[3].load(Relaxed)]);
    if at != 0 && now < at {
        return cached();
    }
    if READING[4].compare_exchange(at, now.saturating_add(POLL_MS), Relaxed, Relaxed).is_err() {
        // Another thread is reading it now.
        return cached();
    }
    let Some([budget, used, shared_budget, shared_used]) = crate::host::host().and_then(|h| h.video_memory()) else {
        // No reading: a card that does not say is not one to page out for.
        READING[0].store(0, Relaxed);
        return cached();
    };
    READING[0].store(budget, Relaxed);
    READING[1].store(used, Relaxed);
    READING[2].store(shared_budget, Relaxed);
    READING[3].store(shared_used, Relaxed);
    cached()
}

/// Whether the card's own memory is over [`FITS_PCT`] of its budget, as last read: the question
/// the allocation path asks before it takes any lock, so that a run under the mark costs two
/// atomic loads a texture.
fn pressed() -> bool {
    let (used, budget) = (READING[1].load(Relaxed), READING[0].load(Relaxed));
    budget != 0 && used > percent(budget, FITS_PCT)
}

/// Pages out the coldest host copies, if the card's own memory is above `relief`'s high water
/// mark, down to its low one. Answers the bytes moved.
fn evict(device: &ID3D12Device, relief: Relief) -> u64 {
    let Some([budget, usage, ..]) = reading() else { return 0 };
    if budget == 0 || usage <= percent(budget, relief.high_pct) {
        return 0;
    }
    // The pick, the `Evict` and the mark are one step under the registry's lock: a submission
    // that names a copy (`ensure_resident`) takes the same lock, so it sees either the copy still
    // hot or the copy marked paged out, never one paged out and marked resident.
    let mut g = lock();
    // Only a copy no submission still running names: the last one that did has finished.
    let finished = crate::host::submissions().1;
    // Only a copy nothing else holds: no list not yet reset names it and no descriptor slot views
    // it (the tree's own test, `references`), so nothing can reach the GPU with it except through
    // a list recorded after this, whose prelude pages it back in.
    let mut cold: Vec<Candidate> = g
        .values()
        .filter(|e| e.resident && e.last_submission <= finished && e.cold(relief.idle_ms, relief.idle_frames))
        .filter(|e| crate::host::references(&e.object) <= 2)
        .map(|e| Candidate { key: e.object.as_raw() as usize, used: e.used.load(Relaxed), high: e.high, bytes: e.bytes })
        .collect();
    if cold.is_empty() {
        return 0;
    }
    let keys = pick(&mut cold, usage, budget, relief.low_pct);
    if keys.is_empty() {
        return 0;
    }
    let objects: Vec<Option<ID3D12Pageable>> =
        keys.iter().filter_map(|key| g.get(key)?.object.cast::<ID3D12Pageable>().ok()).map(Some).collect();
    if objects.len() != keys.len() {
        return 0;
    }
    // SAFETY: live resources of the device's, each of them its own pageable object.
    if let Err(e) = unsafe { device.Evict(&objects) } {
        tracing::warn!(error = %e, count = objects.len(), "card memory: the card would not page out host copies");
        return 0;
    }
    let (mut moved, mut count) = (0u64, 0u64);
    for key in &keys {
        if let Some(entry) = g.get_mut(key) {
            entry.resident = false;
            moved += entry.bytes;
            count += 1;
        }
    }
    EVICTED.fetch_add(count, Relaxed);
    EVICTED_BYTES.fetch_add(moved, Relaxed);
    drop(g);
    // The reading this round decided on is the reading before it: what it paged out is not in use
    // any more, and a burst of allocations would otherwise evict a batch for a usage that is gone.
    READING[1].store(READING[1].load(Relaxed).saturating_sub(moved), Relaxed);
    STATS[0].fetch_add(count, Relaxed);
    STATS[1].fetch_add(moved, Relaxed);
    if relief.pass {
        STATS[5].fetch_add(1, Relaxed);
    }
    moved
}

/// Says what a round moved, at most every [`SAID_EVERY`], and the first one at once.
fn say(relief: Relief, moved: u64) {
    const SAID_EVERY: Duration = Duration::from_secs(5);
    static SAID: Mutex<Option<Instant>> = Mutex::new(None);
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.is_some_and(|at| at.elapsed() < SAID_EVERY) {
        return;
    }
    *said = Some(Instant::now());
    let Some([budget, usage, ..]) = reading() else { return };
    tracing::info!(
        moved_mb = moved >> 20,
        paged_out_mb = EVICTED_BYTES.load(Relaxed) >> 20,
        in_use_mb = usage >> 20,
        budget_mb = budget >> 20,
        pass = relief.pass,
        "card memory: paged out host copies nothing asked for; {} MB of the card's own in use of a budget of {} MB",
        usage >> 20,
        budget >> 20
    );
}

/// Makes room for `bytes` that are about to be made resident (`VICTORY_VRAM_EVICT`). A no-op
/// otherwise.
pub(crate) fn make_room(device: &ID3D12Device) {
    if !eviction_on() {
        return;
    }
    let _ = reading();
    if !pressed() {
        return;
    }
    let moved = evict(device, Relief::pressure());
    if moved != 0 {
        say(Relief::pressure(), moved);
    }
}

/// Makes `bytes` on `heap` (the card's own memory): once there is room, and in shared memory when
/// the card refuses it (`E_OUTOFMEMORY`, `VICTORY_VRAM_EVICT`). `make` is given the heap properties to create
/// on. Answers what it made and whether it went to shared memory.
pub(crate) fn create<T>(
    device: &ID3D12Device,
    heap: &D3D12_HEAP_PROPERTIES,
    bytes: u64,
    make: impl Fn(&D3D12_HEAP_PROPERTIES) -> windows::core::Result<T>,
) -> (windows::core::Result<T>, bool) {
    if !eviction_on() {
        return (make(heap), false);
    }
    make_room(device);
    let Some(spill) = spill_properties(heap) else {
        return (make(heap), false);
    };
    // The card first and shared memory only when it refuses: memory the GPU reads from the PC's
    // side is slower, and worth it only when the alternative is failing.
    let made = match make(heap) {
        Err(e) if e.code() == E_OUTOFMEMORY => make(&spill).map(|v| (v, true)),
        other => other.map(|v| (v, false)),
    };
    let made = made.map(|(what, spilled)| {
        if spilled {
            let spills = STATS[3].fetch_add(1, Relaxed) + 1;
            STATS[4].fetch_add(bytes, Relaxed);
            if spills <= 4 {
                tracing::warn!(
                    mb = bytes >> 20,
                    spills,
                    spilled_mb = STATS[4].load(Relaxed) >> 20,
                    "card memory: the card would not take memory, which is made in the PC's shared memory instead (VICTORY_VRAM_EVICT)"
                );
            }
        }
        (what, spilled)
    });
    match made {
        Ok((what, spilled)) => (Ok(what), spilled),
        Err(e) => (Err(e), false),
    }
}

/// The heap properties that put `heap`'s memory in the PC's shared memory instead of the card's,
/// for a heap of the card's own. `None` for a heap that is not the card's, or one the card cannot
/// put in the PC's memory.
fn spill_properties(heap: &D3D12_HEAP_PROPERTIES) -> Option<D3D12_HEAP_PROPERTIES> {
    if heap.Type == D3D12_HEAP_TYPE_CUSTOM || heap.CreationNodeMask > 1 || heap.VisibleNodeMask > 1 {
        return None;
    }
    // A default heap is the card's own; upload and readback heaps are already the PC's.
    if heap.Type != D3D12_HEAP_TYPE_DEFAULT {
        return None;
    }
    Some(D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        CreationNodeMask: heap.CreationNodeMask,
        VisibleNodeMask: heap.VisibleNodeMask,
    })
}

/// The budget pass's own bookkeeping.
#[derive(Default)]
struct Pass {
    /// What the last pass that paged memory out moved, and what [`EVICTED_BYTES`] held before it
    /// ran: whether that much is still out is what says the pass helped.
    freed: Option<(u64, u64)>,
    /// Passes in a row whose memory came back.
    undone: u32,
    /// No pass before this.
    quiet_until: Option<Instant>,
    /// When a pressed pass last said nothing was cold enough.
    pressed_at: Option<Instant>,
}

/// `VICTORY_VRAM_BUDGET=1`: starts the pass over the card's memory, once, on a thread of its own
/// (`card-memory-pass`). A no-op without the switch.
pub(crate) fn start_pass() {
    static STARTED: Once = Once::new();
    if !pass_on() {
        return;
    }
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("card-memory-pass".into()).spawn(|| {
            let mut pass = Pass::default();
            loop {
                std::thread::sleep(PASS_EVERY);
                pass_once(&mut pass);
            }
        });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "card memory: no thread for the pass over the card's budget (VICTORY_VRAM_BUDGET)");
        }
    });
}

/// One pass: above `VICTORY_VRAM_HIGH_PCT` of the budget, page out the coldest host copies down
/// to `VICTORY_VRAM_LOW_PCT`.
fn pass_once(pass: &mut Pass) {
    let Some(host) = crate::host::host() else { return };
    let Some([budget, before, ..]) = host.video_memory() else { return };
    if budget == 0 {
        return;
    }
    let relief = Relief::budget();
    let now = Instant::now();
    if before <= percent(budget, relief.high_pct) {
        pass.freed = None;
        pass.undone = 0;
        return;
    }
    if pass.quiet_until.is_some_and(|until| now < until) {
        return;
    }
    if let Some((moved, held_before)) = pass.freed.take()
        && undone(EVICTED_BYTES.load(Relaxed).saturating_sub(held_before), moved)
    {
        pass.undone += 1;
        STATS[6].fetch_add(1, Relaxed);
        if pass.undone >= 3 {
            pass.undone = 0;
            pass.quiet_until = Some(now + BACKOFF);
            tracing::warn!(
                moved_mb = moved >> 20,
                seconds = BACKOFF.as_secs(),
                "card memory pass: less than 80% of what the last pass paged out is still out (a submission makes resident what it uses); no pass for a while"
            );
        }
    }
    let held_before = EVICTED_BYTES.load(Relaxed);
    let moved = evict(&host.device, relief);
    if moved != 0 {
        pass.freed = Some((moved, held_before));
        say(relief, moved);
        return;
    }
    if pass.pressed_at.is_none_or(|at| now.duration_since(at) >= BACKOFF) {
        pass.pressed_at = Some(now);
        tracing::warn!(
            in_use_mb = before >> 20,
            budget_mb = budget >> 20,
            "card memory pass: the card's own memory is over its high water mark and nothing was cold enough to page out"
        );
    }
}

/// What [`STATS`] holds, said with the rest of the run's memory (the frame-rate line).
pub(crate) fn line() {
    if !on() {
        return;
    }
    let [out, out_bytes, back, spills, spilled, passes, undone, refused] = STATS.each_ref().map(|a| a.load(Relaxed));
    if out == 0 && back == 0 && spills == 0 && passes == 0 {
        return;
    }
    tracing::info!(
        paged_out = out,
        paged_out_mb = out_bytes >> 20,
        paged_in = back,
        spilled = spills,
        spilled_mb = spilled >> 20,
        passes,
        passes_undone = undone,
        refused,
        "card memory under the layer's own budget (VICTORY_VRAM_EVICT, VICTORY_VRAM_BUDGET), since the start: {out} host copies paged out ({} MB), {back} paged in, {spills} creations in shared memory ({} MB), {passes} passes that moved memory, {undone} undone, {refused} refused back on the card",
        out_bytes >> 20,
        spilled >> 20
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_is_whole_percents_of_a_reading() {
        assert_eq!(percent(10 * MIB, 90), 9 * MIB);
        assert_eq!(percent(1024, 50), 512);
        assert_eq!(percent(0, 90), 0);
    }

    #[test]
    fn water_marks_must_be_a_range() {
        assert_eq!(pcts(None, None), (90, 85));
        assert_eq!(pcts(Some("95"), Some("70")), (95, 70));
        assert_eq!(pcts(Some("0"), Some("85")), (90, 85));
        assert_eq!(pcts(Some("101"), Some("85")), (90, 85));
        assert_eq!(pcts(Some("80"), Some("85")), (90, 85));
        assert_eq!(pcts(Some("80"), Some("80")), (90, 85));
        assert_eq!(pcts(Some(" 95 "), Some("x")), (95, 85));
    }

    #[test]
    fn a_hot_pass_is_undone_when_its_memory_came_back() {
        assert!(undone(79, 100));
        assert!(!undone(80, 100));
        assert!(!undone(0, 0));
    }

    #[test]
    fn the_coldest_go_first_and_the_bigger_before_the_smaller() {
        let candidate = |key, used, high, bytes| Candidate { key, used, high, bytes };
        let mut cold = vec![
            candidate(1, 300, false, 100),
            candidate(2, 100, false, 100),
            candidate(3, 100, false, 200),
            candidate(4, 100, true, 300),
            candidate(5, 200, true, 400),
        ];
        // From 95% down to 80% of 1000: one copy of 200 bytes is enough.
        assert_eq!(pick(&mut cold, 950, 1000, 80), vec![3]);
        // Down to 50%: the coldest first, the bigger one of two, protected targets after them.
        assert_eq!(pick(&mut cold, 950, 1000, 50), vec![3, 2, 4]);
        // Already under the low water mark: nothing.
        assert!(pick(&mut cold, 400, 1000, 50).is_empty());
    }

    #[test]
    fn a_heap_of_the_cards_own_has_a_shared_one_to_fall_back_to() {
        let card = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let shared = spill_properties(&card).expect("a card heap spills");
        assert_eq!(shared.MemoryPoolPreference, D3D12_MEMORY_POOL_L0);
        assert_eq!(shared.Type, D3D12_HEAP_TYPE_CUSTOM);
        // Already shared, or of two nodes: nothing to fall back to.
        assert!(spill_properties(&shared).is_none());
    }
}
