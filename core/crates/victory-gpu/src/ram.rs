//! The PC's own memory on a ladder: the layer's caches go back by age as it gets short.
//!
//! The Core's caches are kept for speed, not because anything needs them: upload chunks and copy
//! sources it did not have to make again (`host::free_spares`), and the host copies of title
//! textures (the sweep in `resource::let_go_idle`). The sweep's own bound is commit-based — it
//! looks at how much of the pagefile is left, not at how much RAM is free — and commit was never
//! the whole story on a 32 GB PC running a title that commits 35 GB. This adds the other half, on
//! dmtr's ladder (DMTR-1337/dmtr-emulator 47c9318, `src/render/src/host.rs` 406-425) as the
//! legacy Core keeps it (`mem_sweep.rs`):
//!
//! | free physical RAM | how long memory may go unused before it goes |
//! | --- | --- |
//! | 12 GiB or more | 300 s |
//! | 4 GiB or more | 10 s |
//! | 2 to 4 GiB | 5 s |
//! | under 2 GiB | 2 s |
//!
//! If you free by age alone you free what a slow frame will use next: at the 1-2 fps the world
//! starts at, "2 s unused" can be the frame being recorded now. So the bound is applied to host
//! copies by the sweep's own test, which also wants frames (four, and the copy held by nothing),
//! and to the scratch caches by `EVERY` alone, which nothing else refers to.
//!
//! There were two trims beside the ladder, `VICTORY_RAM_TRIM` (the files mapped into the process
//! taken out of its working set) and `VICTORY_WORKING_SET_TRIM_S` (the whole working set, on a
//! clock). Both are gone: neither can tell a page in use from one that is not, so both took the
//! pages the next frame touches. A run with both on took the working set from 1,638 MB to 146 MB
//! and then paged it back in through 1-2 s stalls, and memory available did not rise, as the
//! trimmed private pages waited on the modified list. Windows trims a process's working set by
//! age on its own when it is short, which is the trim that keeps what is in use.
//!
//! The ladder is on by default; `VICTORY_RAM_LADDER=0` turns it off. The switch is read once.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Once;
use std::time::Duration;

const GIB: u64 = 1 << 30;

/// The ladder's rungs, in milliseconds (dmtr's `KEPT_MS`, `NORMAL_MS`, `MODERATE_MS`, `HIGH_MS`).
const KEPT_MS: u64 = 300_000;
const NORMAL_MS: u64 = 10_000;
const MODERATE_MS: u64 = 5_000;
const HIGH_MS: u64 = 2_000;

/// How often the thread steps.
const EVERY: Duration = Duration::from_secs(1);

/// `VICTORY_RAM_LADDER` (on; `=0` off): the ladder runs.
pub(crate) fn ladder_on() -> bool {
    crate::toggled!("VICTORY_RAM_LADDER")
}

/// What this run freed (`[scratch frees, scratch bytes, the rung of the last look]`).
static STATS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// The ladder's rung: how long memory may go unused, with `free` bytes of physical RAM available.
fn rung_ms(free: u64) -> u64 {
    if free >= 12 * GIB {
        KEPT_MS
    } else if free >= 4 * GIB {
        NORMAL_MS
    } else if free >= 2 * GIB {
        MODERATE_MS
    } else {
        HIGH_MS
    }
}

/// How long a host copy may go unused before the sweep may let it go, by the free RAM of the
/// moment: `None` when the ladder is off, or on its top rung (12 GiB or more free), where it
/// shortens nothing; the sweep then uses its own bounds, the card's rule among them.
pub(crate) fn idle_ms() -> Option<u64> {
    if !ladder_on() {
        return None;
    }
    let free = crate::host::available_physical_ram()?;
    let rung = rung_ms(free);
    STATS[2].store(rung, Relaxed);
    (rung < KEPT_MS).then_some(rung)
}

/// Starts this module's thread (`victory-ram`): the ladder's scratch frees, once a second. A no-op
/// without `VICTORY_RAM_LADDER`, and started once.
pub(crate) fn start() {
    static STARTED: Once = Once::new();
    if !ladder_on() {
        return;
    }
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("victory-ram".into()).spawn(|| loop {
            std::thread::sleep(EVERY);
            ladder_step();
        });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "no thread for the memory ladder (VICTORY_RAM_LADDER)");
        }
    });
}

/// One step of the ladder: short of RAM, the scratch caches go. Host copies are the sweep's own
/// business (`resource::let_go_idle` takes [`idle_ms`] as its bound), and it runs from the submit
/// path where a frame is, not here.
fn ladder_step() {
    let Some(free) = crate::host::available_physical_ram() else { return };
    let rung = rung_ms(free);
    STATS[2].store(rung, Relaxed);
    // Scratch that is let go is made again by the next frame that needs it: freeing it every
    // second only churns (a run freed 4 GB in two minutes and made it all again). It goes once
    // per rung's bound, and only once the PC is under 4 GiB free.
    static LAST_MS: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::coarse_ms();
    if rung > MODERATE_MS || now.saturating_sub(LAST_MS.load(Relaxed)) < rung {
        return;
    }
    LAST_MS.store(now, Relaxed);
    let freed = crate::host::free_spares();
    if freed == 0 {
        return;
    }
    let frees = STATS[0].fetch_add(1, Relaxed) + 1;
    STATS[1].fetch_add(freed, Relaxed);
    if frees == 1 || frees.is_multiple_of(10) {
        tracing::info!(
            free_mb = free >> 20,
            freed_mb = freed >> 20,
            idle_s = rung / 1000,
            "memory ladder (VICTORY_RAM_LADDER): {} MB of scratch upload buffers let go; {} MB of RAM free, so memory unused for {} s may go",
            freed >> 20,
            free >> 20,
            rung / 1000
        );
    }
}

/// What [`STATS`] holds, said with the rest of the run's memory (the frame-rate line).
pub(crate) fn line() {
    if !ladder_on() {
        return;
    }
    let [frees, freed, rung] = STATS.each_ref().map(|a| a.load(Relaxed));
    if frees == 0 {
        return;
    }
    tracing::info!(
        scratch_frees = frees,
        scratch_mb = freed >> 20,
        idle_bound_s = rung / 1000,
        "memory ladder (VICTORY_RAM_LADDER), since the start: {frees} scratch frees ({} MB); memory unused for {} s may go now",
        freed >> 20,
        rung / 1000
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ladder_shortens_as_ram_goes() {
        assert_eq!(rung_ms(32 * GIB), KEPT_MS);
        assert_eq!(rung_ms(12 * GIB), KEPT_MS);
        assert_eq!(rung_ms(12 * GIB - 1), NORMAL_MS);
        assert_eq!(rung_ms(4 * GIB), NORMAL_MS);
        assert_eq!(rung_ms(4 * GIB - 1), MODERATE_MS);
        assert_eq!(rung_ms(2 * GIB), MODERATE_MS);
        assert_eq!(rung_ms(2 * GIB - 1), HIGH_MS);
        assert_eq!(rung_ms(0), HIGH_MS);
    }
}
