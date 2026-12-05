//! `gpu.time_calls` (diagnostics, off by default): each draw and dispatch a list records is
//! bracketed by two GPU timestamps of its allocator's, resolved into a mapped readback buffer and
//! read when the title resets the allocator (when its fence says the GPU is done). The times are
//! summed by the programs the call ran, each named by an FNV-1a hash of its console code and its
//! length in dwords, and `gpu.activity`'s thread logs the programs that took the most GPU time every
//! 10 seconds, with the groups of each one's longest dispatch; for an indirect one, where its
//! arguments are and the groups (and count) they held when its allocator was reset. So a queue's
//! busy time can be named down to its programs. Plain Rust but for the host's timestamps.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

static ON: AtomicBool = AtomicBool::new(false);
/// The host's timestamp ticks a second, from the first timed queue.
static FREQUENCY: AtomicU64 = AtomicU64::new(0);
static SUMS: Mutex<BTreeMap<Call, Sum>> = Mutex::new(BTreeMap::new());

/// How many programs the line names.
const SHOWN: usize = 8;

pub fn set_on(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

pub fn set_frequency(ticks_a_second: u64) {
    let _ = FREQUENCY.compare_exchange(0, ticks_a_second, Ordering::Relaxed, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Draw,
    Mesh,
    Dispatch,
}

/// A console program: an FNV-1a hash of its code and its length in dwords.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Program {
    pub id: u64,
    pub dwords: u32,
}

impl Program {
    pub fn of(code: &[u32]) -> Program {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in code.iter().flat_map(|d| d.to_le_bytes()) {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        Program { id: h, dwords: code.len() as u32 }
    }
}

/// What a call ran: its kind and its programs, in stage order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Call {
    pub kind: Kind,
    pub programs: [Program; 3],
}

impl Call {
    pub fn new(kind: Kind, programs: impl IntoIterator<Item = Program>) -> Call {
        let mut p = [Program::default(); 3];
        for (slot, a) in p.iter_mut().zip(programs) {
            *slot = a;
        }
        Call { kind, programs: p }
    }
}

/// How a call was sized.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Shape {
    #[default]
    Draw,
    /// A dispatch of the groups the CPU gave.
    Groups([u32; 3]),
    /// An indirect dispatch: its first command's and its count's title addresses, its most commands, and the first
    /// command's groups and the count as they were when its allocator was reset (None where they couldn't be read).
    Indirect { args: u64, max: u32, count: Option<u64>, held: Option<[u32; 3]>, counted: Option<u32> },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sum {
    pub calls: u64,
    pub ns: u64,
    pub longest_ns: u64,
    /// How the longest call was sized.
    pub longest_shape: Shape,
}

impl Sum {
    fn take(&mut self, calls: u64, ns: u64, longest_ns: u64, shape: Shape) {
        self.calls += calls;
        self.ns += ns;
        if longest_ns >= self.longest_ns {
            self.longest_ns = longest_ns;
            self.longest_shape = shape;
        }
    }
}

/// Adds timed calls, as `(call, its shape, begin tick, end tick)`; a pair never written (both 0) is a
/// call whose list never ran, and isn't counted.
pub fn add(timed: impl IntoIterator<Item = (Call, Shape, u64, u64)>) {
    let _scope = owner_scope(Owner::GpuObjects);
    let freq = FREQUENCY.load(Ordering::Relaxed).max(1);
    let mut local: BTreeMap<Call, Sum> = BTreeMap::new();
    for (call, groups, begin, end) in timed {
        if begin == 0 && end == 0 {
            continue;
        }
        let ns = (u128::from(end.saturating_sub(begin)) * 1_000_000_000 / u128::from(freq)) as u64;
        local.entry(call).or_default().take(1, ns, ns, groups);
    }
    if local.is_empty() {
        return;
    }
    let mut sums = SUMS.lock().unwrap_or_else(|e| e.into_inner());
    for (call, s) in local {
        sums.entry(call).or_default().take(s.calls, s.ns, s.longest_ns, s.longest_shape);
    }
}

static DROPPED: Mutex<BTreeMap<(Call, String), u64>> = Mutex::new(BTreeMap::new());

/// How much of a drop's reason the line keeps.
const WHY: usize = 120;

/// A draw or dispatch that didn't record (refused, skipped while its pipeline compiles, or dropped), and why.
pub fn dropped(call: Call, why: &str) {
    let _scope = owner_scope(Owner::GpuObjects);
    let why: String = why.chars().take(WHY).collect();
    *DROPPED.lock().unwrap_or_else(|e| e.into_inner()).entry((call, why)).or_default() += 1;
}

/// The log line for the calls dropped since the last one, the most dropped first, or None when there were none.
pub fn take_dropped_line() -> Option<String> {
    let _scope = owner_scope(Owner::GpuObjects);
    let dropped = std::mem::take(&mut *DROPPED.lock().unwrap_or_else(|e| e.into_inner()));
    dropped_line(dropped)
}

fn dropped_line(dropped: BTreeMap<(Call, String), u64>) -> Option<String> {
    if dropped.is_empty() {
        return None;
    }
    let total: u64 = dropped.values().sum();
    let mut most: Vec<((Call, String), u64)> = dropped.into_iter().collect();
    most.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let named: Vec<String> =
        most.iter().take(SHOWN).map(|((c, why), n)| format!("{} {} x{n} ({why})", kind_name(c.kind), programs_text(c))).collect();
    Some(format!("{total} calls not recorded; most: {}", named.join("; ")))
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Draw => "draw",
        Kind::Mesh => "mesh draw",
        Kind::Dispatch => "dispatch",
    }
}

