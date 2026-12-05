//! What the Core's DirectStorage has done, for the log, the overlay and `GetStats`: bytes read and
//! written, requests in flight, the time from enqueue to completion, open files and queues, and
//! what it refused. Plain counters, updated from the title's threads and the I/O threads.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use crate::abi::{PRIORITY_COUNT, PriorityStats, Stats};
use crate::request::{Refusals, Refused};

pub struct Counters {
    pub bytes_read: AtomicU64,
    pub bytes_written: AtomicU64,
    pub requests: AtomicU64,
    pub in_flight: AtomicU64,
    pub failures: AtomicU64,
    pub latency_ns: AtomicU64,
    pub latency_max_ns: AtomicU64,
    pub completed: AtomicU64,
    pub inflated: AtomicU64,
    pub inflate_failures: AtomicU64,
    /// BCPack requests (zlib first or not), those that failed, the bytes they wrote and the time
    /// spent unpacking them.
    pub unpacked: AtomicU64,
    pub unpack_failures: AtomicU64,
    pub unpacked_bytes: AtomicU64,
    pub unpack_ns: AtomicU64,
    /// Under `storage.stage_times`: the time spent inflating zlib (alone or before BCPack), and
    /// `ReadFile` calls with their total and longest time, and the reads Windows finished inside
    /// the call rather than on its own.
    pub inflate_ns: AtomicU64,
    pub read_calls: AtomicU64,
    pub read_call_ns: AtomicU64,
    pub read_call_max_ns: AtomicU64,
    pub synchronous: AtomicU64,
    /// Destinations the CPU can't write: not committed, read-only, or a GPU-only resource's range.
    pub unwritable: AtomicU64,
    pub files_open: AtomicU64,
    pub files_max: AtomicU64,
    pub files_opened: AtomicU64,
    pub queues: [AtomicU64; PRIORITY_COUNT],
    pub queues_max: [AtomicU64; PRIORITY_COUNT],
    pub queues_made: [AtomicU64; PRIORITY_COUNT],
    pub statuses: [AtomicU64; PRIORITY_COUNT],
    pub fences: [AtomicU64; PRIORITY_COUNT],
    pub requests_by_priority: [AtomicU64; PRIORITY_COUNT],
    pub pending_by_priority: [AtomicU64; PRIORITY_COUNT],
    pub source_bytes: [AtomicU64; PRIORITY_COUNT],
    pub destination_bytes: [AtomicU64; PRIORITY_COUNT],
    pub refused: Refusals,
    /// Each stage's total and longest time, and how many requests reached it ([`Stage`]).
    pub stage_ns: [AtomicU64; STAGES],
    pub stage_max_ns: [AtomicU64; STAGES],
    pub stage_count: [AtomicU64; STAGES],
}

/// Where a request's time goes between its enqueue and its completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Enqueued, until the title submits it.
    Held,
    /// Submitted, until an issuing thread takes it: waiting for room among the reads in
    /// flight, or behind higher priorities.
    Queued,
    /// Taken, until its destination in physical pages has the Core's addresses (none for a
    /// destination in virtual memory).
    Mapping,
    /// Until its destination is committed and held writable for write tracking.
    Tracking,
    /// Until its destination is checked writable and its staging buffer made, and its read is
    /// about to start (a memory source: about to be posted).
    Checking,
    /// Its read started, until a completion thread takes it: the file read, and its completion
    /// waiting for a free completion thread when they are all busy (for a memory source, only
    /// that wait).
    Reading,
    /// Taken by a completion thread, until it starts inflating, unpacking or copying: BCPack's
    /// wait for the format's tables.
    Waiting,
    /// Inflating, unpacking or copying, until it is reported.
    Decoding,
}

pub const STAGES: usize = 8;

static STAGE_TIMES: AtomicBool = AtomicBool::new(false);

/// Turns the per-stage times on or off (setting `storage.stage_times`).
pub fn set_stage_times(on: bool) {
    STAGE_TIMES.store(on, Ordering::Relaxed);
}

