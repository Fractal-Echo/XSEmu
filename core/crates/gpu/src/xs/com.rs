//! The console's API objects. The console's d3d12 isn't COM, though it calls the same way for
//! everything but struct returns: an object starts with a pointer to a flat table of functions in
//! the console's slot order ([`super::abi`]), then a u32 of flags and a u32 reference count, then
//! the fields the title's inlined code reads (the list's put buffer, the device's null CBV address).
//! [`Com`] is that layout: the header, the class's own state (`repr(C)`, its console-visible fields
//! first), then what every object keeps for itself (private data).
//!
//! Every slot a class doesn't implement is a named trap: calling it stops the process with the
//! interface, the method and the slot, through a panic the crash handler reports. Nothing answers
//! with a silent zero. IUnknown, ID3D12Object (private data, names) and ID3D12DeviceChild's
//! `GetDevice` are the same for every class and live here; a class implements the rest by method
//! name ([`Class::methods`]), so no slot number is written outside the layout tables. The table
//! entry before slot 0 points to the class's [`ClassInfo`], which is how the shared methods and the
//! traps find what they need without knowing the class.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use super::abi::{Edition, Guid, IID_IUNKNOWN, Iface};

pub type Hresult = i32;

pub const S_OK: Hresult = 0;
pub const S_FALSE: Hresult = 1;
pub const E_NOTIMPL: Hresult = 0x8000_4001_u32 as i32;
pub const E_NOINTERFACE: Hresult = 0x8000_4002_u32 as i32;
pub const E_POINTER: Hresult = 0x8000_4003_u32 as i32;
pub const E_FAIL: Hresult = 0x8000_4005_u32 as i32;
pub const E_INVALIDARG: Hresult = 0x8007_0057_u32 as i32;
pub const E_OUTOFMEMORY: Hresult = 0x8007_000e_u32 as i32;
pub const DXGI_ERROR_NOT_FOUND: Hresult = 0x887a_0002_u32 as i32;
pub const DXGI_ERROR_MORE_DATA: Hresult = 0x887a_0003_u32 as i32;
pub const DXGI_ERROR_UNSUPPORTED: Hresult = 0x887a_0004_u32 as i32;

/// The private-data key D3D12 stores an object's debug name under (`SetName`).
pub const DEBUG_OBJECT_NAME_W: Guid = Guid::new(0x4cca5fd8, 0x921f, 0x42c8, [0x85, 0x13, 0x6c, 0x9c, 0x6a, 0x6c, 0x3b, 0x9d]);

/// The most slots any console interface has, with room to spare; [`super::abi`]'s tests hold every
/// layout under it.
pub const MAX_SLOTS: usize = 200;

enum Private {
    Bytes(Vec<u8>),
    Unknown(Unknown),
}

/// Object flags bit 0: the object holds private data.
const FLAG_PRIVATE_DATA: u32 = 1;

/// A console object: the 16-byte header every class shares, the class's own state at +0x10, then
/// what every object keeps for the shared methods.
#[repr(C)]
pub struct Com<T> {
    vtbl: *const usize,
    flags: AtomicU32,
    refs: AtomicU32,
    pub inner: T,
    private: Mutex<Vec<(Guid, Private)>>,
}

/// What the shared methods and traps know about an object's class, found through its table.
pub struct ClassInfo {
    pub iface: Iface,
    pub edition: Edition,
    class: std::any::TypeId,
    named: fn(*mut c_void, &[u16]),
    parent: fn(*mut c_void) -> Option<Unknown>,
    other: fn(*mut c_void, &Guid) -> Option<Unknown>,
    private_offset: usize,
}

// SAFETY: the header is an immutable vtable pointer, an atomic and a mutex; `T: Class` is Send + Sync.
unsafe impl<T: Class> Send for Com<T> {}
// SAFETY: as above.
unsafe impl<T: Class> Sync for Com<T> {}

/// A console interface's implementation.
pub trait Class: Sized + Send + Sync + 'static {
    const IFACE: Iface;

    /// The methods this class implements beyond IUnknown, ID3D12Object and `GetDevice`, by the name
    /// the layout gives them, with the function to put in that slot.
    fn methods() -> Vec<(&'static str, usize)>;

    /// The table generation this object is laid out in: its device's.
    fn edition(&self) -> Edition {
        Edition::Marked
    }

    /// The object `GetDevice` answers from; `None` for the device itself and objects with no parent.
    fn parent(&self) -> Option<Unknown> {
        None
    }

    /// Another object that answers `iid` for this one (`QueryInterface` beyond the layout's IIDs),
    /// such as the device's DXGI view. Answering `IUnknown` makes that object this one's identity.
    fn other(_me: &ComPtr<Self>, _iid: &Guid) -> Option<Unknown> {
        None
    }

    /// The title named the object (`SetName`); the host object can take the name for PIX.
    fn named(&self, _name: &[u16]) {}
}

/// An owned reference to one of our objects: clone adds a reference, drop releases one.
pub struct ComPtr<T: Class>(NonNull<Com<T>>);

// SAFETY: the object is reference counted with atomics and `T: Send + Sync`.
unsafe impl<T: Class> Send for ComPtr<T> {}
// SAFETY: as above.
unsafe impl<T: Class> Sync for ComPtr<T> {}

