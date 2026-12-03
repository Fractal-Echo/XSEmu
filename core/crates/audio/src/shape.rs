//! SHAPE's context arrays: one array per kind (SRC, EQ/Comp, Filt/Vol, DMA, XMA, PCM), allocated
//! once from the APU heap's non-cached part, which the title and the Core's SHAPE units both read
//! and write, word by word, as the console's hardware does.

use std::sync::{Mutex, MutexGuard};

use crate::abi::{
    ACP_E_ALREADY_ALLOCATED, ACP_E_NOT_ALLOCATED, ACP_E_STILL_CONNECTED, ALLOC_NONCACHED, E_INVALIDARG, Kind, S_OK, ShapeContexts,
};
use crate::heap;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy)]
struct Array {
    ptr: *mut u8,
    count: u32,
}

// SAFETY: heap memory, shared with the title like the console's hardware shares it.
unsafe impl Send for Array {}

static ARRAYS: Mutex<Option<[Array; 6]>> = Mutex::new(None);

/// A context's words, while the arrays are allocated: its kind's array and its index.
#[derive(Clone, Copy, Debug)]
pub struct Context(*mut u32);

impl Context {
    pub fn get(self, word: usize) -> u32 {
        // SAFETY: inside the context; the title writes it at the same time, like the hardware's.
        unsafe { self.0.add(word).read_volatile() }
    }

    pub fn set(self, word: usize, value: u32) {
        // SAFETY: as above.
        unsafe { self.0.add(word).write_volatile(value) }
    }

    pub fn field(self, f: crate::abi::Field) -> u32 {
        (self.get(f.word) & f.mask()) >> f.shift
    }

    pub fn set_field(self, f: crate::abi::Field, value: u32) {
        let mask = f.mask();
        self.set(f.word, (self.get(f.word) & !mask) | ((value << f.shift) & mask));
    }
}

/// Context `index` of `kind`, if the arrays are allocated and it has one.
pub fn context(kind: Kind, index: u32) -> Option<Context> {
    let arrays = lock(&ARRAYS);
    let array = arrays.as_ref()?[kind as usize];
    (index < array.count).then(|| {
        // SAFETY: inside the array.
        Context(unsafe { array.ptr.add(index as usize * kind.context_bytes()) }.cast())
    })
}

/// How many contexts of `kind` the title allocated.
pub fn count(kind: Kind) -> u32 {
    lock(&ARRAYS).as_ref().map_or(0, |a| a[kind as usize].count)
}

/// `AcpHalAllocateShapeContexts(request)`: the counts in, the arrays and their APU addresses out.
pub(crate) extern "system" fn allocate(request: *mut ShapeContexts) -> i32 {
    if request.is_null() {
        return E_INVALIDARG;
    }
    let _scope = xsemu_telemetry::alloc::owner_scope(xsemu_telemetry::Owner::Audio);
    // SAFETY: the title's request, checked non-null.
    let counts = unsafe { (*request).counts };
    if Kind::ALL.iter().any(|&k| counts[k as usize] > k.max()) {
        return E_INVALIDARG;
    }
    let heap = match heap::heap() {
        Ok(heap) => heap,
        Err(e) => return e,
    };
    let mut arrays = lock(&ARRAYS);
    if arrays.is_some() {
        return ACP_E_ALREADY_ALLOCATED;
    }
    let mut made = [Array { ptr: std::ptr::null_mut(), count: 0 }; 6];
    let mut apu = [0u32; 6];
    for kind in Kind::ALL {
        let count = counts[kind as usize];
        if count == 0 {
            continue;
        }
        match heap.alloc(count * kind.context_bytes() as u32, 256, ALLOC_NONCACHED) {
            Ok((ptr, address)) => (made[kind as usize], apu[kind as usize]) = (Array { ptr, count }, address),
            Err(e) => {
                made.iter().filter(|a| !a.ptr.is_null()).for_each(|a| _ = heap.free(a.ptr));
                return e;
            }
        }
    }
    // SAFETY: as above.
    unsafe {
        (*request).arrays = made.map(|a| a.ptr);
        (*request).apu = apu;
    }
    *arrays = Some(made);
    S_OK
}

/// `AcpHalReleaseShapeContexts()`: not while a coprocessor connection is open.
pub(crate) extern "system" fn release() -> i32 {
    if crate::acp::connected() > 0 {
        return ACP_E_STILL_CONNECTED;
    }
    let Some(made) = lock(&ARRAYS).take() else {
        return ACP_E_NOT_ALLOCATED;
    };
    crate::voices::disable_all();
    if let Some(heap) = heap::existing() {
        made.iter().filter(|a| !a.ptr.is_null()).for_each(|a| _ = heap.free(a.ptr));
    }
    S_OK
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The context arrays are one per process: tests that need them share them, made once, and
    /// each test that writes an XMA context has its own, as the tests run at once: 0 and 1 (a frame
    /// split between two inputs), 2, 4 and 5 (the coprocessor's updates), 3 (the reference voice),
    /// 6 (a ring filled), 7 (this file), 8 (the end of a voice's input).
    pub(crate) fn arrays() -> ([usize; 6], [u32; 6]) {
        static MADE: Mutex<Option<([usize; 6], [u32; 6])>> = Mutex::new(None);
        *lock(&MADE).get_or_insert_with(|| {
            let mut request = ShapeContexts { counts: [4, 2, 4, 2, 12, 2], arrays: [std::ptr::null_mut(); 6], apu: [0; 6] };
            let mut too_many = request;
            too_many.counts[Kind::Xma as usize] = 513;
            assert_eq!(allocate(&mut too_many), E_INVALIDARG);
            assert_eq!(allocate(&mut request), S_OK);
            assert_eq!(allocate(&mut request.clone()), ACP_E_ALREADY_ALLOCATED);
            (request.arrays.map(|p| p as usize), request.apu)
        })
    }

    #[test]
    fn arrays_come_from_the_non_cached_heap_with_their_apu_addresses() {
        let (ptrs, apus) = arrays();
        let heap = heap::heap().unwrap();
        for kind in Kind::ALL {
            let (ptr, apu) = (ptrs[kind as usize] as *const u8, apus[kind as usize]);
            assert!(!ptr.is_null() && apu % 256 == 0, "{kind:?}");
            assert_eq!(heap.apu_of(ptr), apu);
        }
        assert_eq!(count(Kind::Xma), 12);
        let c = context(Kind::Xma, 7).unwrap();
        c.set_field(crate::abi::xma::SIZE_WRITE, 9);
        // SAFETY: context 7 of the XMA array, 64 bytes each.
        let word0 = unsafe { (ptrs[Kind::Xma as usize] as *const u8).add(7 * 64).cast::<u32>().read() };
        assert_eq!(word0 >> 22 & 31, 9);
        assert!(context(Kind::Xma, 12).is_none());
    }
}