/// A call as the logs name it: its kind and programs.
pub fn call_text(c: &Call) -> String {
    format!("{} {}", kind_name(c.kind), programs_text(c))
}

fn programs_text(c: &Call) -> String {
    let programs: Vec<String> = c.programs.iter().filter(|p| p.dwords != 0).map(|p| format!("{:016x}/{}", p.id, p.dwords)).collect();
    programs.join("+")
}

/// The log line for the calls timed since the last one, or None when there were none.
pub fn take_line() -> Option<String> {
    let _scope = owner_scope(Owner::GpuObjects);
    let sums = std::mem::take(&mut *SUMS.lock().unwrap_or_else(|e| e.into_inner()));
    line(sums)
}

fn line(sums: BTreeMap<Call, Sum>) -> Option<String> {
    if sums.is_empty() {
        return None;
    }
    let calls: u64 = sums.values().map(|s| s.calls).sum();
    let ns: u64 = sums.values().map(|s| s.ns).sum();
    let mut most: Vec<(Call, Sum)> = sums.into_iter().collect();
    most.sort_by(|a, b| b.1.ns.cmp(&a.1.ns).then(a.0.cmp(&b.0)));
    if let Some(args) = most.iter().find_map(|(_, s)| match s.longest_shape {
        Shape::Indirect { args, .. } => Some(args),
        _ => None,
    }) {
        super::probe::follow(args);
    }
    let named: Vec<String> = most
        .iter()
        .take(SHOWN)
        .map(|(c, s)| {
            let kind = kind_name(c.kind);
            let groups = match s.longest_shape {
                Shape::Draw => String::new(),
                Shape::Groups([x, y, z]) => format!(", {x}x{y}x{z} groups"),
                Shape::Indirect { args, max, count, held, counted } => {
                    let held = held.map_or_else(|| "unread".to_string(), |[x, y, z]| format!("{x}x{y}x{z} groups"));
                    let count = match (count, counted) {
                        (Some(at), Some(n)) => format!(", count {n} at {at:#x}"),
                        (Some(at), None) => format!(", count unread at {at:#x}"),
                        (None, _) => String::new(),
                    };
                    format!(", indirect at {args:#x} (max {max}): {held}{count}")
                }
            };
            format!(
                "{kind} {} x{} {:.1} ms (longest {:.1} ms{groups})",
                programs_text(c),
                s.calls,
                s.ns as f64 / 1e6,
                s.longest_ns as f64 / 1e6
            )
        })
        .collect();
    Some(format!("{calls} calls timed, {:.1} ms on the GPU; most: {}", ns as f64 / 1e6, named.join("; ")))
}

#[cfg(windows)]
pub use host::Timed;

#[cfg(windows)]
mod host {
    use std::ffi::c_void;

    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows::Win32::System::Threading::GetCurrentProcess;
    use xsemu_telemetry::{Charge, Domain, Owner, charge};

    use super::{Call, Shape};
    use crate::d3d;

    /// Calls a heap of [`Timed`] times: two timestamps each.
    const PER_HEAP: u32 = 256;