pub fn stage_times() -> bool {
    STAGE_TIMES.load(Ordering::Relaxed)
}

/// Now, while the per-stage times are on.
pub fn stamp() -> Option<Instant> {
    stage_times().then(Instant::now)
}

/// When a request reached each stage; the stages after `enqueued` only while the per-stage times
/// are on.
#[derive(Clone, Copy, Debug)]
pub struct Times {
    pub enqueued: Instant,
    pub submitted: Option<Instant>,
    pub issued: Option<Instant>,
    pub mapped: Option<Instant>,
    pub tracked: Option<Instant>,
    pub started: Option<Instant>,
    pub arrived: Option<Instant>,
    pub decoding: Option<Instant>,
}

impl Times {
    pub fn submitted(enqueued: Instant, submitted: Option<Instant>) -> Times {
        Times { enqueued, submitted, issued: None, mapped: None, tracked: None, started: None, arrived: None, decoding: None }
    }
}

impl Stage {
    pub const ALL: [Stage; STAGES] =
        [Stage::Held, Stage::Queued, Stage::Mapping, Stage::Tracking, Stage::Checking, Stage::Reading, Stage::Waiting, Stage::Decoding];

    pub fn label(self) -> &'static str {
        match self {
            Stage::Held => "held",
            Stage::Queued => "queued",
            Stage::Mapping => "mapping",
            Stage::Tracking => "tracking",
            Stage::Checking => "checking",
            Stage::Reading => "reading",
            Stage::Waiting => "waiting",
            Stage::Decoding => "decoding",
        }
    }
}

/// The process's counters.
pub static COUNTERS: Counters = Counters::new();

impl Default for Counters {
    fn default() -> Counters {
        Counters::new()
    }
}

fn add(c: &AtomicU64, n: u64) {
    c.fetch_add(n, Ordering::Relaxed);
}

fn get(c: &AtomicU64) -> u64 {
    c.load(Ordering::Relaxed)
}

fn get32(c: &AtomicU64) -> u32 {
    get(c).min(u64::from(u32::MAX)) as u32
}

/// Rises and records the high-water mark.
fn rise(current: &AtomicU64, max: &AtomicU64) {
    let now = current.fetch_add(1, Ordering::Relaxed) + 1;
    max.fetch_max(now, Ordering::Relaxed);
}

impl Counters {
    #[allow(clippy::declare_interior_mutable_const)]
    pub const fn new() -> Counters {
        const Z: AtomicU64 = AtomicU64::new(0);
        Counters {
            bytes_read: Z,
            bytes_written: Z,
            requests: Z,
            in_flight: Z,
            failures: Z,
            latency_ns: Z,
            latency_max_ns: Z,
            completed: Z,
            inflated: Z,
            inflate_failures: Z,
            unpacked: Z,
            unpack_failures: Z,
            unpacked_bytes: Z,
            unpack_ns: Z,
            inflate_ns: Z,
            read_calls: Z,
            read_call_ns: Z,
            read_call_max_ns: Z,
            synchronous: Z,
            unwritable: Z,
            files_open: Z,
            files_max: Z,
            files_opened: Z,
            queues: [Z; PRIORITY_COUNT],
            queues_max: [Z; PRIORITY_COUNT],
            queues_made: [Z; PRIORITY_COUNT],
            statuses: [Z; PRIORITY_COUNT],
            fences: [Z; PRIORITY_COUNT],
            requests_by_priority: [Z; PRIORITY_COUNT],
            pending_by_priority: [Z; PRIORITY_COUNT],
            source_bytes: [Z; PRIORITY_COUNT],
            destination_bytes: [Z; PRIORITY_COUNT],
            refused: Refusals::new(),
            stage_ns: [Z; STAGES],
            stage_max_ns: [Z; STAGES],
            stage_count: [Z; STAGES],
        }
    }

