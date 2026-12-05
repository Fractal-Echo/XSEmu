//! GPU time per queue (docs/core/ARCHITECTURE.md, section 4): each host `ExecuteCommandLists` a
//! queue's submit thread makes is bracketed by two timestamps, written by small lists recorded
//! once per slot and resolved into a mapped readback buffer. A slot is read once the queue's fence
//! has passed it, on a later submit, so nothing waits on the GPU to measure it. A submit that
//! finds its slot still in flight goes untimed.

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;
use xsemu_telemetry::gpu::QueueBook;
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use super::allocator::Kind;
use crate::d3d;

const SLOTS: u32 = 32;

struct Slot {
    begin: ID3D12CommandList,
    end: ID3D12CommandList,
    /// The fence value that says this slot's timestamps are written; 0 while unused.
    value: u64,
}

pub struct Timer {
    slots: Vec<Slot>,
    next: usize,
    fence: ID3D12Fence,
    value: u64,
    readback: ID3D12Resource,
    mapped: *const u64,
    frequency: u64,
    book: QueueBook,
    _heap: ID3D12QueryHeap,
    _allocator: ID3D12CommandAllocator,
    /// The host queue, kept with the rest when its work never finishes.
    queue: ID3D12CommandQueue,
    _charge: Charge,
}

// SAFETY: D3D12 objects are free-threaded; the timer is used by its queue's submit thread only.
unsafe impl Send for Timer {}

/// Whether the host times work on copy queues: it says so and makes a heap of their timestamps
/// (vkd3d says so and refuses the heap).
pub fn copy_queue_timestamps(device: &ID3D12Device) -> bool {
    let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
    // SAFETY: a plain feature query into a struct of its size.
    let ok = unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS3, (&raw mut o).cast(), size_of_val(&o) as u32) }.is_ok();
    let mut heap: Option<ID3D12QueryHeap> = None;
    let desc = D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP, Count: 1, NodeMask: 0 };
    // SAFETY: a valid device and description.
    ok && o.CopyQueueTimestampQueriesSupported.as_bool() && unsafe { device.CreateQueryHeap(&desc, &mut heap) }.is_ok()
}

impl Timer {
    /// None where the host can't time this queue type (copy queues without timestamp support).
    pub fn new(device: &ID3D12Device, queue: &ID3D12CommandQueue, kind: Kind, name: &str) -> Option<Timer> {
        Self::make(device, queue, kind, name).inspect_err(|e| eprintln!("xsemu-core: d3d12_xs: no GPU time for {name}: {e}")).ok().flatten()
    }