    struct Heap {
        queries: ID3D12QueryHeap,
        _readback: ID3D12Resource,
        mapped: *const u64,
        _charge: Charge,
    }

    /// An allocator's timed calls since its last reset, and the heaps they use, kept across resets.
    #[derive(Default)]
    pub struct Timed {
        heaps: Vec<Heap>,
        calls: Vec<(Call, Shape)>,
        /// A heap the host refused: this allocator times no more.
        refused: bool,
    }

    // SAFETY: query heaps and buffers are free-threaded; the mapping is read under the allocator's lock.
    unsafe impl Send for Timed {}

    impl Timed {
        /// Records `issue` on `list` between two timestamps when timing is on; `issue` gives the
        /// groups of a dispatch the CPU sized.
        pub fn around(&mut self, device: &ID3D12Device, list: &ID3D12GraphicsCommandList, call: Call, issue: impl FnOnce() -> Shape) {
            if !super::on() || self.refused {
                issue();
                return;
            }
            let n = self.calls.len() as u32;
            let (heap, k) = ((n / PER_HEAP) as usize, n % PER_HEAP);
            if heap == self.heaps.len() {
                match Self::heap(device) {
                    Ok(h) => self.heaps.push(h),
                    Err(e) => {
                        eprintln!("xsemu-core: gpu.time_calls: no timestamps for an allocator: {e}");
                        self.refused = true;
                        issue();
                        return;
                    }
                }
            }
            let h = &self.heaps[heap];
            // SAFETY: a recording host list; the heap and buffer live until the allocator's lists are done.
            unsafe { list.EndQuery(&h.queries, D3D12_QUERY_TYPE_TIMESTAMP, k * 2) };
            let groups = issue();
            // SAFETY: as above.
            unsafe {
                list.EndQuery(&h.queries, D3D12_QUERY_TYPE_TIMESTAMP, k * 2 + 1);
                list.ResolveQueryData(&h.queries, D3D12_QUERY_TYPE_TIMESTAMP, k * 2, 2, &h._readback, u64::from(k) * 16);
            }
            self.calls.push((call, groups));
        }