    pub fn stage(&self, stage: Stage, ns: u64) {
        let i = stage as usize;
        add(&self.stage_ns[i], ns);
        add(&self.stage_count[i], 1);
        self.stage_max_ns[i].fetch_max(ns, Ordering::Relaxed);
    }

    /// A `ReadFile` call that took `ns`; `at_once` when Windows finished the read inside it.
    pub fn read_call(&self, ns: u64, at_once: bool) {
        add(&self.read_calls, 1);
        add(&self.read_call_ns, ns);
        self.read_call_max_ns.fetch_max(ns, Ordering::Relaxed);
        if at_once {
            add(&self.synchronous, 1);
        }
    }

    /// Splits a finished request's time into the stages it reached.
    pub fn staged(&self, t: &Times, now: Instant) {
        let span = |from: Instant, to: Instant| to.saturating_duration_since(from).as_nanos().min(u128::from(u64::MAX)) as u64;
        let Some(submitted) = t.submitted else { return };
        self.stage(Stage::Held, span(t.enqueued, submitted));
        let mut at = submitted;
        for (stage, reached) in [
            (Stage::Queued, t.issued),
            (Stage::Mapping, t.mapped),
            (Stage::Tracking, t.tracked),
            (Stage::Checking, t.started),
            (Stage::Reading, t.arrived),
            (Stage::Waiting, t.decoding),
        ] {
            let Some(reached) = reached else { return };
            self.stage(stage, span(at, reached));
            at = reached;
        }
        self.stage(Stage::Decoding, span(at, now));
    }

    /// Each stage reached: its label, average and longest time in ms.
    pub fn stages(&self) -> Vec<(&'static str, f64, f64)> {
        Stage::ALL
            .iter()
            .filter_map(|&s| {
                let i = s as usize;
                let n = get(&self.stage_count[i]);
                (n > 0).then(|| (s.label(), get(&self.stage_ns[i]) as f64 / n as f64 / 1e6, get(&self.stage_max_ns[i]) as f64 / 1e6))
            })
            .collect()
    }

    /// A request entered a queue at priority index `p`.
    pub fn enqueued(&self, p: usize) {
        add(&self.requests, 1);
        add(&self.requests_by_priority[p], 1);
        add(&self.pending_by_priority[p], 1);
    }

    pub fn started(&self) {
        add(&self.in_flight, 1);
    }

    /// A request at priority `p` finished, started or not, `latency_ns` after it was enqueued.
    pub fn finished(&self, p: usize, started: bool, failed: bool, latency_ns: u64) {
        if started {
            self.in_flight.fetch_sub(1, Ordering::Relaxed);
        }
        self.pending_by_priority[p].fetch_sub(1, Ordering::Relaxed);
        if failed {
            add(&self.failures, 1);
        }
        add(&self.completed, 1);
        add(&self.latency_ns, latency_ns);
        self.latency_max_ns.fetch_max(latency_ns, Ordering::Relaxed);
    }

    pub fn moved(&self, p: usize, read: u64, written: u64) {
        add(&self.bytes_read, read);
        add(&self.bytes_written, written);
        add(&self.source_bytes[p], read);
        add(&self.destination_bytes[p], written);
    }

    pub fn refuse(&self, refused: Refused) {
        self.refused.count(refused);
    }

    pub fn file_opened(&self) {
        add(&self.files_opened, 1);
        rise(&self.files_open, &self.files_max);
    }