impl<T: Class> ComPtr<T> {
    pub fn new(inner: T) -> ComPtr<T> {
        let _scope = owner_scope(Owner::GpuObjects);
        let com = Box::new(Com {
            vtbl: vtable::<T>(inner.edition()),
            flags: AtomicU32::new(0),
            refs: AtomicU32::new(1),
            inner,
            private: Mutex::new(Vec::new()),
        });
        ComPtr(NonNull::from(Box::leak(com)))
    }

    /// The title's pointer, carrying this reference.
    pub fn into_raw(self) -> *mut c_void {
        let p = self.0.as_ptr().cast();
        std::mem::forget(self);
        p
    }

    pub fn as_raw(&self) -> *mut c_void {
        self.0.as_ptr().cast()
    }

    /// A new reference to the object behind a title's pointer, after checking it is one of ours of
    /// this class.
    ///
    /// # Safety
    /// `raw` is null or points to a live COM object.
    pub unsafe fn from_title(raw: *mut c_void) -> Option<ComPtr<T>> {
        // SAFETY: the caller's contract.
        let com = unsafe { downcast::<T>(raw) }?;
        com.refs.fetch_add(1, Ordering::Relaxed);
        Some(ComPtr(NonNull::from(com)))
    }

    /// `QueryInterface` on the object, as the title would call it.
    ///
    /// # Safety
    /// `iid` is null or a GUID; `out` is null or writable.
    pub unsafe fn query(&self, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
        // SAFETY: we hold a reference, so the object is ours and live.
        unsafe { query_interface(self.as_raw(), iid, out) }
    }

    /// A new reference to `raw` if the object still has one: for registries that hold plain
    /// pointers and must not revive an object whose last reference is being released.
    ///
    /// # Safety
    /// `raw` points to an object of class `T` whose memory is still valid (its drop hasn't
    /// finished), which a registry entry removed in the drop guarantees.
    pub unsafe fn upgrade(raw: *mut Com<T>) -> Option<ComPtr<T>> {
        // SAFETY: the caller's contract.
        let refs = unsafe { &(*raw).refs };
        let mut n = refs.load(Ordering::Acquire);
        loop {
            if n == 0 {
                return None;
            }
            match refs.compare_exchange_weak(n, n + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return NonNull::new(raw).map(ComPtr),
                Err(now) => n = now,
            }
        }
    }

    pub fn refs(&self) -> u32 {
        self.refs.load(Ordering::Acquire)
    }
}

impl<T: Class> Clone for ComPtr<T> {
    fn clone(&self) -> Self {
        self.refs.fetch_add(1, Ordering::Relaxed);
        ComPtr(self.0)
    }
}

impl<T: Class> Drop for ComPtr<T> {
    fn drop(&mut self) {
        // SAFETY: we hold a reference.
        unsafe { release::<T>(self.0.as_ptr().cast()) };
    }
}

impl<T: Class> std::ops::Deref for ComPtr<T> {
    type Target = Com<T>;
    fn deref(&self) -> &Com<T> {
        // SAFETY: we hold a reference, so the object is alive.
        unsafe { self.0.as_ref() }
    }
}

/// Hands a new object to the title as `iid`: D3D12's creation convention, where a null `out` asks
/// only whether the object could be made (`S_FALSE`).
///
/// # Safety
/// `iid` is null or a GUID; `out` is null or writable.
pub unsafe fn hand_out<T: Class>(object: T, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    if out.is_null() {
        return S_FALSE;
    }
    // SAFETY: the caller's contract.
    unsafe { ComPtr::new(object).query(iid, out) }
}

/// Our object of class `T` behind a title's pointer, or `None` when the pointer is null or names
/// another class or someone else's object.
///
/// # Safety
/// `raw` is null or points to a live COM object, which stays alive while the result is used.
pub unsafe fn downcast<'a, T: Class>(raw: *mut c_void) -> Option<&'a Com<T>> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: a COM object's first field is its vtable pointer.
    let vtbl = unsafe { *raw.cast::<*const usize>() };
    let ours = |e: Edition| VTABLES[e as usize][T::IFACE as usize].get().is_some_and(|t| t.as_ptr().wrapping_add(1) == vtbl);
    // SAFETY: the vtable is ours for `T`, so the object is a `Com<T>`.
    Edition::ALL.into_iter().any(ours).then(|| unsafe { &*raw.cast::<Com<T>>() })
}

/// The interface of one of our objects.
///
/// # Safety
/// `raw` points to a live object of ours.
pub unsafe fn iface_of(raw: *mut c_void) -> Iface {
    // SAFETY: the caller's contract.
    unsafe { info(raw) }.iface
}

/// The table generation one of our objects is laid out in.
///
/// # Safety
/// As [`iface_of`].
pub unsafe fn edition_of(raw: *mut c_void) -> Edition {
    // SAFETY: the caller's contract.
    unsafe { info(raw) }.edition
}

/// A reference to any COM object, ours or not, through its IUnknown slots.
pub struct Unknown(NonNull<c_void>);