    fn make(device: &ID3D12Device, queue: &ID3D12CommandQueue, kind: Kind, name: &str) -> windows::core::Result<Option<Timer>> {
        let heap_type = if kind == Kind::Dma {
            if !copy_queue_timestamps(device) {
                return Ok(None);
            }
            D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP
        } else {
            D3D12_QUERY_HEAP_TYPE_TIMESTAMP
        };
        // SAFETY (whole block): a valid device and queue; every list is recorded once and closed.
        unsafe {
            let frequency = queue.GetTimestampFrequency()?;
            if kind != Kind::Dma {
                super::call_times::set_frequency(frequency);
            }
            let mut heap: Option<ID3D12QueryHeap> = None;
            device.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: heap_type, Count: SLOTS * 2, NodeMask: 0 }, &mut heap)?;
            let heap = heap.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
            let bytes = u64::from(SLOTS) * 16;
            let readback = d3d::buffer(device, D3D12_HEAP_TYPE_READBACK, bytes, D3D12_RESOURCE_STATE_COPY_DEST)?;
            let mut mapped = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut mapped))?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(kind.host())?;
            let record = |f: &dyn Fn(&ID3D12GraphicsCommandList)| -> windows::core::Result<ID3D12CommandList> {
                let l: ID3D12GraphicsCommandList = device.CreateCommandList(0, kind.host(), &allocator, None)?;
                f(&l);
                l.Close()?;
                l.cast()
            };
            let mut slots = Vec::with_capacity(SLOTS as usize);
            for i in 0..SLOTS {
                let begin = record(&|l| l.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, i * 2))?;
                let end = record(&|l| {
                    l.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, i * 2 + 1);
                    l.ResolveQueryData(&heap, D3D12_QUERY_TYPE_TIMESTAMP, i * 2, 2, &readback, u64::from(i) * 16);
                })?;
                slots.push(Slot { begin, end, value: 0 });
            }
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            Ok(Some(Timer {
                slots,
                next: 0,
                fence,
                value: 0,
                readback,
                mapped: mapped.cast(),
                frequency,
                book: QueueBook::register(name),
                _heap: heap,
                _allocator: allocator,
                queue: queue.clone(),
                _charge: charge(Owner::GpuStaging, Domain::Ram, bytes),
            }))
        }
    }

    /// Reads every slot the GPU has finished into the queue's book. The submit thread calls it on
    /// each submit and every 100 ms while idle, so work is booked within about that of finishing.
    pub fn harvest(&mut self) {
        // SAFETY: a valid fence.
        let done = unsafe { self.fence.GetCompletedValue() };
        let mut ns = 0u64;
        for (i, s) in self.slots.iter_mut().enumerate() {
            if s.value != 0 && s.value <= done {
                s.value = 0;
                // SAFETY: the slot's two resolved timestamps, which the fence says are written.
                let (b, e) = unsafe { (self.mapped.add(i * 2).read_volatile(), self.mapped.add(i * 2 + 1).read_volatile()) };
                ns += (e.saturating_sub(b) as u128 * 1_000_000_000 / u128::from(self.frequency.max(1))) as u64;
            }
        }
        if ns > 0 {
            self.book.busy(ns);
        }
    }

    /// Submits `lists` on `queue`, timed when a slot is free.
    pub fn execute(&mut self, queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>]) {
        self.harvest();
        let slot = &mut self.slots[self.next];
        if slot.value != 0 {
            // SAFETY: closed host lists of this queue's type.
            unsafe { queue.ExecuteCommandLists(lists) };
            return;
        }
        let mut all = Vec::with_capacity(lists.len() + 2);
        all.push(Some(slot.begin.clone()));
        all.extend(lists.iter().cloned());
        all.push(Some(slot.end.clone()));
        self.value += 1;
        slot.value = self.value;
        self.next = (self.next + 1) % self.slots.len();
        // SAFETY: as above, with the slot's own lists around them; then a signal on our fence.
        unsafe {
            queue.ExecuteCommandLists(&all);
            let _ = queue.Signal(&self.fence, self.value);
        }
    }
}

/// How long a released queue's timer waits for its last timed submit before giving up on it.
const RETIRE: std::time::Duration = std::time::Duration::from_secs(2);

impl Drop for Timer {
    /// The timer's lists, query heap and readback buffer stay until the GPU has run the last
    /// submit that used them. A queue stalled for good (a wait on a fence nobody signals) keeps
    /// them, its fence and the host queue forever instead of blocking its release.
    fn drop(&mut self) {
        let start = std::time::Instant::now();
        // SAFETY: a valid fence.
        while unsafe { self.fence.GetCompletedValue() } < self.value {
            if start.elapsed() >= RETIRE {
                eprintln!("xsemu-core: d3d12_xs: a released queue's GPU work hasn't finished; its timer's objects are kept");
                for s in &self.slots {
                    std::mem::forget((s.begin.clone(), s.end.clone()));
                }
                std::mem::forget((
                    self.readback.clone(),
                    self._heap.clone(),
                    self._allocator.clone(),
                    self.queue.clone(),
                    self.fence.clone(),
                ));
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // SAFETY: unmapping the buffer this timer mapped.
        unsafe { self.readback.Unmap(0, None) };
    }
}
