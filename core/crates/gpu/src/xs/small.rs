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
        Units { taken: vec![false; UNITS], used: 0 }
    }

    /// The first unit of `count` free ones in a row, now taken.
    pub fn take(&mut self, count: usize) -> Option<usize> {
        if count == 0 || count > UNITS - self.used {
            return None;
        }
        let mut run = 0;
        for i in 0..UNITS {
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
    use xsemu_telemetry::alloc::owner_scope;
    use xsemu_telemetry::{Charge, Domain, Owner, charge};

    use super::{HEAP, UNIT, Units, units};

    struct Pool {
        heap: ID3D12Heap,
        units: Units,
        _vram: Charge,
    }

    /// The shared heaps of one device.
    #[derive(Default)]
    pub struct SmallHeaps {
        pools: Arc<Mutex<Vec<Option<Pool>>>>,
    }

    /// One texture's room in a shared heap, given back when it goes.
    pub struct Block {
        pools: Arc<Mutex<Vec<Option<Pool>>>>,
        pool: usize,
        first: usize,
        count: usize,
    }

    fn lock(pools: &Mutex<Vec<Option<Pool>>>) -> MutexGuard<'_, Vec<Option<Pool>>> {
        pools.lock().unwrap_or_else(|e| e.into_inner())
    }

    impl Drop for Block {
        fn drop(&mut self) {
            let mut pools = lock(&self.pools);
            let Some(Some(pool)) = pools.get_mut(self.pool) else { return };
            pool.units.give(self.first, self.count);
            if pool.units.empty() {
                pools[self.pool] = None;
            }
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
        /// How many shared heaps there are now.
        pub fn heaps(&self) -> usize {
            lock(&self.pools).iter().filter(|p| p.is_some()).count()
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
            let block = Block { pools: self.pools.clone(), pool, first, count };
            let heap = lock(&self.pools)[pool].as_ref().map(|p| p.heap.clone()).expect("the pool just given room");
            let mut r: Option<ID3D12Resource> = None;
            // SAFETY: a valid heap with room for the texture at this offset, aligned as asked.
            let made = unsafe { device.CreatePlacedResource(&heap, first as u64 * UNIT, &small, state, None, &mut r) };
            Some(made.and_then(|()| r.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))).map(|r| (r, block)))
        }

        /// A pool and the first of `count` units taken there, in a new heap when none has room.
        fn room(&self, device: &ID3D12Device, count: usize) -> windows::core::Result<(usize, usize)> {
            let mut pools = lock(&self.pools);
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
            // SAFETY: a valid device and heap description.
            unsafe { device.CreateHeap(&desc, &mut heap)? };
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
    fn sizes_round_up_to_whole_units() {
        assert_eq!(units(1), 1);
        assert_eq!(units(UNIT), 1);
        assert_eq!(units(UNIT + 1), 2);
        assert_eq!(units(64 << 10), 16);
    }
}