// SAFETY: the D3D12 objects titles hand us are free-threaded, and ours are too.
unsafe impl Send for Unknown {}
// SAFETY: as above.
unsafe impl Sync for Unknown {}

type QueryFn = unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> Hresult;
type RefFn = unsafe extern "system" fn(*mut c_void) -> u32;

impl Unknown {
    /// Takes a new reference to `raw`.
    ///
    /// # Safety
    /// `raw` is null or points to a live COM object.
    pub unsafe fn add_ref(raw: *mut c_void) -> Option<Unknown> {
        let p = NonNull::new(raw)?;
        // SAFETY: slot 1 of a live object is AddRef.
        unsafe { slot::<RefFn>(raw, 1)(raw) };
        Some(Unknown(p))
    }

    /// Takes over the reference `raw` carries.
    ///
    /// # Safety
    /// `raw` is null or points to a live COM object whose reference the caller gives up.
    pub unsafe fn from_raw(raw: *mut c_void) -> Option<Unknown> {
        NonNull::new(raw).map(Unknown)
    }

    /// The reference this holds, handed to the caller.
    pub fn into_raw(self) -> *mut c_void {
        let raw = self.0.as_ptr();
        std::mem::forget(self);
        raw
    }

    pub fn as_raw(&self) -> *mut c_void {
        self.0.as_ptr()
    }

    /// # Safety
    /// `iid` is null or a GUID; `out` is null or writable.
    pub unsafe fn query(&self, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
        // SAFETY: slot 0 of a live object is QueryInterface; the caller's contract.
        unsafe { slot::<QueryFn>(self.as_raw(), 0)(self.as_raw(), iid, out) }
    }
}

impl<T: Class> From<ComPtr<T>> for Unknown {
    fn from(p: ComPtr<T>) -> Unknown {
        Unknown(NonNull::new(p.into_raw()).expect("a ComPtr is never null"))
    }
}

impl Clone for Unknown {
    fn clone(&self) -> Self {
        // SAFETY: we hold a reference, so the object is live.
        unsafe { Unknown::add_ref(self.as_raw()) }.expect("not null")
    }
}

impl Drop for Unknown {
    fn drop(&mut self) {
        // SAFETY: slot 2 of a live object is Release; we give back the reference we hold.
        unsafe { slot::<RefFn>(self.as_raw(), 2)(self.as_raw()) };
    }
}

/// The function in `index` of the vtable of the object at `raw`.
///
/// # Safety
/// `raw` points to a live COM object whose vtable has that slot, of type `F`.
unsafe fn slot<F: Copy>(raw: *mut c_void, index: usize) -> F {
    // SAFETY: the caller's contract; a function pointer is a usize.
    unsafe {
        let vtbl = *raw.cast::<*const usize>();
        std::mem::transmute_copy(&*vtbl.add(index))
    }
}

/// Each interface's table in each edition, with the class's [`ClassInfo`] in the entry before
/// slot 0. One class per interface.
static VTABLES: [[OnceLock<Box<[usize]>>; Iface::COUNT + 1]; 2] = [const { [const { OnceLock::new() }; Iface::COUNT + 1] }; 2];

fn vtable<T: Class>(edition: Edition) -> *const usize {
    let table = VTABLES[edition as usize][T::IFACE as usize].get_or_init(|| {
        let layout = T::IFACE.layout();
        let methods = layout.methods_in(edition);
        let slot = |name: &str| methods.iter().position(|m| *m == name);
        let info: &'static ClassInfo = Box::leak(Box::new(ClassInfo {
            iface: T::IFACE,
            edition,
            class: std::any::TypeId::of::<T>(),
            named: named_hook::<T>,
            parent: parent_hook::<T>,
            other: other_hook::<T>,
            private_offset: std::mem::offset_of!(Com<T>, private),
        }));
        let release = title_release::<T> as *const () as usize;
        let traps = methods.iter().enumerate().map(|(i, m)| if returns_struct(layout.name, m) { trap_ret_at(i) } else { trap_at(i) });
        let mut v: Vec<usize> = std::iter::once(info as *const ClassInfo as usize).chain(traps).collect();
        let slots = &mut v[1..];
        let common: [(&str, usize); 8] = [
            ("QueryInterface", query_interface as *const () as usize),
            ("AddRef", title_add_ref::<T> as *const () as usize),
            ("Release", release),
            ("GetPrivateData", get_private_data as *const () as usize),
            ("SetPrivateData", set_private_data as *const () as usize),
            ("SetPrivateDataInterface", set_private_data_interface as *const () as usize),
            ("SetName", set_name as *const () as usize),
            ("GetDevice", get_device as *const () as usize),
        ];
        for (name, f) in common {
            if let Some(i) = slot(name) {
                slots[i] = f;
            }
        }
        for (name, f) in T::methods() {
            match slot(name) {
                Some(i) => slots[i] = f,
                None if edition == Edition::Unmarked && super::abi::MARKERS.contains(&name) => {}
                None => panic!("{} has no method {name}", layout.name),
            }
        }
        v.into_boxed_slice()
    });
    // SAFETY: entry 0 is the info written above.
    let info = unsafe { &*(table[0] as *const ClassInfo) };
    assert!(info.class == std::any::TypeId::of::<T>(), "two classes for {}", T::IFACE.layout().name);
    table.as_ptr().wrapping_add(1)
}

