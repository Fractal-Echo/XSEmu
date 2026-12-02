//! The console's DirectStorage objects as the title holds them: a table of `extern "system"`
//! functions, a reference count and the Core's state behind an `Arc`, so reads in flight keep what
//! they need after the title releases its object. A pointer the title passes back is checked
//! against the table before it is trusted.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::abi::{E_NOINTERFACE, E_POINTER, Guid, IUNKNOWN, Interface, S_OK};

pub type Out = *mut *mut c_void;

/// A table of slots, each an `extern "system"` function.
#[repr(transparent)]
pub struct Table<const N: usize>(pub [*const (); N]);

// SAFETY: the table only holds function addresses, never written after it is built.
unsafe impl<const N: usize> Sync for Table<N> {}

#[repr(C)]
pub struct Object<T: 'static, const N: usize> {
    table: &'static Table<N>,
    refs: AtomicU32,
    iface: &'static Interface,
    pub state: Arc<T>,
}

impl<T: 'static, const N: usize> Object<T, N> {
    /// A new object with one reference, for the title.
    pub fn make(table: &'static Table<N>, iface: &'static Interface, state: Arc<T>) -> *mut Self {
        let _scope = owner_scope(Owner::Storage);
        Box::into_raw(Box::new(Object { table, refs: AtomicU32::new(1), iface, state }))
    }

    /// The object behind `raw`, when it is one with this table.
    ///
    /// # Safety
    /// `raw` is null or points to at least a pointer's worth of readable memory.
    pub unsafe fn from_title<'a>(raw: *const c_void, table: &'static Table<N>) -> Option<&'a Self> {
        if raw.is_null() {
            return None;
        }
        // SAFETY: as the caller promises; a matching table means the object is ours.
        unsafe { std::ptr::eq(*(raw as *const *const Table<N>), table).then(|| &*(raw as *const Self)) }
    }

    /// The object `this` points at.
    ///
    /// # Safety
    /// `this` is an object from [`Object::make`] with a reference held.
    pub unsafe fn this<'a>(this: *const Self) -> &'a Self {
        // SAFETY: as the caller promises.
        unsafe { &*this }
    }

    /// Hands `object` to the title through `out` as `iid`, or releases it.
    ///
    /// # Safety
    /// `object` is a new object; `iid` and `out` are the title's.
    pub unsafe fn hand_out(object: *mut Self, iid: *const Guid, out: Out) -> i32 {
        // SAFETY: the caller's object, interface ID and out pointer.
        unsafe {
            let hr = query_interface(object, iid, out);
            release(object);
            hr
        }
    }
}

pub unsafe extern "system" fn query_interface<T, const N: usize>(this: *mut Object<T, N>, iid: *const Guid, out: Out) -> i32 {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: one of our objects, the caller's interface ID and out pointer.
    unsafe {
        let o = Object::this(this);
        if *iid == IUNKNOWN || o.iface.is_or_extends(&*iid) {
            o.refs.fetch_add(1, Ordering::Relaxed);
            *out = this as *mut c_void;
            return S_OK;
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

pub unsafe extern "system" fn add_ref<T, const N: usize>(this: *mut Object<T, N>) -> u32 {
    // SAFETY: one of our objects.
    unsafe { Object::this(this) }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

pub unsafe extern "system" fn release<T, const N: usize>(this: *mut Object<T, N>) -> u32 {
    // SAFETY: one of our objects; the last reference frees it.
    let left = unsafe { Object::this(this) }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: made by `Object::make`; nobody holds it now.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

/// The three `IUnknown` slots for objects of this type.
#[macro_export]
macro_rules! unknown_slots {
    ($t:ty, $n:expr) => {
        [
            $crate::com::query_interface::<$t, { $n }> as *const (),
            $crate::com::add_ref::<$t, { $n }> as *const (),
            $crate::com::release::<$t, { $n }> as *const (),
        ]
    };
}

/// A Windows error code as an `HRESULT`.
pub fn from_win32(code: u32) -> i32 {
    if code == 0 { S_OK } else { (0x8007_0000 | (code & 0xFFFF)) as i32 }
}