    pub fn file_closed(&self) {
        self.files_open.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn queue_made(&self, p: usize) {
        add(&self.queues_made[p], 1);
        rise(&self.queues[p], &self.queues_max[p]);
    }

    pub fn queue_gone(&self, p: usize) {
        self.queues[p].fetch_sub(1, Ordering::Relaxed);
    }

    /// The console's `DSTORAGE_STATS` from these counters. The Core reads files, not virtual disks,
    /// and has no staging buffer, so those fields stay 0.
    pub fn stats(&self) -> Stats {
        let mut s = Stats::default();
        for p in 0..PRIORITY_COUNT {
            s.priority[p] = PriorityStats {
                current_queues: get32(&self.queues[p]),
                max_queues: get32(&self.queues_max[p]),
                cumulative_queues: get32(&self.queues_made[p]),
                total_status: get32(&self.statuses[p]),
                total_fences: get32(&self.fences[p]),
                pending_requests: get32(&self.pending_by_priority[p]),
                total_requests: get32(&self.requests_by_priority[p]),
                total_source_bytes: get(&self.source_bytes[p]),
                total_destination_bytes: get(&self.destination_bytes[p]),
            };
        }
        s.pending_storage_requests = get32(&self.in_flight);
        s.total_storage_requests = get32(&self.requests);
        s.storage_errors = get32(&self.failures);
        s.total_decompression_requests = get32(&self.inflated).saturating_add(get32(&self.unpacked));
        s.decompression_errors = get32(&self.inflate_failures).saturating_add(get32(&self.unpack_failures));
        s.current_open_files = get32(&self.files_open);
        s.max_open_files = get32(&self.files_max);
        s.cumulative_open_files = get32(&self.files_opened);
        s.error_count = get32(&self.failures);
        s
    }

    /// Lines for the overlay and the log.
    pub fn summary(&self) -> Vec<String> {
        const MB: f64 = 1024.0 * 1024.0;
        let completed = get(&self.completed);
        let avg = if completed == 0 { 0.0 } else { get(&self.latency_ns) as f64 / completed as f64 / 1e6 };
        let queues: u64 = self.queues.iter().map(get).sum();
        let mut lines = vec![
            format!(
                "DirectStorage: {} queues, {} files open, {} requests, {} failed",
                queues,
                get(&self.files_open),
                get(&self.requests),
                get(&self.failures)
            ),
            format!(
                "read {:.1} MB, wrote {:.1} MB, {} in flight, latency {:.2} ms avg, {:.2} ms max",
                get(&self.bytes_read) as f64 / MB,
                get(&self.bytes_written) as f64 / MB,
                get(&self.in_flight),
                avg,
                get(&self.latency_max_ns) as f64 / 1e6
            ),
        ];
        let stages = self.stages();
        if !stages.is_empty() {
            let parts: Vec<String> = stages.iter().map(|(label, avg, max)| format!("{label} {avg:.2}/{max:.2}")).collect();
            lines.push(format!("stages, ms avg/max: {}", parts.join(", ")));
        }
        let calls = get(&self.read_calls);
        if calls > 0 {
            lines.push(format!(
                "ReadFile: {calls} calls, {:.3} ms avg, {:.2} ms max, {} finished inside the call",
                get(&self.read_call_ns) as f64 / calls as f64 / 1e6,
                get(&self.read_call_max_ns) as f64 / 1e6,
                get(&self.synchronous)
            ));
        }
        let inflate_ns = get(&self.inflate_ns);
        if inflate_ns > 0 {
            let n = get(&self.inflated).max(1);
            lines.push(format!(
                "zlib: {} inflated, {:.1} ms, {:.1} us each",
                get(&self.inflated),
                inflate_ns as f64 / 1e6,
                inflate_ns as f64 / n as f64 / 1e3
            ));
        }
        let unpacked = get(&self.unpacked);
        if unpacked > 0 {
            let secs = get(&self.unpack_ns) as f64 / 1e9;
            let bytes = get(&self.unpacked_bytes) as f64;
            let rate = if secs > 0.0 { bytes / MB / secs } else { 0.0 };
            lines.push(format!(
                "BCPack: {unpacked} unpacked, {:.1} MB, {rate:.0} MB/s a worker, {} failed",
                bytes / MB,
                get(&self.unpack_failures)
            ));
        }
        let mut refused: Vec<String> = self.refused.counts().into_iter().map(|(name, n)| format!("{name} x{n}")).collect();
        if get(&self.unwritable) > 0 {
            refused.push(format!("destination the CPU can't write x{}", get(&self.unwritable)));
        }
        if !refused.is_empty() {
            lines.push(format!("refused: {}", refused.join(", ")));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::{Request, SOURCE_FILE};
    use crate::request::{Fails, plan};

    #[test]
    fn a_requests_time_is_split_into_the_stages_it_reached() {
        use std::time::Duration;
        let c = Counters::default();
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let times = |submitted, reached: Option<[u64; 6]>| {
            let at = |i: usize| reached.map(|r| ms(r[i]));
            Times {
                enqueued: t,
                submitted: Some(ms(submitted)),
                issued: at(0),
                mapped: at(1),
                tracked: at(2),
                started: at(3),
                arrived: at(4),
                decoding: at(5),
            }
        };
        c.staged(&times(1, Some([3, 4, 6, 7, 9, 13])), ms(18));
        c.staged(&times(2, None), ms(2));
        let stages = c.stages();
        let labels: Vec<&str> = stages.iter().map(|s| s.0).collect();
        assert_eq!(labels, ["held", "queued", "mapping", "tracking", "checking", "reading", "waiting", "decoding"]);
        let rounded: Vec<(f64, f64)> = stages.iter().map(|s| ((s.1 * 10.0).round() / 10.0, (s.2 * 10.0).round() / 10.0)).collect();
        assert_eq!(
            rounded,
            [(1.5, 2.0), (2.0, 2.0), (1.0, 1.0), (2.0, 2.0), (1.0, 1.0), (2.0, 2.0), (4.0, 4.0), (5.0, 5.0)],
            "a request not started counts only as held"
        );
        assert!(c.summary().iter().any(|l| l.starts_with("stages, ms avg/max: held 1.50/2.00, queued 2.00/2.00")));
    }

    #[test]
    fn read_calls_and_zlib_time_have_lines_once_counted() {
        let c = Counters::default();
        assert!(!c.summary().iter().any(|l| l.starts_with("ReadFile") || l.starts_with("zlib")), "off by default");
        c.read_call(1_000_000, true);
        c.read_call(3_000_000, false);
        c.inflated.fetch_add(4, Ordering::Relaxed);
        c.inflate_ns.fetch_add(10_000_000, Ordering::Relaxed);
        let lines = c.summary();
        assert!(lines.contains(&"ReadFile: 2 calls, 2.000 ms avg, 3.00 ms max, 1 finished inside the call".to_owned()), "{lines:?}");
        assert!(lines.contains(&"zlib: 4 inflated, 10.0 ms, 2500.0 us each".to_owned()), "{lines:?}");
    }

    #[test]
    fn the_summary_names_traffic_latency_and_refusals() {
        let c = Counters::default();
        c.queue_made(1);
        c.file_opened();
        c.enqueued(1);
        c.started();
        c.moved(1, 2 * 1024 * 1024, 4 * 1024 * 1024);
        c.finished(1, true, false, 2_000_000);
        c.enqueued(1);
        let r = Request {
            options: 7 << 1 | 1,
            destination: 1,
            destination_page_offset: 0,
            destination_size: 64,
            source: 1,
            file_offset: 0,
            source_size: 16,
            intermediate_size: 32,
            cancellation_tag: 0,
            name: std::ptr::null(),
        };
        let Err(Fails::Refused(refused)) = plan(&r, SOURCE_FILE, 0) else { panic!("refused") };
        c.refuse(refused);
        c.finished(1, false, true, 0);
        let lines = c.summary();
        assert_eq!(lines[0], "DirectStorage: 1 queues, 1 files open, 2 requests, 1 failed");
        assert_eq!(lines[1], "read 2.0 MB, wrote 4.0 MB, 0 in flight, latency 1.00 ms avg, 2.00 ms max");
        assert_eq!(lines[2], "refused: BCPack BC7 x1");
        let s = c.stats();
        assert_eq!((s.priority[1].total_requests, s.priority[1].pending_requests, s.priority[1].total_destination_bytes), (2, 0, 4 << 20));
        assert_eq!((s.current_open_files, s.priority[1].current_queues, s.storage_errors), (1, 1, 1));
    }
}