/// What class `T`'s table answers in the marked edition: each slot's method and whether a method
/// of the Core's sits there; every other slot holds its named trap.
pub fn coverage<T: Class>() -> Vec<(&'static str, bool)> {
    let table = vtable::<T>(Edition::Marked);
    let methods = T::IFACE.layout().methods_in(Edition::Marked);
    let built = |i: usize| {
        // SAFETY: the table has an entry for each of the layout's methods.
        let f = unsafe { *table.add(i) };
        f != trap_at(i) && f != trap_ret_at(i)
    };
    methods.iter().enumerate().map(|(i, m)| (*m, built(i))).collect()
}

/// The 16 bytes every `Com<T>` starts with.
#[repr(C)]
struct Header {
    vtbl: *const usize,
    flags: AtomicU32,
    refs: AtomicU32,
}

/// # Safety
/// `this` is a live object made by [`ComPtr::new`].
unsafe fn header<'a>(this: *mut c_void) -> &'a Header {
    // SAFETY: `Com` is repr(C) and starts with these three fields.
    unsafe { &*this.cast::<Header>() }
}

/// # Safety
/// As [`header`].
unsafe fn info(this: *mut c_void) -> &'static ClassInfo {
    // SAFETY: our tables hold the class's info in the entry before slot 0.
    unsafe { &*(*header(this).vtbl.sub(1) as *const ClassInfo) }
}

/// # Safety
/// As [`header`].
unsafe fn private<'a>(this: *mut c_void) -> &'a Mutex<Vec<(Guid, Private)>> {
    // SAFETY: the offset is the class's own, from `offset_of!`.
    unsafe { &*this.cast::<u8>().add(info(this).private_offset).cast() }
}

