//! `gpu.time_calls` (diagnostics, off by default): each draw and dispatch a list records is
//! bracketed by two GPU timestamps of its allocator's, resolved into a mapped readback buffer and
//! read when the title resets the allocator (when its fence says the GPU is done). The times are
//! summed by the programs the call ran, and `gpu.activity`'s thread logs the programs that took the
//! most GPU time every 10 seconds, so a queue's busy time can be named down to its programs. Plain
//! Rust but for the host's timestamps.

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

/// What a call ran: its kind and its programs' code addresses in the title's memory, in stage order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Call {
    pub kind: Kind,
    pub programs: [u64; 3],
}

impl Call {
    pub fn new(kind: Kind, programs: impl IntoIterator<Item = u64>) -> Call {
        let mut p = [0; 3];
        for (slot, a) in p.iter_mut().zip(programs) {
            *slot = a;
        }
        Call { kind, programs: p }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sum {
    pub calls: u64,
    pub ns: u64,
    pub longest_ns: u64,
}

/// Adds timed calls, as `(call, begin tick, end tick)`; a pair never written (both 0) is a call
/// whose list never ran, and isn't counted.
pub fn add(timed: impl IntoIterator<Item = (Call, u64, u64)>) {
    let _scope = owner_scope(Owner::GpuObjects);
    let freq = FREQUENCY.load(Ordering::Relaxed).max(1);
    let mut local: BTreeMap<Call, Sum> = BTreeMap::new();
    for (call, begin, end) in timed {
        if begin == 0 && end == 0 {
            continue;
        }
        let ns = (u128::from(end.saturating_sub(begin)) * 1_000_000_000 / u128::from(freq)) as u64;
        let s = local.entry(call).or_default();
        s.calls += 1;
        s.ns += ns;
        s.longest_ns = s.longest_ns.max(ns);
    }
    if local.is_empty() {
        return;
    }
    let mut sums = SUMS.lock().unwrap_or_else(|e| e.into_inner());
    for (call, s) in local {
        let t = sums.entry(call).or_default();
        t.calls += s.calls;
        t.ns += s.ns;
        t.longest_ns = t.longest_ns.max(s.longest_ns);
    }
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
    let named: Vec<String> = most
        .iter()
        .take(SHOWN)
        .map(|(c, s)| {
            let kind = match c.kind {
                Kind::Draw => "draw",
                Kind::Mesh => "mesh draw",
                Kind::Dispatch => "dispatch",
            };
            let programs: Vec<String> = c.programs.iter().filter(|a| **a != 0).map(|a| format!("{a:#x}")).collect();
            format!("{kind} {} x{} {:.1} ms (longest {:.1} ms)", programs.join("+"), s.calls, s.ns as f64 / 1e6, s.longest_ns as f64 / 1e6)
        })
        .collect();
    Some(format!("{calls} calls timed, {:.1} ms on the GPU; most: {}", ns as f64 / 1e6, named.join("; ")))
}

#[cfg(windows)]
pub use host::Timed;

#[cfg(windows)]
mod host {
    use windows::Win32::Graphics::Direct3D12::*;
    use xsemu_telemetry::{Charge, Domain, Owner, charge};

    use super::Call;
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
        calls: Vec<Call>,
        /// A heap the host refused: this allocator times no more.
        refused: bool,
    }

    // SAFETY: query heaps and buffers are free-threaded; the mapping is read under the allocator's lock.
    unsafe impl Send for Timed {}

    impl Timed {
        /// Records `issue` on `list` between two timestamps when timing is on.
        pub fn around<R>(&mut self, device: &ID3D12Device, list: &ID3D12GraphicsCommandList, call: Call, issue: impl FnOnce() -> R) -> R {
            if !super::on() || self.refused {
                return issue();
            }
            let n = self.calls.len() as u32;
            let (heap, k) = ((n / PER_HEAP) as usize, n % PER_HEAP);
            if heap == self.heaps.len() {
                match Self::heap(device) {
                    Ok(h) => self.heaps.push(h),
                    Err(e) => {
                        eprintln!("xsemu-core: gpu.time_calls: no timestamps for an allocator: {e}");
                        self.refused = true;
                        return issue();
                    }
                }
            }
            let h = &self.heaps[heap];
            // SAFETY: a recording host list; the heap and buffer live until the allocator's lists are done.
            unsafe { list.EndQuery(&h.queries, D3D12_QUERY_TYPE_TIMESTAMP, k * 2) };
            let r = issue();
            // SAFETY: as above.
            unsafe {
                list.EndQuery(&h.queries, D3D12_QUERY_TYPE_TIMESTAMP, k * 2 + 1);
                list.ResolveQueryData(&h.queries, D3D12_QUERY_TYPE_TIMESTAMP, k * 2, 2, &h._readback, u64::from(k) * 16);
            }
            self.calls.push(call);
            r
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
            super::add(calls.into_iter().enumerate().map(|(n, call)| {
                let (h, k) = (&heaps[n / PER_HEAP as usize], n % PER_HEAP as usize);
                // SAFETY: the call's two resolved timestamps in the mapped buffer, which the GPU is done with
                // at the reset; the CPU may write a readback heap's mapping.
                unsafe {
                    let at = h.mapped.add(k * 2).cast_mut();
                    let (b, e) = (at.read_volatile(), at.add(1).read_volatile());
                    at.write_volatile(0);
                    at.add(1).write_volatile(0);
                    (call, b, e)
                }
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_names_the_programs_that_took_most_time() {
        let mut sums = BTreeMap::new();
        let slow = Call::new(Kind::Dispatch, [0x1000]);
        let fast = Call::new(Kind::Draw, [0x2000, 0x3000]);
        sums.insert(fast, Sum { calls: 40, ns: 4_000_000, longest_ns: 200_000 });
        sums.insert(slow, Sum { calls: 2, ns: 500_000_000, longest_ns: 300_000_000 });
        let l = line(sums).unwrap();
        assert_eq!(
            l,
            "42 calls timed, 504.0 ms on the GPU; most: dispatch 0x1000 x2 500.0 ms (longest 300.0 ms); draw 0x2000+0x3000 x40 4.0 ms (longest 0.2 ms)"
        );
    }

    #[test]
    fn a_pair_never_written_is_not_counted() {
        add([(Call::new(Kind::Dispatch, [0x1000]), 0, 0)]);
        assert_eq!(take_line(), None);
    }

    #[test]
    fn no_calls_no_line() {
        assert_eq!(line(BTreeMap::new()), None);
    }

    #[test]
    fn a_call_keeps_its_first_three_programs() {
        assert_eq!(Call::new(Kind::Draw, [1, 2, 3, 4]).programs, [1, 2, 3]);
        assert_eq!(Call::new(Kind::Mesh, [5]).programs, [5, 0, 0]);
    }
}
