//! Host memory for small textures. A committed resource takes at least 64 KiB of the host's memory,
//! while a texture that is neither a render target nor a depth target, has one sample and whose
//! largest mip fits in 64 KiB may be placed at the host's small alignment, 4 KiB. A title places
//! thousands of such textures (a 16×4 texel texture is 512 bytes on the console), so each placed
//! one shares a host heap of [`HEAP`] bytes with others instead of taking 64 KiB of its own. A heap
//! is made when a texture finds no room and released with its last texture.

/// Bytes of one shared heap.
pub const HEAP: u64 = 1 << 20;
/// The host's small placement alignment, the unit heaps are shared in.
pub const UNIT: u64 = 4096;
const UNITS: usize = (HEAP / UNIT) as usize;

/// Which units of one heap are taken.
#[derive(Clone, Debug, Default)]
pub struct Units {
    taken: Vec<bool>,
    used: usize,
}

impl Units {
    pub fn new() -> Units {
        Units::with(UNITS)
    }

    /// A heap of `len` units, none taken.
    pub fn with(len: usize) -> Units {
        Units { taken: vec![false; len], used: 0 }
    }

    /// The first unit of `count` free ones in a row, now taken.
    pub fn take(&mut self, count: usize) -> Option<usize> {
        let len = self.taken.len();
        if count == 0 || count > len - self.used {
            return None;
        }
        let mut run = 0;
        for i in 0..len {
            run = if self.taken[i] { 0 } else { run + 1 };
            if run == count {
                let first = i + 1 - count;
                self.taken[first..=i].iter_mut().for_each(|t| *t = true);
                self.used += count;
                return Some(first);
            }
        }
        None
    }

    /// The first run of free units, at most `max` long, now taken: where it starts and how long it is.
    pub fn take_up_to(&mut self, max: usize) -> Option<(usize, usize)> {
        let start = self.taken.iter().position(|t| !t)?;
        let count = self.taken[start..].iter().take(max).take_while(|t| !**t).count();
        if count == 0 {
            return None;
        }
        self.taken[start..start + count].iter_mut().for_each(|t| *t = true);
        self.used += count;
        Some((start, count))
    }

    pub fn give(&mut self, first: usize, count: usize) {
        for t in &mut self.taken[first..first + count] {
            debug_assert!(*t, "a unit given back that wasn't taken");
            *t = false;
        }
        self.used -= count;
    }

    pub fn empty(&self) -> bool {
        self.used == 0
    }
}

/// The units `bytes` take.
pub fn units(bytes: u64) -> usize {
    bytes.div_ceil(UNIT) as usize
}

#[cfg(windows)]
pub use self::win::{Block, SmallHeaps};

#[cfg(windows)]
mod win {
    use std::sync::{Arc, Mutex, MutexGuard};

    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::{IUnknown, Interface};
    use xsemu_telemetry::alloc::owner_scope;
    use xsemu_telemetry::{Charge, Domain, Owner, charge};

    use super::{HEAP, UNIT, Units, units};

    struct Pool {
        heap: ID3D12Heap,
        units: Units,
        _vram: Charge,
    }

    /// A gone texture's room, kept while anything else still holds its host texture: a fill in flight holds it
    /// until the GPU is past the copy into it, and its units can't be another texture's until then.
    struct Draining {
        host: ID3D12Resource,
        pool: usize,
        first: usize,
        count: usize,
    }

    // SAFETY: D3D12 resources are free-threaded.
    unsafe impl Send for Draining {}

    #[derive(Default)]
    struct State {
        pools: Vec<Option<Pool>>,
        draining: Vec<Draining>,
    }

    impl State {
        /// Gives back the room of every draining texture nothing else holds now, and lets a heap go with its last.
        fn sweep(&mut self) {
            let mut i = 0;
            while i < self.draining.len() {
                if held_elsewhere(&self.draining[i].host) {
                    i += 1;
                    continue;
                }
                let d = self.draining.swap_remove(i);
                let Some(Some(pool)) = self.pools.get_mut(d.pool) else { continue };
                pool.units.give(d.first, d.count);
                if pool.units.empty() {
                    self.pools[d.pool] = None;
                }
            }
        }
    }

    /// Whether anything but the caller's own reference holds `host`.
    fn held_elsewhere(host: &ID3D12Resource) -> bool {
        let unknown: &IUnknown = host.into();
        // SAFETY: a balanced AddRef and Release on a live object; Release returns the references left.
        let left = unsafe {
            (unknown.vtable().AddRef)(unknown.as_raw());
            (unknown.vtable().Release)(unknown.as_raw())
        };
        left > 1
    }

    /// The shared heaps of one device.
    #[derive(Default)]
    pub struct SmallHeaps {
        state: Arc<Mutex<State>>,
    }

    /// One texture's room in a shared heap, given back once its host texture is gone.
    pub struct Block {
        state: Arc<Mutex<State>>,
        host: Option<ID3D12Resource>,
        pool: usize,
        first: usize,
        count: usize,
    }

    // SAFETY: D3D12 resources are free-threaded.
    unsafe impl Send for Block {}
    // SAFETY: as above.
    unsafe impl Sync for Block {}

    fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
        state.lock().unwrap_or_else(|e| e.into_inner())
    }

    impl Drop for Block {
        fn drop(&mut self) {
            let Some(host) = self.host.take() else { return };
            let mut state = lock(&self.state);
            state.draining.push(Draining { host, pool: self.pool, first: self.first, count: self.count });
            state.sweep();
        }
    }

    /// Whether `desc` may be placed at the small alignment: the host's own answer for it.
    pub fn small_size(device: &ID3D12Device, desc: &D3D12_RESOURCE_DESC) -> Option<u64> {
        let blocked = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
        if desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER || desc.SampleDesc.Count > 1 || desc.Flags.0 & blocked.0 != 0 {
            return None;
        }
        let small = D3D12_RESOURCE_DESC { Alignment: UNIT, ..*desc };
        // SAFETY: a valid device and description.
        let info = unsafe { device.GetResourceAllocationInfo(0, &[small]) };
        (info.Alignment == UNIT && info.SizeInBytes != u64::MAX && info.SizeInBytes <= HEAP).then_some(info.SizeInBytes)
    }

    impl SmallHeaps {
        /// Gives back the room of gone textures nothing else holds any more (a fill finished since); each submit's
        /// descriptor sync calls it.
        pub fn sweep(&self) {
            lock(&self.state).sweep();
        }

        /// How many shared heaps there are now.
        pub fn heaps(&self) -> usize {
            let mut state = lock(&self.state);
            state.sweep();
            state.pools.iter().filter(|p| p.is_some()).count()
        }

        /// A host texture for `desc`, placed at the small alignment in a shared heap, with its room;
        /// `None` when `desc` can't be placed so, or the host refused.
        pub fn place(
            &self,
            device: &ID3D12Device,
            desc: &D3D12_RESOURCE_DESC,
            state: D3D12_RESOURCE_STATES,
        ) -> Option<windows::core::Result<(ID3D12Resource, Block)>> {
            let size = small_size(device, desc)?;
            let small = D3D12_RESOURCE_DESC { Alignment: UNIT, ..*desc };
            let count = units(size);
            let (pool, first) = match self.room(device, count) {
                Ok(at) => at,
                Err(e) => return Some(Err(e)),
            };
            let mut block = Block { state: self.state.clone(), host: None, pool, first, count };
            let heap = lock(&self.state).pools[pool].as_ref().map(|p| p.heap.clone()).expect("the pool just given room");
            let mut r: Option<ID3D12Resource> = None;
            // SAFETY: a valid heap with room for the texture at this offset, aligned as asked.
            let made = unsafe { device.CreatePlacedResource(&heap, first as u64 * UNIT, &small, state, None, &mut r) };
            let host = match made.and_then(|()| r.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))) {
                Ok(host) => host,
                Err(e) => {
                    let mut held = lock(&self.state);
                    if let Some(Some(p)) = held.pools.get_mut(pool) {
                        p.units.give(first, count);
                        if p.units.empty() {
                            held.pools[pool] = None;
                        }
                    }
                    return Some(Err(e));
                }
            };
            block.host = Some(host.clone());
            Some(Ok((host, block)))
        }

        /// A pool and the first of `count` units taken there, in a new heap when none has room.
        fn room(&self, device: &ID3D12Device, count: usize) -> windows::core::Result<(usize, usize)> {
            let mut state = lock(&self.state);
            state.sweep();
            let pools = &mut state.pools;
            for (i, pool) in pools.iter_mut().enumerate() {
                if let Some(first) = pool.as_mut().and_then(|p| p.units.take(count)) {
                    return Ok((i, first));
                }
            }
            let _scope = owner_scope(Owner::GpuTextures);
            let desc = D3D12_HEAP_DESC {
                SizeInBytes: HEAP,
                Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                Alignment: 0,
                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
            };
            let mut heap: Option<ID3D12Heap> = None;
            let drv0 = crate::xs::resource::diag_drv_before();
            // SAFETY: a valid device and heap description.
            unsafe { device.CreateHeap(&desc, &mut heap)? };
            crate::xs::resource::diag_drv_after(2, drv0, HEAP);
            let heap = heap.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
            let mut units = Units::new();
            let first = units.take(count).expect("a fresh heap holds any small texture");
            let pool = Pool { heap, units, _vram: charge(Owner::GpuTextures, Domain::Vram, HEAP) };
            let i = match pools.iter().position(Option::is_none) {
                Some(i) => {
                    pools[i] = Some(pool);
                    i
                }
                None => {
                    pools.push(Some(pool));
                    pools.len() - 1
                }
            };
            Ok((i, first))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_are_taken_first_fit_and_given_back() {
        let mut u = Units::new();
        assert_eq!(u.take(1), Some(0));
        assert_eq!(u.take(16), Some(1));
        assert_eq!(u.take(2), Some(17));
        u.give(1, 16);
        assert_eq!(u.take(4), Some(1), "the gap left by the 16 is used first");
        assert_eq!(u.take(13), Some(19), "a run that doesn't fit the gap goes past it");
        u.give(0, 1);
        u.give(1, 4);
        u.give(17, 2);
        u.give(19, 13);
        assert!(u.empty());
    }

    #[test]
    fn a_heap_holds_its_units_and_no_more() {
        let mut u = Units::new();
        assert_eq!(u.take(UNITS), Some(0));
        assert_eq!(u.take(1), None);
        u.give(0, UNITS);
        assert_eq!(u.take(UNITS + 1), None);
        assert_eq!(u.take(0), None);
    }

    #[test]
    fn the_first_free_run_is_taken_up_to_a_length() {
        let mut u = Units::with(8);
        assert_eq!(u.take(3), Some(0));
        assert_eq!(u.take(2), Some(3));
        u.give(0, 2);
        assert_eq!(u.take_up_to(5), Some((0, 2)), "the gap, as long as it runs");
        assert_eq!(u.take_up_to(2), Some((5, 2)), "then a run cut to the length asked");
        assert_eq!(u.take_up_to(9), Some((7, 1)));
        assert_eq!(u.take_up_to(1), None);
    }

    #[test]
    fn sizes_round_up_to_whole_units() {
        assert_eq!(units(1), 1);
        assert_eq!(units(UNIT), 1);
        assert_eq!(units(UNIT + 1), 2);
        assert_eq!(units(64 << 10), 16);
    }
}