unsafe extern "system" fn query_interface(this: *mut c_void, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if out.is_null() {
            return E_POINTER;
        }
        // SAFETY: the title's out pointer, checked above.
        unsafe { *out = std::ptr::null_mut() };
        if iid.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` is ours (it came through our table) and `iid` is the title's GUID.
        let (iface, iid) = unsafe { (info(this).iface, &*iid) };
        let mine = iface.layout().iids.contains(iid);
        if let Some(other) = (!mine)
            .then(|| {
                // SAFETY: as above.
                (unsafe { info(this) }.other)(this, iid)
            })
            .flatten()
        {
            // SAFETY: as above.
            unsafe { *out = other.into_raw() };
            S_OK
        } else if mine || *iid == IID_IUNKNOWN {
            // SAFETY: as above.
            unsafe { header(this) }.refs.fetch_add(1, Ordering::Relaxed);
            #[cfg(windows)]
            if iface == super::abi::Iface::Resource {
                // SAFETY: a resource interface is a resource object.
                unsafe { &*this.cast::<Com<super::resource::Resource>>() }.inner.diag_title.fetch_add(1, Ordering::Relaxed);
            }
            // SAFETY: checked above.
            unsafe { *out = this };
            S_OK
        } else {
            E_NOINTERFACE
        }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "object::QueryInterface", || {
        format!("this = {:?}, iid = {:?}, out = {:?}", this, (!iid.is_null()).then(|| unsafe { iid.read_unaligned() }), out)
    })
}

/// Diag: the references on a live object.
pub fn diag_refs(this: *mut c_void) -> u32 {
    // SAFETY: the caller's live object.
    unsafe { header(this) }.refs.load(Ordering::Relaxed)
}

fn diag_title<T: Class>(this: *mut c_void, by: i32) {
    #[cfg(not(windows))]
    let _ = (this, by);
    #[cfg(windows)]
    if std::any::TypeId::of::<T>() == std::any::TypeId::of::<super::resource::Resource>() {
        // SAFETY: `this` is a live resource.
        unsafe { &*this.cast::<Com<super::resource::Resource>>() }.inner.diag_title.fetch_add(by, Ordering::Relaxed);
    }
}

unsafe extern "system" fn title_add_ref<T: Class>(this: *mut c_void) -> u32 {
    diag_title::<T>(this, 1);
    // SAFETY: as `add_ref`.
    unsafe { add_ref(this) }
}

unsafe extern "system" fn title_release<T: Class>(this: *mut c_void) -> u32 {
    diag_title::<T>(this, -1);
    // SAFETY: as `release`.
    unsafe { release::<T>(this) }
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: `this` is ours.
    unsafe { header(this) }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn release<T: Class>(this: *mut c_void) -> u32 {
    // SAFETY: `this` is ours, of class `T`.
    let left = unsafe { header(this) }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    #[cfg(windows)]
    if T::IFACE == super::abi::Iface::Resource {
        super::resource::DIAG_LIVE[20 + (left as usize).min(3)].fetch_add(1, Ordering::Relaxed);
    }
    if left == 0 {
        // SAFETY: the last reference is gone; the object was made by `Box` in `ComPtr::new`.
        drop(unsafe { Box::from_raw(this.cast::<Com<T>>()) });
    }
    left
}

unsafe extern "system" fn get_private_data(this: *mut c_void, guid: *const Guid, size: *mut u32, data: *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if guid.is_null() || size.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `this` is ours; the title's pointers were checked above.
        let (private, guid) = unsafe { (private(this), &*guid) };
        let private = private.lock().unwrap_or_else(|e| e.into_inner());
        let Some((_, value)) = private.iter().find(|(g, _)| g == guid) else {
            // SAFETY: checked above.
            unsafe { *size = 0 };
            return DXGI_ERROR_NOT_FOUND;
        };
        let len = match value {
            Private::Bytes(b) => b.len(),
            Private::Unknown(_) => size_of::<usize>(),
        } as u32;
        // SAFETY: checked above.
        let room = unsafe { *size };
        // SAFETY: checked above.
        unsafe { *size = len };
        if data.is_null() {
            return S_OK;
        }
        if room < len {
            return DXGI_ERROR_MORE_DATA;
        }
        match value {
            // SAFETY: the title's buffer holds `room >= len` bytes.
            Private::Bytes(b) => unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), data.cast(), b.len()) },
            Private::Unknown(u) => {
                let p = u.clone();
                // SAFETY: as above; the title gets a reference of its own.
                unsafe { *data.cast::<*mut c_void>() = p.as_raw() };
                std::mem::forget(p);
            }
        }
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "object::GetPrivateData", || {
        format!(
            "this = {:?}, guid = {:?}, size = {:?}, data = {:?}",
            this,
            (!guid.is_null()).then(|| unsafe { guid.read_unaligned() }),
            size,
            data
        )
    })
}

fn store(this: *mut c_void, guid: Guid, value: Option<Private>) {
    // SAFETY: `this` is ours.
    let (h, private) = unsafe { (header(this), private(this)) };
    let mut private = private.lock().unwrap_or_else(|e| e.into_inner());
    private.retain(|(g, _)| *g != guid);
    if let Some(v) = value {
        private.push((guid, v));
    }
    if private.is_empty() {
        h.flags.fetch_and(!FLAG_PRIVATE_DATA, Ordering::Relaxed);
    } else {
        h.flags.fetch_or(FLAG_PRIVATE_DATA, Ordering::Relaxed);
    }
}

unsafe extern "system" fn set_private_data(this: *mut c_void, guid: *const Guid, size: u32, data: *const c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if guid.is_null() || (size > 0 && data.is_null()) {
            return E_INVALIDARG;
        }
        let _scope = owner_scope(Owner::GpuObjects);
        // SAFETY: checked above.
        let guid = unsafe { *guid };
        let value = (!data.is_null()).then(|| {
            // SAFETY: a non-null buffer of `size` bytes, checked above.
            Private::Bytes(unsafe { std::slice::from_raw_parts(data.cast::<u8>(), size as usize) }.to_vec())
        });
        store(this, guid, value);
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "object::SetPrivateData", || {
        format!(
            "this = {:?}, guid = {:?}, size = {:?}, data = {:?}",
            this,
            (!guid.is_null()).then(|| unsafe { guid.read_unaligned() }),
            size,
            data
        )
    })
}

unsafe extern "system" fn set_private_data_interface(this: *mut c_void, guid: *const Guid, unknown: *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if guid.is_null() {
            return E_INVALIDARG;
        }
        let _scope = owner_scope(Owner::GpuObjects);
        // SAFETY: checked above; `unknown` is null or a live COM object.
        let (guid, unknown) = unsafe { (*guid, Unknown::add_ref(unknown)) };
        store(this, guid, unknown.map(Private::Unknown));
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "object::SetPrivateDataInterface", || {
        format!("this = {:?}, guid = {:?}, unknown = {:?}", this, (!guid.is_null()).then(|| unsafe { guid.read_unaligned() }), unknown)
    })
}

unsafe extern "system" fn set_name(this: *mut c_void, name: *const u16) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if name.is_null() {
            store(this, DEBUG_OBJECT_NAME_W, None);
            return S_OK;
        }
        let _scope = owner_scope(Owner::GpuObjects);
        // SAFETY: the title's name is a NUL-terminated UTF-16 string.
        let name = unsafe {
            let len = (0..).take_while(|&i| *name.add(i) != 0).count();
            std::slice::from_raw_parts(name, len + 1)
        };
        let bytes = name.iter().flat_map(|c| c.to_le_bytes()).collect();
        store(this, DEBUG_OBJECT_NAME_W, Some(Private::Bytes(bytes)));
        // SAFETY: `this` is ours; the class hook gets the name without its NUL.
        (unsafe { info(this) }.named)(this, &name[..name.len() - 1]);
        S_OK
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "object::SetName", || format!("this = {:?}, name = {:?}", this, name))
}

unsafe extern "system" fn get_device(this: *mut c_void, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        if out.is_null() {
            return E_POINTER;
        }
        // SAFETY: checked above.
        unsafe { *out = std::ptr::null_mut() };
        if iid.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` is ours.
        match (unsafe { info(this) }.parent)(this) {
            // SAFETY: the title's IID and out pointer, checked above.
            Some(p) => unsafe { p.query(iid, out) },
            None => E_NOINTERFACE,
        }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "object::GetDevice", || {
        format!("this = {:?}, iid = {:?}, out = {:?}", this, (!iid.is_null()).then(|| unsafe { iid.read_unaligned() }), out)
    })
}