        fn heap(device: &ID3D12Device) -> windows::core::Result<Heap> {
            let bytes = u64::from(PER_HEAP) * 16;
            // SAFETY: a valid device and descriptions; the readback buffer stays mapped for its life.
            unsafe {
                let mut q: Option<ID3D12QueryHeap> = None;
                device.CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: PER_HEAP * 2, NodeMask: 0 },
                    &mut q,
                )?;
                let queries = q.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
                let readback = d3d::buffer(device, D3D12_HEAP_TYPE_READBACK, bytes, D3D12_RESOURCE_STATE_COPY_DEST)?;
                let mut mapped = std::ptr::null_mut();
                readback.Map(0, None, Some(&mut mapped))?;
                Ok(Heap { queries, _readback: readback, mapped: mapped.cast(), _charge: charge(Owner::GpuStaging, Domain::Ram, bytes) })
            }
        }

        /// The title reset the allocator, so the GPU has run its lists: their calls' times go into the sums.
        /// Each pair is cleared once read, so a call whose list was never submitted reads as unwritten
        /// instead of an earlier call's time. A list submitted more than once counts its last run.
        pub fn harvest(&mut self) {
            let calls = std::mem::take(&mut self.calls);
            let heaps = &self.heaps;
            super::add(calls.into_iter().enumerate().map(|(n, (call, shape))| {
                let (h, k) = (&heaps[n / PER_HEAP as usize], n % PER_HEAP as usize);
                // SAFETY: the call's two resolved timestamps in the mapped buffer, which the GPU is done with
                // at the reset; the CPU may write a readback heap's mapping.
                unsafe {
                    let at = h.mapped.add(k * 2).cast_mut();
                    let (b, e) = (at.read_volatile(), at.add(1).read_volatile());
                    at.write_volatile(0);
                    at.add(1).write_volatile(0);
                    (call, read(shape), b, e)
                }
            }));
        }
    }

    /// `shape` with an indirect dispatch's first command and count as title memory holds them now.
    fn read(shape: Shape) -> Shape {
        match shape {
            Shape::Indirect { args, max, count, .. } => {
                Shape::Indirect { args, max, count, held: words::<3>(args), counted: count.and_then(words::<1>).map(|[n]| n) }
            }
            other => other,
        }
    }

    fn words<const N: usize>(address: u64) -> Option<[u32; N]> {
        let mut out = [0u32; N];
        // SAFETY: copies N dwords of this process into `out`, which holds them; the call fails instead of faulting
        // where a page can't be read.
        unsafe { ReadProcessMemory(GetCurrentProcess(), address as *const c_void, out.as_mut_ptr().cast(), N * 4, None) }
            .is_ok()
            .then_some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(id: u64, dwords: u32) -> Program {
        Program { id, dwords }
    }

    #[test]
    fn the_line_names_the_programs_that_took_most_time() {
        let mut sums = BTreeMap::new();
        let slow = Call::new(Kind::Dispatch, [program(0x1000, 2816)]);
        let fast = Call::new(Kind::Draw, [program(0x2000, 40), program(0x3000, 60)]);
        let indirect = Call::new(Kind::Dispatch, [program(0x4000, 8)]);
        sums.insert(fast, Sum { calls: 40, ns: 4_000_000, longest_ns: 200_000, longest_shape: Shape::Draw });
        sums.insert(slow, Sum { calls: 2, ns: 500_000_000, longest_ns: 300_000_000, longest_shape: Shape::Groups([120, 68, 1]) });
        let shape = Shape::Indirect { args: 0x5000, max: 1, count: Some(0x6000), held: Some([9000, 1, 1]), counted: Some(1) };
        sums.insert(indirect, Sum { calls: 1, ns: 1_000_000, longest_ns: 1_000_000, longest_shape: shape });
        let l = line(sums).unwrap();
        assert_eq!(
            l,
            "43 calls timed, 505.0 ms on the GPU; most: dispatch 0000000000001000/2816 x2 500.0 ms (longest 300.0 ms, 120x68x1 groups); \
             draw 0000000000002000/40+0000000000003000/60 x40 4.0 ms (longest 0.2 ms); dispatch 0000000000004000/8 x1 1.0 ms (longest 1.0 ms, indirect at 0x5000 (max 1): 9000x1x1 groups, count 1 at 0x6000)"
        );
    }

    #[test]
    fn a_sum_keeps_the_groups_of_its_longest_call() {
        let mut s = Sum::default();
        s.take(1, 5, 5, Shape::Groups([1, 1, 1]));
        s.take(1, 9, 9, Shape::Groups([4, 2, 1]));
        s.take(1, 3, 3, Shape::Draw);
        assert_eq!(s, Sum { calls: 3, ns: 17, longest_ns: 9, longest_shape: Shape::Groups([4, 2, 1]) });
    }

    #[test]
    fn a_pair_never_written_is_not_counted() {
        add([(Call::new(Kind::Dispatch, [program(0x1000, 1)]), Shape::Groups([1, 1, 1]), 0, 0)]);
        assert_eq!(take_line(), None);
    }

    #[test]
    fn the_dropped_line_names_the_most_dropped_first() {
        let mut d = BTreeMap::new();
        d.insert((Call::new(Kind::Dispatch, [program(0x10, 8)]), "skipped".to_string()), 3);
        d.insert((Call::new(Kind::Draw, [program(0x20, 4), program(0x30, 6)]), "refused".to_string()), 7);
        assert_eq!(
            dropped_line(d).unwrap(),
            "10 calls not recorded; most: draw 0000000000000020/4+0000000000000030/6 x7 (refused); dispatch 0000000000000010/8 x3 (skipped)"
        );
        assert_eq!(dropped_line(BTreeMap::new()), None);
    }

    #[test]
    fn no_calls_no_line() {
        assert_eq!(line(BTreeMap::new()), None);
    }

    #[test]
    fn a_call_keeps_its_first_three_programs() {
        let p = |i| program(i, 1);
        assert_eq!(Call::new(Kind::Draw, [p(1), p(2), p(3), p(4)]).programs, [p(1), p(2), p(3)]);
        assert_eq!(Call::new(Kind::Mesh, [p(5)]).programs, [p(5), Program::default(), Program::default()]);
    }

    #[test]
    fn a_program_is_named_by_its_code() {
        assert_eq!(Program::of(&[]), Program { id: 0xcbf2_9ce4_8422_2325, dwords: 0 });
        assert_eq!(Program::of(&[0xBF81_0000]), Program::of(&[0xBF81_0000]));
        assert_ne!(Program::of(&[0xBF81_0000]).id, Program::of(&[0xBF81_0001]).id);
    }
}