fn named_hook<T: Class>(this: *mut c_void, name: &[u16]) {
    // SAFETY: called only for objects whose header says class `T`.
    unsafe { &*this.cast::<Com<T>>() }.inner.named(name)
}

fn other_hook<T: Class>(this: *mut c_void, iid: &Guid) -> Option<Unknown> {
    // SAFETY: as above.
    T::other(&unsafe { ComPtr::from_title(this) }?, iid)
}

fn parent_hook<T: Class>(this: *mut c_void) -> Option<Unknown> {
    // SAFETY: as above.
    unsafe { &*this.cast::<Com<T>>() }.inner.parent()
}

/// What a trap does instead of stopping the process (tests). Its return value goes back to the
/// caller in RAX.
pub type TrapHook = fn(iface: Iface, slot: usize) -> u64;

static TRAP_HOOK: AtomicUsize = AtomicUsize::new(0);

pub fn set_trap_hook(hook: Option<TrapHook>) {
    TRAP_HOOK.store(hook.map_or(0, |h| h as usize), Ordering::SeqCst);
}

/// Methods that return a structure of more than 8 bytes by value: on the console the caller's
/// return buffer comes first (RCX) and the object second (RDX), the C rule (facts note, section 0).
/// `GetDesc` on resources, heaps, descriptor heaps and queues isn't one: its slot takes an out
/// pointer after the object (the by-value form is only a header wrapper around it).
fn returns_struct(iface: &str, method: &str) -> bool {
    matches!(
        (iface, method),
        (_, "GetResourceAllocationInfo" | "GetResourceAllocationInfo1" | "GetResourceAllocationInfo2" | "GetCustomHeapProperties")
            | ("ID3D12Resource", "GetPlacementDescX" | "GetDesc1")
    )
}

unsafe extern "system" fn trap<const SLOT: usize>(this: *mut c_void) -> u64 {
    // SAFETY: the trap sits in one of our tables, so `this` is ours.
    stop(unsafe { info(this) }, SLOT)
}

/// The trap for a method that returns a large structure: the object is the second argument.
unsafe extern "system" fn trap_ret<const SLOT: usize>(ret: *mut c_void, this: *mut c_void) -> *mut c_void {
    // SAFETY: as above.
    stop(unsafe { info(this) }, SLOT);
    ret
}

fn stop(info: &ClassInfo, slot: usize) -> u64 {
    match TRAP_HOOK.load(Ordering::SeqCst) {
        0 => panic!(
            "title called d3d12_xs {}::{} (slot {slot}), which the Core doesn't implement",
            info.iface.layout().name,
            info.iface.layout().methods_in(info.edition).get(slot).copied().unwrap_or("?")
        ),
        h => {
            // SAFETY: only `set_trap_hook` stores here, always a `TrapHook`.
            let hook = unsafe { std::mem::transmute::<usize, TrapHook>(h) };
            hook(info.iface, slot)
        }
    }
}

macro_rules! traps {
    ($($n:literal)*) => {
        [$(trap::<$n> as *const () as usize),*]
    };
}

macro_rules! traps_ret {
    ($($n:literal)*) => {
        [$(trap_ret::<$n> as *const () as usize),*]
    };
}

fn trap_ret_at(slot: usize) -> usize {
    static TRAPS: OnceLock<[usize; MAX_SLOTS]> = OnceLock::new();
    TRAPS.get_or_init(|| {
        traps_ret!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37 38 39
            40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57 58 59 60 61 62 63 64 65 66 67 68 69 70 71 72 73 74 75 76 77 78 79
            80 81 82 83 84 85 86 87 88 89 90 91 92 93 94 95 96 97 98 99 100 101 102 103 104 105 106 107 108 109 110 111 112 113 114
            115 116 117 118 119 120 121 122 123 124 125 126 127 128 129 130 131 132 133 134 135 136 137 138 139 140 141 142 143 144
            145 146 147 148 149 150 151 152 153 154 155 156 157 158 159 160 161 162 163 164 165 166 167 168 169 170 171 172 173 174
            175 176 177 178 179 180 181 182 183 184 185 186 187 188 189 190 191 192 193 194 195 196 197 198 199)
    })[slot]
}

fn trap_at(slot: usize) -> usize {
    static TRAPS: OnceLock<[usize; MAX_SLOTS]> = OnceLock::new();
    TRAPS.get_or_init(|| {
        traps!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37 38 39
            40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57 58 59 60 61 62 63 64 65 66 67 68 69 70 71 72 73 74 75 76 77 78 79
            80 81 82 83 84 85 86 87 88 89 90 91 92 93 94 95 96 97 98 99 100 101 102 103 104 105 106 107 108 109 110 111 112 113 114
            115 116 117 118 119 120 121 122 123 124 125 126 127 128 129 130 131 132 133 134 135 136 137 138 139 140 141 142 143 144
            145 146 147 148 149 150 151 152 153 154 155 156 157 158 159 160 161 162 163 164 165 166 167 168 169 170 171 172 173 174
            175 176 177 178 179 180 181 182 183 184 185 186 187 188 189 190 191 192 193 194 195 196 197 198 199)
    })[slot]
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::AtomicBool;

    use super::*;
    use crate::xs::abi::{COMMAND_SIGNATURE, IID_COMMAND_SIGNATURE, IID_DEVICE, IID_OBJECT, IID_PAGEABLE};

    static DROPPED: AtomicBool = AtomicBool::new(false);
    /// The trap hook is process-wide: tests that set it take turns.
    static HOOKED: StdMutex<()> = StdMutex::new(());
    static NAMES: StdMutex<Vec<String>> = StdMutex::new(Vec::new());

    /// A stand-in class on a small interface.
    #[repr(C)]
    struct Probe {
        visible: u64,
        parent: Option<Unknown>,
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            if self.visible == 0xdead {
                DROPPED.store(true, Ordering::SeqCst);
            }
        }
    }

    impl Class for Probe {
        const IFACE: Iface = Iface::Test;
        fn methods() -> Vec<(&'static str, usize)> {
            Vec::new()
        }
        fn parent(&self) -> Option<Unknown> {
            self.parent.clone()
        }
        fn named(&self, name: &[u16]) {
            NAMES.lock().unwrap().push(String::from_utf16_lossy(name));
        }
    }

    fn call<F: Copy>(raw: *mut c_void, method: &str) -> F {
        // SAFETY: `raw` is a live object of ours; `F` is the method's shape.
        unsafe { slot::<F>(raw, COMMAND_SIGNATURE.slot(method).unwrap()) }
    }

    #[test]
    fn the_header_is_the_consoles() {
        let p = ComPtr::new(Probe { visible: 7, parent: None });
        let raw = p.as_raw().cast::<u8>();
        // SAFETY: the object's first 0x18 bytes.
        unsafe {
            assert_eq!(*raw.add(0xc).cast::<u32>(), 1, "the reference count is the u32 at +0xC");
            assert_eq!(*raw.add(0x10).cast::<u64>(), 7, "the class's fields start at +0x10");
        }
        let add: RefFn = call(p.as_raw(), "AddRef");
        // SAFETY: AddRef's shape.
        assert_eq!(unsafe { add(p.as_raw()) }, 2);
        // SAFETY: as above.
        assert_eq!(unsafe { *raw.add(0xc).cast::<u32>() }, 2);
        let release: RefFn = call(p.as_raw(), "Release");
        // SAFETY: gives back the reference just taken.
        assert_eq!(unsafe { release(p.as_raw()) }, 1);
    }

    #[test]
    fn query_interface_answers_the_layouts_iids_and_the_last_release_drops() {
        let p = ComPtr::new(Probe { visible: 0xdead, parent: None });
        let raw = p.into_raw();
        let qi: QueryFn = call(raw, "QueryInterface");
        let mut out = std::ptr::null_mut();
        for iid in [IID_IUNKNOWN, IID_COMMAND_SIGNATURE, IID_PAGEABLE, IID_OBJECT] {
            // SAFETY: QueryInterface's shape.
            assert_eq!(unsafe { qi(raw, &iid, &mut out) }, S_OK);
            assert_eq!(out, raw);
        }
        // SAFETY: as above.
        assert_eq!(unsafe { qi(raw, &IID_DEVICE, &mut out) }, E_NOINTERFACE);
        assert!(out.is_null());
        let release: RefFn = call(raw, "Release");
        for left in (0..5).rev() {
            assert!(!DROPPED.load(Ordering::SeqCst));
            // SAFETY: one release per reference handed out above.
            assert_eq!(unsafe { release(raw) }, left);
        }
        assert!(DROPPED.load(Ordering::SeqCst));
    }

    #[test]
    fn private_data_names_and_the_device() {
        let parent = ComPtr::new(Probe { visible: 1, parent: None });
        let p = ComPtr::new(Probe { visible: 2, parent: Some(parent.clone().into()) });
        let raw = p.as_raw();
        let set: unsafe extern "system" fn(*mut c_void, *const Guid, u32, *const c_void) -> Hresult = call(raw, "SetPrivateData");
        let get: unsafe extern "system" fn(*mut c_void, *const Guid, *mut u32, *mut c_void) -> Hresult = call(raw, "GetPrivateData");
        let name: unsafe extern "system" fn(*mut c_void, *const u16) -> Hresult = call(raw, "SetName");
        let device: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) = call(raw, "GetDevice");
        let key = Guid::new(1, 2, 3, [4; 8]);
        let flags = || {
            // SAFETY: the flags at +8 of a live object.
            unsafe { *raw.cast::<u8>().add(8).cast::<u32>() }
        };
        // SAFETY: each call has the method's shape and valid buffers.
        unsafe {
            let mut size = 0u32;
            assert_eq!(get(raw, &key, &mut size, std::ptr::null_mut()), DXGI_ERROR_NOT_FOUND);
            assert_eq!(flags() & FLAG_PRIVATE_DATA, 0);
            assert_eq!(set(raw, &key, 3, b"abc".as_ptr().cast()), S_OK);
            assert_eq!(flags() & FLAG_PRIVATE_DATA, FLAG_PRIVATE_DATA);
            assert_eq!(get(raw, &key, &mut size, std::ptr::null_mut()), S_OK);
            assert_eq!(size, 3);
            let mut buf = [0u8; 2];
            size = 2;
            assert_eq!(get(raw, &key, &mut size, buf.as_mut_ptr().cast()), DXGI_ERROR_MORE_DATA);
            let mut buf = [0u8; 3];
            assert_eq!(get(raw, &key, &mut size, buf.as_mut_ptr().cast()), S_OK);
            assert_eq!(&buf, b"abc");
            assert_eq!(set(raw, &key, 0, std::ptr::null()), S_OK, "no data removes the entry");
            assert_eq!(get(raw, &key, &mut size, std::ptr::null_mut()), DXGI_ERROR_NOT_FOUND);
            assert_eq!(flags() & FLAG_PRIVATE_DATA, 0);
            let wide: Vec<u16> = "probe\0".encode_utf16().collect();
            assert_eq!(name(raw, wide.as_ptr()), S_OK);
            assert_eq!(NAMES.lock().unwrap().last().map(String::as_str), Some("probe"));
            let mut out = std::ptr::null_mut();
            device(raw, &IID_COMMAND_SIGNATURE, &mut out);
            assert_eq!(out, parent.as_raw(), "GetDevice answers from the parent");
            drop(Unknown::from_raw(out));
        }
        assert_eq!(parent.refs(), 2);
        drop(p);
        assert_eq!(parent.refs(), 1, "the child's reference to its parent goes with it");
    }

    #[test]
    fn an_unimplemented_slot_is_a_named_trap() {
        static HIT: StdMutex<Option<(Iface, usize)>> = StdMutex::new(None);
        fn hook(iface: Iface, slot: usize) -> u64 {
            *HIT.lock().unwrap() = Some((iface, slot));
            0x5eed
        }
        let _turn = HOOKED.lock().unwrap_or_else(|e| e.into_inner());
        set_trap_hook(Some(hook));
        let p = ComPtr::new(Probe { visible: 3, parent: None });
        // Every CommandSignature slot is a shared method, so take the trap for a slot by number.
        let f: unsafe extern "system" fn(*mut c_void) -> u64 = {
            // SAFETY: a trap's shape.
            unsafe { std::mem::transmute(trap_at(42)) }
        };
        // SAFETY: the trap reads only the object's table.
        assert_eq!(unsafe { f(p.as_raw()) }, 0x5eed);
        assert_eq!(*HIT.lock().unwrap(), Some((Iface::Test, 42)));
        set_trap_hook(None);
    }

    #[test]
    fn a_struct_returning_slot_traps_with_the_object_second() {
        static HIT: StdMutex<Option<(Iface, usize)>> = StdMutex::new(None);
        fn hook(iface: Iface, slot: usize) -> u64 {
            *HIT.lock().unwrap() = Some((iface, slot));
            0
        }
        for (layout, method) in [
            (&crate::xs::abi::DEVICE, "GetResourceAllocationInfo"),
            (&crate::xs::abi::DEVICE, "GetResourceAllocationInfo2"),
            (&crate::xs::abi::DEVICE, "GetCustomHeapProperties"),
            (&crate::xs::abi::RESOURCE, "GetPlacementDescX"),
            (&crate::xs::abi::RESOURCE, "GetDesc1"),
        ] {
            assert!(layout.slot(method).is_some() && returns_struct(layout.name, method), "{}::{method}", layout.name);
        }
        assert!(!returns_struct("ID3D12Resource", "GetGPUVirtualAddress"));
        let _turn = HOOKED.lock().unwrap_or_else(|e| e.into_inner());
        set_trap_hook(Some(hook));
        let p = ComPtr::new(Probe { visible: 5, parent: None });
        let f: unsafe extern "system" fn(*mut c_void, *mut c_void) -> *mut c_void = {
            // SAFETY: a struct-return trap's shape.
            unsafe { std::mem::transmute(trap_ret_at(7)) }
        };
        let mut buffer = [0u8; 64];
        // SAFETY: the return buffer first, the object second; the trap reads only the object's table.
        assert_eq!(unsafe { f(buffer.as_mut_ptr().cast(), p.as_raw()) }, buffer.as_mut_ptr().cast());
        assert_eq!(*HIT.lock().unwrap(), Some((Iface::Test, 7)));
        set_trap_hook(None);
    }

    #[test]
    fn downcast_knows_its_own_objects() {
        let p = ComPtr::new(Probe { visible: 4, parent: None });
        // SAFETY: a live object of ours.
        let back = unsafe { downcast::<Probe>(p.as_raw()) }.unwrap();
        assert_eq!(back.inner.visible, 4);
        let mut foreign = [0usize; 4];
        // SAFETY: a fake object whose table pointer is not ours.
        assert!(unsafe { downcast::<Probe>(foreign.as_mut_ptr().cast()) }.is_none());
        // SAFETY: null is refused.
        assert!(unsafe { downcast::<Probe>(std::ptr::null_mut()) }.is_none());
    }
}
