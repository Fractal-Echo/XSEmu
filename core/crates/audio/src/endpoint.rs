//! The title's audio endpoint: the MMDevice API a title reaches through `CoCreateInstance` of
//! `MMDeviceEnumerator`, answered by the Core so the title's streams play through its mixer
//! (`output`). One render device, the Core's, active and default for every role; no capture
//! device. Its `IAudioClient` (up to `IAudioClient3`) takes a shared-mode stream in any PCM or
//! float format, which the mixer converts; `IAudioRenderClient`, `IAudioClock`,
//! `ISimpleAudioVolume` and `IAudioStreamVolume` are its services. Its `ISpatialAudioClient` is
//! the console's spatial sound ([`spatial`]). Every other class goes to the PC's
//! `CoCreateInstance`. An interface the endpoint doesn't have is refused with
//! `E_NOINTERFACE` and logged once.

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Com::CoTaskMemAlloc;
use windows::Win32::System::Threading::SetEvent;
use windows::core::GUID;

use crate::output::mix::{Format, RATE, Stream};
use crate::output::{self, mixer};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

type Out = *mut *mut c_void;

const S_OK: i32 = 0;
const S_FALSE: i32 = 1;
const E_POINTER: i32 = 0x8000_4003_u32 as i32;
const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
const E_OUTOFMEMORY: i32 = 0x8007_000e_u32 as i32;
const E_NOTFOUND: i32 = 0x8007_0490_u32 as i32;
const CLASS_E_NOAGGREGATION: i32 = 0x8004_0110_u32 as i32;
const STG_E_ACCESSDENIED: i32 = 0x8003_0005_u32 as i32;
const AUDCLNT_E_NOT_INITIALIZED: i32 = 0x8889_0001_u32 as i32;
const AUDCLNT_E_ALREADY_INITIALIZED: i32 = 0x8889_0002_u32 as i32;
const AUDCLNT_E_NOT_STOPPED: i32 = 0x8889_0005_u32 as i32;
const AUDCLNT_E_BUFFER_TOO_LARGE: i32 = 0x8889_0006_u32 as i32;
const AUDCLNT_E_OUT_OF_ORDER: i32 = 0x8889_0007_u32 as i32;
const AUDCLNT_E_UNSUPPORTED_FORMAT: i32 = 0x8889_0008_u32 as i32;
const AUDCLNT_E_INVALID_SIZE: i32 = 0x8889_0009_u32 as i32;
const AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED: i32 = 0x8889_000e_u32 as i32;
const AUDCLNT_E_EVENTHANDLE_NOT_SET: i32 = 0x8889_0014_u32 as i32;

const SHARED: u32 = 0;
const EVENT_CALLBACK: u32 = 0x0004_0000;
const LOOPBACK: u32 = 0x0002_0000;
const BUFFER_SILENT: u32 = 0x2;
const RENDER: u32 = 0;
const ALL: u32 = 2;
const ACTIVE: u32 = 1;
/// The engine's period: 10 ms, in 100 ns units and in frames.
const PERIOD: i64 = 100_000;
const PERIOD_FRAMES: u32 = RATE / 100;
const MIN_PERIOD: i64 = 30_000;

const IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
const CLSID_MMDEVICE_ENUMERATOR: GUID = GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
const IID_IMMDEVICE_ENUMERATOR: GUID = GUID::from_u128(0xa95664d2_9614_4f35_a746_de8db63617e6);
const IID_IMMDEVICE_COLLECTION: GUID = GUID::from_u128(0x0bd7a1be_7a1a_44db_8397_cc5392387b5e);
const IID_IMMDEVICE: GUID = GUID::from_u128(0xd666063f_1587_4e43_81f1_b948e807363f);
const IID_IMMENDPOINT: GUID = GUID::from_u128(0x1be09788_6894_4089_8586_9a2a6c265ac5);
const IID_IPROPERTY_STORE: GUID = GUID::from_u128(0x886d8eeb_8cf2_4446_8d02_cdba1dbdcf99);
const IID_IAUDIO_CLIENT: GUID = GUID::from_u128(0x1cb9ad4c_dbfa_4c32_b178_c2f568a703b2);
const IID_IAUDIO_CLIENT2: GUID = GUID::from_u128(0x726778cd_f60a_4eda_82de_e47610cd78aa);
const IID_IAUDIO_CLIENT3: GUID = GUID::from_u128(0x7ed4ee07_8e67_4cd4_8c1a_2b7a5987ad42);
const IID_IAUDIO_RENDER_CLIENT: GUID = GUID::from_u128(0xf294acfc_3146_4483_a7bf_addca7c260e2);
const IID_IAUDIO_CLOCK: GUID = GUID::from_u128(0xcd63314f_3fba_4a1b_812c_ef96358728e7);
const IID_ISIMPLE_AUDIO_VOLUME: GUID = GUID::from_u128(0x87ce5498_68d6_44e5_9215_6da47ef883d8);
const IID_IAUDIO_STREAM_VOLUME: GUID = GUID::from_u128(0x93014887_242d_4068_8a15_cf5e93b90fe3);
const IID_IAUDIO_CLOCK2: GUID = GUID::from_u128(0x6f49ff73_6727_49ac_a008_d98cf5e70048);
/// `PKEY_Device_FriendlyName` and `PKEY_AudioEngine_DeviceFormat`: their GUIDs and ids.
const FRIENDLY_NAME: (GUID, u32) = (GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0), 14);
const DEVICE_FORMAT: (GUID, u32) = (GUID::from_u128(0xf19f064d_082c_4e27_bc73_6882a1bb8e4c), 0);
const DEVICE_ID: &str = "{0.0.0.00000000}.{xsemu-core-render}";

#[repr(C)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function pointers only.
unsafe impl<const N: usize> Sync for Table<N> {}

/// A COM object: its table, its count of references, the interfaces it answers, and its state.
#[repr(C)]
struct Com<T> {
    table: *const (),
    refs: AtomicU32,
    iids: &'static [GUID],
    inner: T,
}

impl<T> Com<T> {
    /// A new object with one reference, as a pointer to its interface.
    fn create<const N: usize>(table: &'static Table<N>, iids: &'static [GUID], inner: T) -> *mut c_void {
        let _scope = owner_scope(Owner::Audio);
        Box::into_raw(Box::new(Com { table: (&raw const table.0).cast(), refs: AtomicU32::new(1), iids, inner })).cast()
    }
}

/// The object an interface pointer of type `T` points at.
///
/// # Safety
/// `this` comes from [`Com::create`] with the same `T` and holds a reference.
unsafe fn this<'a, T>(this: *mut c_void) -> &'a T {
    // SAFETY: as the caller promises.
    unsafe { &(*this.cast::<Com<T>>()).inner }
}

unsafe extern "system" fn query<T>(this: *mut c_void, iid: *const GUID, out: Out) -> i32 {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's object, interface ID and out pointer.
    unsafe {
        let com = &*this.cast::<Com<T>>();
        if *iid == IUNKNOWN || com.iids.contains(&*iid) {
            com.refs.fetch_add(1, Ordering::Relaxed);
            *out = this;
            return S_OK;
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref<T>(this: *mut c_void) -> u32 {
    // SAFETY: the caller's object.
    unsafe { (*this.cast::<Com<T>>()).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release<T>(this: *mut c_void) -> u32 {
    // SAFETY: the caller's object; the last reference frees it.
    unsafe {
        let left = (*this.cast::<Com<T>>()).refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            drop(Box::from_raw(this.cast::<Com<T>>()));
        }
        left
    }
}

/// Logs, once per interface, one the endpoint was asked for and doesn't have.
fn refused(what: &str, iid: &GUID) -> i32 {
    static SEEN: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let line = format!("{what} {iid:?}");
    if SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(line.clone()) {
        eprintln!("xsemu-core: audio endpoint: {line} isn't there (E_NOINTERFACE)");
    }
    E_NOINTERFACE
}

/// A copy of `bytes` the caller frees with `CoTaskMemFree`.
fn task_mem(bytes: &[u8]) -> *mut c_void {
    // SAFETY: a fresh allocation of `bytes.len()` bytes, filled before it is handed out.
    unsafe {
        let p = CoTaskMemAlloc(bytes.len());
        if !p.is_null() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.cast(), bytes.len());
        }
        p
    }
}

#[link(name = "ole32")]
unsafe extern "system" {
    #[link_name = "CoCreateInstance"]
    fn HostCoCreateInstance(clsid: *const GUID, outer: *mut c_void, context: u32, iid: *const GUID, out: Out) -> i32;
}

/// `CoCreateInstance`: the Core's device enumerator for `MMDeviceEnumerator`, the PC's for every
/// other class.
///
/// # Safety
/// The arguments are `CoCreateInstance`'s.
pub unsafe extern "system" fn co_create_instance(clsid: *const GUID, outer: *mut c_void, context: u32, iid: *const GUID, out: Out) -> i32 {
    // SAFETY: the caller's class ID.
    if clsid.is_null() || unsafe { *clsid } != CLSID_MMDEVICE_ENUMERATOR {
        // SAFETY: the caller's arguments, as given.
        return unsafe { HostCoCreateInstance(clsid, outer, context, iid, out) };
    }
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    if !outer.is_null() {
        // SAFETY: the caller's out pointer.
        unsafe { *out = std::ptr::null_mut() };
        return CLASS_E_NOAGGREGATION;
    }
    let devices = Com::create(&ENUMERATOR, &[IID_IMMDEVICE_ENUMERATOR], ());
    // SAFETY: a fresh object: the caller's interface from it, then our reference dropped.
    unsafe {
        let hr = query::<()>(devices, iid, out);
        release::<()>(devices);
        if hr != S_OK {
            return refused("MMDeviceEnumerator", &*iid);
        }
        hr
    }
}

static ENUMERATOR: Table<8> = Table([
    query::<()> as *const (),
    add_ref::<()> as *const (),
    release::<()> as *const (),
    enum_audio_endpoints as *const (),
    get_default_audio_endpoint as *const (),
    get_device as *const (),
    register_callback as *const (),
    register_callback as *const (),
]);

/// The device: `IMMDevice` at the object, `IMMEndpoint` at `endpoint`, one identity and count.
#[repr(C)]
struct Device {
    endpoint: *const (),
}

fn new_device() -> *mut c_void {
    Com::create(&DEVICE, &[IID_IMMDEVICE], Device { endpoint: (&raw const ENDPOINT.0).cast() })
}

/// The device an `IMMEndpoint` pointer belongs to.
fn device_of(endpoint: *mut c_void) -> *mut c_void {
    endpoint.cast::<u8>().wrapping_sub(std::mem::offset_of!(Com<Device>, inner)).cast()
}

unsafe extern "system" fn device_query(this: *mut c_void, iid: *const GUID, out: Out) -> i32 {
    // SAFETY: the caller's interface ID, out pointer and device.
    unsafe {
        if !iid.is_null() && !out.is_null() && *iid == IID_IMMENDPOINT {
            add_ref::<Device>(this);
            *out = (&raw mut (*this.cast::<Com<Device>>()).inner).cast();
            return S_OK;
        }
        query::<Device>(this, iid, out)
    }
}

static ENDPOINT: Table<4> =
    Table([endpoint_query as *const (), endpoint_add_ref as *const (), endpoint_release as *const (), get_data_flow as *const ()]);

unsafe extern "system" fn endpoint_query(this: *mut c_void, iid: *const GUID, out: Out) -> i32 {
    // SAFETY: an endpoint's device.
    unsafe { device_query(device_of(this), iid, out) }
}

unsafe extern "system" fn endpoint_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: as above.
    unsafe { add_ref::<Device>(device_of(this)) }
}

unsafe extern "system" fn endpoint_release(this: *mut c_void) -> u32 {
    // SAFETY: as above.
    unsafe { release::<Device>(device_of(this)) }
}

unsafe extern "system" fn enum_audio_endpoints(_: *mut c_void, flow: u32, state: u32, out: Out) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    if flow > ALL || state & !0xf != 0 {
        return E_INVALIDARG;
    }
    let count = u32::from((flow == RENDER || flow == ALL) && state & ACTIVE != 0);
    // SAFETY: the caller's out pointer.
    unsafe { *out = Com::create(&COLLECTION, &[IID_IMMDEVICE_COLLECTION], count) };
    S_OK
}

unsafe extern "system" fn get_default_audio_endpoint(_: *mut c_void, flow: u32, role: u32, out: Out) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's out pointer.
    unsafe { *out = std::ptr::null_mut() };
    match (flow, role) {
        (RENDER, 0..=2) => {
            // SAFETY: as above.
            unsafe { *out = new_device() };
            S_OK
        }
        (1, 0..=2) => E_NOTFOUND,
        _ => E_INVALIDARG,
    }
}

unsafe extern "system" fn get_device(_: *mut c_void, id: *const u16, out: Out) -> i32 {
    if id.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's NUL-terminated id.
    let id = unsafe { String::from_utf16_lossy(std::slice::from_raw_parts(id, (0..).take_while(|&i| *id.add(i) != 0).count())) };
    // SAFETY: the caller's out pointer.
    unsafe { *out = if id == DEVICE_ID { new_device() } else { std::ptr::null_mut() } };
    if id == DEVICE_ID { S_OK } else { E_NOTFOUND }
}

/// `RegisterEndpointNotificationCallback` and its undoing: the Core's device never changes, so
/// there is nothing to tell.
unsafe extern "system" fn register_callback(_: *mut c_void, client: *mut c_void) -> i32 {
    if client.is_null() { E_POINTER } else { S_OK }
}

static COLLECTION: Table<5> = Table([
    query::<u32> as *const (),
    add_ref::<u32> as *const (),
    release::<u32> as *const (),
    collection_count as *const (),
    collection_item as *const (),
]);

unsafe extern "system" fn collection_count(this: *mut c_void, out: *mut u32) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a collection, and the caller's out pointer.
    unsafe { *out = *self::this::<u32>(this) };
    S_OK
}

unsafe extern "system" fn collection_item(this: *mut c_void, index: u32, out: Out) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a collection, and the caller's out pointer.
    unsafe {
        if index >= *self::this::<u32>(this) {
            *out = std::ptr::null_mut();
            return E_INVALIDARG;
        }
        *out = new_device();
    }
    S_OK
}

static DEVICE: Table<7> = Table([
    device_query as *const (),
    add_ref::<Device> as *const (),
    release::<Device> as *const (),
    activate as *const (),
    open_property_store as *const (),
    get_id as *const (),
    get_state as *const (),
]);

unsafe extern "system" fn activate(_: *mut c_void, iid: *const GUID, _context: u32, params: *const PropVariant, out: Out) -> i32 {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's interface ID and out pointer.
    unsafe {
        *out = std::ptr::null_mut();
        if *iid == spatial::IID_ISPATIAL_AUDIO_CLIENT {
            spatial::activated(params);
            *out = spatial::new_client();
            return S_OK;
        }
        if [IID_IAUDIO_CLIENT, IID_IAUDIO_CLIENT2, IID_IAUDIO_CLIENT3].contains(&*iid) {
            *out = Com::create(&CLIENT, &[IID_IAUDIO_CLIENT, IID_IAUDIO_CLIENT2, IID_IAUDIO_CLIENT3], Client::default());
            return S_OK;
        }
        refused("IMMDevice::Activate", &*iid)
    }
}

unsafe extern "system" fn open_property_store(_: *mut c_void, _access: u32, out: Out) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's out pointer.
    unsafe { *out = Com::create(&PROPERTIES, &[IID_IPROPERTY_STORE], ()) };
    S_OK
}

unsafe extern "system" fn get_id(_: *mut c_void, out: *mut *mut u16) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    let id: Vec<u8> = DEVICE_ID.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    let p = task_mem(&id);
    // SAFETY: the caller's out pointer.
    unsafe { *out = p.cast() };
    if p.is_null() { E_OUTOFMEMORY } else { S_OK }
}

unsafe extern "system" fn get_state(_: *mut c_void, out: *mut u32) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's out pointer.
    unsafe { *out = ACTIVE };
    S_OK
}

/// `IMMEndpoint::GetDataFlow`.
unsafe extern "system" fn get_data_flow(_: *mut c_void, out: *mut u32) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's out pointer.
    unsafe { *out = RENDER };
    S_OK
}

static PROPERTIES: Table<8> = Table([
    query::<()> as *const (),
    add_ref::<()> as *const (),
    release::<()> as *const (),
    property_count as *const (),
    property_at as *const (),
    property_value as *const (),
    property_set as *const (),
    property_set as *const (),
]);

/// `PROPERTYKEY`.
#[repr(C)]
struct PropertyKey {
    fmtid: GUID,
    pid: u32,
}

/// `PROPVARIANT`, as far as the endpoint fills it.
#[repr(C)]
struct PropVariant {
    vt: u16,
    reserved: [u16; 3],
    data: [u64; 2],
}

const KEYS: [(GUID, u32); 2] = [FRIENDLY_NAME, DEVICE_FORMAT];

unsafe extern "system" fn property_count(_: *mut c_void, out: *mut u32) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's out pointer.
    unsafe { *out = KEYS.len() as u32 };
    S_OK
}

unsafe extern "system" fn property_at(_: *mut c_void, index: u32, out: *mut PropertyKey) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    let Some(&(fmtid, pid)) = KEYS.get(index as usize) else { return E_INVALIDARG };
    // SAFETY: the caller's out pointer.
    unsafe { *out = PropertyKey { fmtid, pid } };
    S_OK
}

unsafe extern "system" fn property_value(_: *mut c_void, key: *const PropertyKey, out: *mut PropVariant) -> i32 {
    if key.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's key and out pointer.
    let (key, out) = unsafe { ((&(*key).fmtid, (*key).pid), &mut *out) };
    *out = PropVariant { vt: 0, reserved: [0; 3], data: [0; 2] };
    if key == (&FRIENDLY_NAME.0, FRIENDLY_NAME.1) {
        let name: Vec<u8> = "XSEmu Core".encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
        let p = task_mem(&name);
        if p.is_null() {
            return E_OUTOFMEMORY;
        }
        *out = PropVariant { vt: 31, reserved: [0; 3], data: [p as u64, 0] };
    } else if key == (&DEVICE_FORMAT.0, DEVICE_FORMAT.1) {
        let format = Format::MIX.to_wave();
        let p = task_mem(&format);
        if p.is_null() {
            return E_OUTOFMEMORY;
        }
        *out = PropVariant { vt: 65, reserved: [0; 3], data: [format.len() as u64, p as u64] };
    }
    S_OK
}

unsafe extern "system" fn property_set(_: *mut c_void) -> i32 {
    STG_E_ACCESSDENIED
}

/// An `IAudioClient`'s stream, once initialized.
struct Playing {
    stream: Arc<Stream>,
    /// Frames the device buffer holds.
    size: u32,
    event_driven: bool,
    event: Option<isize>,
    /// The title's buffer from `GetBuffer`, and how many frames it asked for.
    buffer: Vec<u8>,
    asked: Option<u32>,
}

#[derive(Default)]
struct Client(Mutex<Option<Playing>>);

impl Client {
    fn with<R>(&self, f: impl FnOnce(&mut Playing) -> Result<R, i32>) -> Result<R, i32> {
        let mut playing = self.0.lock().unwrap_or_else(|e| e.into_inner());
        playing.as_mut().map_or(Err(AUDCLNT_E_NOT_INITIALIZED), f)
    }
}

/// `$f`'s result as an HRESULT, with `$out` written where it succeeded.
macro_rules! answer {
    ($out:expr, $f:expr) => {{
        if $out.is_null() {
            return E_POINTER;
        }
        match $f {
            Ok(v) => {
                // SAFETY: the caller's out pointer.
                unsafe { *$out = v };
                S_OK
            }
            Err(hr) => hr,
        }
    }};
}

static CLIENT: Table<21> = Table([
    query::<Client> as *const (),
    add_ref::<Client> as *const (),
    release::<Client> as *const (),
    initialize as *const (),
    buffer_size as *const (),
    stream_latency as *const (),
    current_padding as *const (),
    is_format_supported as *const (),
    mix_format as *const (),
    device_period as *const (),
    start as *const (),
    stop as *const (),
    reset as *const (),
    set_event_handle as *const (),
    get_service as *const (),
    is_offload_capable as *const (),
    set_client_properties as *const (),
    buffer_size_limits as *const (),
    shared_mode_engine_period as *const (),
    current_shared_mode_engine_period as *const (),
    initialize_shared_audio_stream as *const (),
]);

/// The format at `w`, a `WAVEFORMATEX` (and its extension, when it says it has one).
///
/// # Safety
/// `w` is null or a readable `WAVEFORMATEX` with `cbSize` bytes after it.
unsafe fn read_format(w: *const u8) -> Option<Format> {
    if w.is_null() {
        return None;
    }
    // SAFETY: as the caller promises.
    let extra = unsafe { u16::from_le_bytes([*w.add(16), *w.add(17)]) };
    let len = if extra >= 22 { 40 } else { 18 };
    // SAFETY: as above.
    Format::from_wave(unsafe { std::slice::from_raw_parts(w, len) })
}

fn frames_of(duration: i64, rate: u32) -> u32 {
    u32::try_from((duration.max(0) as u128 * u128::from(rate)).div_ceil(10_000_000)).unwrap_or(u32::MAX)
}

fn open(client: &Client, mode: u32, flags: u32, duration: i64, format: *const u8) -> i32 {
    if mode != SHARED {
        return AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED;
    }
    if flags & LOOPBACK != 0 {
        return E_INVALIDARG;
    }
    // SAFETY: the caller's format.
    let Some(format) = (unsafe { read_format(format) }) else { return AUDCLNT_E_UNSUPPORTED_FORMAT };
    let mut playing = client.0.lock().unwrap_or_else(|e| e.into_inner());
    if playing.is_some() {
        return AUDCLNT_E_ALREADY_INITIALIZED;
    }
    let size = frames_of(duration.max(2 * PERIOD), format.rate).min(format.rate * 2);
    output::start();
    let _scope = owner_scope(Owner::Audio);
    let stream = mixer().open(format, size as usize);
    *playing = Some(Playing {
        stream,
        size,
        event_driven: flags & EVENT_CALLBACK != 0,
        event: None,
        buffer: vec![0; size as usize * format.frame_bytes()],
        asked: None,
    });
    S_OK
}

unsafe extern "system" fn initialize(
    this: *mut c_void,
    mode: u32,
    flags: u32,
    duration: i64,
    _period: i64,
    format: *const u8,
    _session: *const GUID,
) -> i32 {
    // SAFETY: a client.
    open(unsafe { self::this::<Client>(this) }, mode, flags, duration, format)
}

unsafe extern "system" fn initialize_shared_audio_stream(
    this: *mut c_void,
    flags: u32,
    period: u32,
    format: *const u8,
    _session: *const GUID,
) -> i32 {
    // SAFETY: the caller's format.
    let rate = unsafe { read_format(format) }.map_or(RATE, |f| f.rate);
    let duration = i64::from(period) * 10_000_000 / i64::from(rate.max(1));
    // SAFETY: a client.
    open(unsafe { self::this::<Client>(this) }, SHARED, flags, duration, format)
}

unsafe extern "system" fn buffer_size(this: *mut c_void, out: *mut u32) -> i32 {
    // SAFETY: a client.
    answer!(out, unsafe { self::this::<Client>(this) }.with(|p| Ok(p.size)))
}

unsafe extern "system" fn stream_latency(this: *mut c_void, out: *mut i64) -> i32 {
    // SAFETY: a client.
    answer!(out, unsafe { self::this::<Client>(this) }.with(|_| Ok(PERIOD)))
}

unsafe extern "system" fn current_padding(this: *mut c_void, out: *mut u32) -> i32 {
    // SAFETY: a client.
    answer!(out, unsafe { self::this::<Client>(this) }.with(|p| Ok(p.stream.queued() as u32)))
}

unsafe extern "system" fn is_format_supported(_: *mut c_void, mode: u32, format: *const u8, closest: *mut *mut u8) -> i32 {
    if format.is_null() {
        return E_POINTER;
    }
    if !closest.is_null() {
        // SAFETY: the caller's out pointer.
        unsafe { *closest = std::ptr::null_mut() };
    }
    // SAFETY: the caller's format.
    match (mode, unsafe { read_format(format) }) {
        (SHARED, Some(_)) => S_OK,
        _ => AUDCLNT_E_UNSUPPORTED_FORMAT,
    }
}

unsafe extern "system" fn mix_format(_: *mut c_void, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    let p = task_mem(&Format::MIX.to_wave());
    // SAFETY: the caller's out pointer.
    unsafe { *out = p };
    if p.is_null() { E_OUTOFMEMORY } else { S_OK }
}

unsafe extern "system" fn device_period(_: *mut c_void, default: *mut i64, minimum: *mut i64) -> i32 {
    if default.is_null() && minimum.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's out pointers, where given.
    unsafe {
        if !default.is_null() {
            *default = PERIOD;
        }
        if !minimum.is_null() {
            *minimum = MIN_PERIOD;
        }
    }
    S_OK
}

unsafe extern "system" fn start(this: *mut c_void) -> i32 {
    // SAFETY: a client.
    let r = unsafe { self::this::<Client>(this) }.with(|p| {
        if p.stream.playing() {
            return Err(AUDCLNT_E_NOT_STOPPED);
        }
        if p.event_driven && p.event.is_none() {
            return Err(AUDCLNT_E_EVENTHANDLE_NOT_SET);
        }
        p.stream.play(true);
        Ok(())
    });
    r.err().unwrap_or(S_OK)
}

unsafe extern "system" fn stop(this: *mut c_void) -> i32 {
    // SAFETY: a client.
    let r = unsafe { self::this::<Client>(this) }.with(|p| {
        let was = p.stream.playing();
        p.stream.play(false);
        Ok(if was { S_OK } else { S_FALSE })
    });
    r.unwrap_or_else(|hr| hr)
}

unsafe extern "system" fn reset(this: *mut c_void) -> i32 {
    // SAFETY: a client.
    let r = unsafe { self::this::<Client>(this) }.with(|p| {
        if p.stream.playing() {
            return Err(AUDCLNT_E_NOT_STOPPED);
        }
        if p.asked.is_some() {
            return Err(AUDCLNT_E_OUT_OF_ORDER);
        }
        p.stream.reset();
        Ok(())
    });
    r.err().unwrap_or(S_OK)
}

unsafe extern "system" fn set_event_handle(this: *mut c_void, event: HANDLE) -> i32 {
    if event.is_invalid() || event.0.is_null() {
        return E_INVALIDARG;
    }
    let event = event.0 as isize;
    // SAFETY: a client.
    let r = unsafe { self::this::<Client>(this) }.with(|p| {
        let _scope = owner_scope(Owner::Audio);
        p.event = Some(event);
        p.stream.on_period(Some(Box::new(move || {
            // SAFETY: the title's event, which it keeps while the stream plays.
            let _ = unsafe { SetEvent(HANDLE(event as *mut c_void)) };
        })));
        Ok(())
    });
    r.err().unwrap_or(S_OK)
}

unsafe extern "system" fn get_service(this: *mut c_void, iid: *const GUID, out: Out) -> i32 {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a client; the caller's interface ID and out pointer.
    unsafe {
        *out = std::ptr::null_mut();
        let Ok(stream) = self::this::<Client>(this).with(|p| Ok(p.stream.clone())) else { return AUDCLNT_E_NOT_INITIALIZED };
        let iid = *iid;
        let service = |table: *const (), iids: &'static [GUID]| -> *mut c_void {
            let _scope = owner_scope(Owner::Audio);
            add_ref::<Client>(this);
            Box::into_raw(Box::new(Com {
                table,
                refs: AtomicU32::new(1),
                iids,
                inner: Service { owner: this, release_owner: release::<Client>, stream: stream.clone() },
            }))
            .cast()
        };
        *out = if iid == IID_IAUDIO_RENDER_CLIENT {
            service((&raw const RENDER_CLIENT.0).cast(), &[IID_IAUDIO_RENDER_CLIENT])
        } else if iid == IID_IAUDIO_CLOCK {
            service((&raw const CLOCK.0).cast(), &[IID_IAUDIO_CLOCK])
        } else if iid == IID_ISIMPLE_AUDIO_VOLUME {
            service((&raw const SIMPLE_VOLUME.0).cast(), &[IID_ISIMPLE_AUDIO_VOLUME])
        } else if iid == IID_IAUDIO_STREAM_VOLUME {
            service((&raw const STREAM_VOLUME.0).cast(), &[IID_IAUDIO_STREAM_VOLUME])
        } else {
            return refused("IAudioClient::GetService", &iid);
        };
    }
    S_OK
}

unsafe extern "system" fn is_offload_capable(_: *mut c_void, _category: u32, out: *mut i32) -> i32 {
    answer!(out, Ok::<i32, i32>(0))
}

unsafe extern "system" fn set_client_properties(_: *mut c_void, properties: *const c_void) -> i32 {
    if properties.is_null() { E_POINTER } else { S_OK }
}

unsafe extern "system" fn buffer_size_limits(_: *mut c_void, format: *const u8, _event: i32, min: *mut i64, max: *mut i64) -> i32 {
    if format.is_null() || min.is_null() || max.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's out pointers.
    unsafe {
        *min = 2 * PERIOD;
        *max = 20_000_000;
    }
    S_OK
}

unsafe extern "system" fn shared_mode_engine_period(
    _: *mut c_void,
    format: *const u8,
    default: *mut u32,
    fundamental: *mut u32,
    min: *mut u32,
    max: *mut u32,
) -> i32 {
    if [default, fundamental, min, max].iter().any(|p| p.is_null()) {
        return E_POINTER;
    }
    // SAFETY: the caller's format.
    let Some(format) = (unsafe { read_format(format) }) else { return AUDCLNT_E_UNSUPPORTED_FORMAT };
    let frames = |hns: i64| frames_of(hns, format.rate);
    // SAFETY: the caller's out pointers.
    unsafe {
        *default = frames(PERIOD);
        *fundamental = frames(PERIOD);
        *min = frames(PERIOD);
        *max = frames(PERIOD);
    }
    S_OK
}

unsafe extern "system" fn current_shared_mode_engine_period(_: *mut c_void, format: *mut *mut c_void, period: *mut u32) -> i32 {
    if format.is_null() || period.is_null() {
        return E_POINTER;
    }
    let p = task_mem(&Format::MIX.to_wave());
    // SAFETY: the caller's out pointers.
    unsafe {
        *format = p;
        *period = PERIOD_FRAMES;
    }
    if p.is_null() { E_OUTOFMEMORY } else { S_OK }
}

/// A stream's service: it keeps the object that gave it (a client, or a spatial stream) alive, and
/// plays through its stream.
struct Service {
    owner: *mut c_void,
    release_owner: unsafe extern "system" fn(*mut c_void) -> u32,
    stream: Arc<Stream>,
}

impl Drop for Service {
    fn drop(&mut self) {
        // SAFETY: the reference taken on the owner when the service was made.
        unsafe { (self.release_owner)(self.owner) };
    }
}

static RENDER_CLIENT: Table<5> = Table([
    query::<Service> as *const (),
    add_ref::<Service> as *const (),
    release::<Service> as *const (),
    get_buffer as *const (),
    release_buffer as *const (),
]);

unsafe extern "system" fn get_buffer(this: *mut c_void, frames: u32, out: *mut *mut u8) -> i32 {
    // SAFETY: a render client.
    let client = unsafe { self::this::<Client>(self::this::<Service>(this).owner) };
    answer!(
        out,
        client.with(|p| {
            if p.asked.is_some() {
                return Err(AUDCLNT_E_OUT_OF_ORDER);
            }
            if frames as usize > (p.size as usize).saturating_sub(p.stream.queued()) {
                return Err(AUDCLNT_E_BUFFER_TOO_LARGE);
            }
            if frames == 0 {
                return Ok(std::ptr::null_mut());
            }
            p.asked = Some(frames);
            Ok(p.buffer.as_mut_ptr())
        })
    )
}

unsafe extern "system" fn release_buffer(this: *mut c_void, frames: u32, flags: u32) -> i32 {
    // SAFETY: a render client.
    let client = unsafe { self::this::<Client>(self::this::<Service>(this).owner) };
    let r = client.with(|p| {
        let asked = p.asked.unwrap_or(0);
        if frames > asked {
            return Err(AUDCLNT_E_INVALID_SIZE);
        }
        p.asked = None;
        if flags & BUFFER_SILENT != 0 {
            p.stream.write_silence(frames as usize);
        } else {
            p.stream.write(&p.buffer[..frames as usize * p.stream.format().frame_bytes()]);
        }
        Ok(())
    });
    r.err().unwrap_or(S_OK)
}

/// `IAudioClock2`: the device position is the stream's, as the device plays at its rate.
static CLOCK2: Table<4> =
    Table([query::<Service> as *const (), add_ref::<Service> as *const (), release::<Service> as *const (), clock_position as *const ()]);

static CLOCK: Table<6> = Table([
    query::<Service> as *const (),
    add_ref::<Service> as *const (),
    release::<Service> as *const (),
    clock_frequency as *const (),
    clock_position as *const (),
    clock_characteristics as *const (),
]);

unsafe extern "system" fn clock_frequency(this: *mut c_void, out: *mut u64) -> i32 {
    // SAFETY: a clock.
    answer!(out, Ok::<u64, i32>(u64::from(unsafe { self::this::<Service>(this) }.stream.format().rate)))
}

unsafe extern "system" fn clock_position(this: *mut c_void, position: *mut u64, qpc: *mut u64) -> i32 {
    if position.is_null() {
        return E_POINTER;
    }
    // SAFETY: a clock, and the caller's out pointers.
    unsafe {
        *position = self::this::<Service>(this).stream.played();
        if !qpc.is_null() {
            let mut now = 0i64;
            let _ = windows::Win32::System::Performance::QueryPerformanceCounter(&mut now);
            let mut frequency = 0i64;
            let _ = windows::Win32::System::Performance::QueryPerformanceFrequency(&mut frequency);
            *qpc = (now as u128 * 10_000_000 / frequency.max(1) as u128) as u64;
        }
    }
    S_OK
}

unsafe extern "system" fn clock_characteristics(_: *mut c_void, out: *mut u32) -> i32 {
    answer!(out, Ok::<u32, i32>(0))
}

static SIMPLE_VOLUME: Table<7> = Table([
    query::<Service> as *const (),
    add_ref::<Service> as *const (),
    release::<Service> as *const (),
    set_master_volume as *const (),
    master_volume as *const (),
    set_mute as *const (),
    mute as *const (),
]);

unsafe extern "system" fn set_master_volume(this: *mut c_void, level: f32, _context: *const GUID) -> i32 {
    if !(0.0..=1.0).contains(&level) {
        return E_INVALIDARG;
    }
    // SAFETY: a volume.
    unsafe { self::this::<Service>(this) }.stream.set_volume(level);
    S_OK
}

unsafe extern "system" fn master_volume(this: *mut c_void, out: *mut f32) -> i32 {
    // SAFETY: a volume.
    answer!(out, Ok::<f32, i32>(unsafe { self::this::<Service>(this) }.stream.volume()))
}

unsafe extern "system" fn set_mute(this: *mut c_void, mute: i32, _context: *const GUID) -> i32 {
    // SAFETY: a volume.
    unsafe { self::this::<Service>(this) }.stream.set_muted(mute != 0);
    S_OK
}

unsafe extern "system" fn mute(this: *mut c_void, out: *mut i32) -> i32 {
    // SAFETY: a volume.
    answer!(out, Ok::<i32, i32>(i32::from(unsafe { self::this::<Service>(this) }.stream.muted())))
}

static STREAM_VOLUME: Table<8> = Table([
    query::<Service> as *const (),
    add_ref::<Service> as *const (),
    release::<Service> as *const (),
    channel_count as *const (),
    set_channel_volume as *const (),
    channel_volume as *const (),
    set_all_volumes as *const (),
    all_volumes as *const (),
]);

unsafe extern "system" fn channel_count(this: *mut c_void, out: *mut u32) -> i32 {
    // SAFETY: a volume.
    answer!(out, Ok::<u32, i32>(u32::from(unsafe { self::this::<Service>(this) }.stream.format().channels)))
}

unsafe extern "system" fn set_channel_volume(this: *mut c_void, channel: u32, level: f32) -> i32 {
    // SAFETY: a volume.
    let stream = &unsafe { self::this::<Service>(this) }.stream;
    let mut gains = stream.channel_volumes();
    let Some(gain) = gains.get_mut(channel as usize).filter(|_| (0.0..=1.0).contains(&level)) else { return E_INVALIDARG };
    *gain = level;
    stream.set_channel_volumes(&gains);
    S_OK
}

unsafe extern "system" fn channel_volume(this: *mut c_void, channel: u32, out: *mut f32) -> i32 {
    // SAFETY: a volume.
    let stream = &unsafe { self::this::<Service>(this) }.stream;
    let Some(&gain) = stream.channel_volumes().get(channel as usize) else { return E_INVALIDARG };
    answer!(out, Ok::<f32, i32>(gain))
}

unsafe extern "system" fn set_all_volumes(this: *mut c_void, count: u32, levels: *const f32) -> i32 {
    // SAFETY: a volume.
    let stream = &unsafe { self::this::<Service>(this) }.stream;
    if levels.is_null() {
        return E_POINTER;
    }
    if count != u32::from(stream.format().channels) {
        return E_INVALIDARG;
    }
    // SAFETY: the caller's `count` levels.
    let levels = unsafe { std::slice::from_raw_parts(levels, count as usize) };
    if levels.iter().any(|l| !(0.0..=1.0).contains(l)) {
        return E_INVALIDARG;
    }
    stream.set_channel_volumes(levels);
    S_OK
}

unsafe extern "system" fn all_volumes(this: *mut c_void, count: u32, levels: *mut f32) -> i32 {
    // SAFETY: a volume.
    let stream = &unsafe { self::this::<Service>(this) }.stream;
    if levels.is_null() {
        return E_POINTER;
    }
    if count != u32::from(stream.format().channels) {
        return E_INVALIDARG;
    }
    // SAFETY: the caller's room for `count` levels.
    unsafe { std::slice::from_raw_parts_mut(levels, count as usize) }.copy_from_slice(&stream.channel_volumes());
    S_OK
}

mod spatial;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::mix::Sample;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    /// Method `slot` of the interface `obj`, typed as `F`.
    ///
    /// # Safety
    /// `obj` is one of the endpoint's objects, whose table has the slot, and `F` is its type.
    unsafe fn method<F>(obj: *mut c_void, slot: usize) -> F {
        // SAFETY: as the caller promises.
        unsafe { std::mem::transmute_copy(&*(*(obj as *const *const *const ())).add(slot)) }
    }

    type Get = unsafe extern "system" fn(*mut c_void, Out) -> i32;
    type Release = unsafe extern "system" fn(*mut c_void) -> u32;

    fn release(obj: *mut c_void) -> u32 {
        // SAFETY: one of the endpoint's objects, holding a reference.
        unsafe { method::<Release>(obj, 2)(obj) }
    }

    fn enumerator() -> *mut c_void {
        let mut devices = std::ptr::null_mut();
        // SAFETY: CoCreateInstance's arguments.
        let hr =
            unsafe { co_create_instance(&CLSID_MMDEVICE_ENUMERATOR, std::ptr::null_mut(), 0x17, &IID_IMMDEVICE_ENUMERATOR, &mut devices) };
        assert_eq!(hr, S_OK);
        devices
    }

    #[test]
    fn a_title_stream_plays_through_the_mixer() {
        output::set_mode(output::Mode::Null);
        let devices = enumerator();
        let mut device = std::ptr::null_mut();
        type Default = unsafe extern "system" fn(*mut c_void, u32, u32, Out) -> i32;
        // SAFETY: the enumerator's methods with valid arguments.
        unsafe {
            assert_eq!(method::<Default>(devices, 4)(devices, 1, 0, &mut device), E_NOTFOUND, "no capture device");
            assert_eq!(method::<Default>(devices, 4)(devices, RENDER, 0, &mut device), S_OK);
        }
        let mut client = std::ptr::null_mut();
        type Activate = unsafe extern "system" fn(*mut c_void, *const GUID, u32, *const c_void, Out) -> i32;
        let session_manager = GUID::from_u128(0x77aa99a0_1bd6_484f_8bc7_2c654c9a9b6f);
        // SAFETY: the device's methods with valid arguments.
        unsafe {
            assert_eq!(method::<Activate>(device, 3)(device, &session_manager, 0x17, std::ptr::null(), &mut client), E_NOINTERFACE);
            assert_eq!(method::<Activate>(device, 3)(device, &IID_IAUDIO_CLIENT3, 0x17, std::ptr::null(), &mut client), S_OK);
        }
        let mut mix = std::ptr::null_mut();
        // SAFETY: the client's methods with valid arguments; the formats are freed as a title would.
        unsafe {
            assert_eq!(method::<Get>(client, 8)(client, &mut mix), S_OK);
            assert_eq!(read_format(mix.cast()), Some(Format::MIX));
            windows::Win32::System::Com::CoTaskMemFree(Some(mix));
        }
        type Init = unsafe extern "system" fn(*mut c_void, u32, u32, i64, i64, *const u8, *const GUID) -> i32;
        let format = Format { rate: 48_000, channels: 2, mask: 3, sample: Sample::I16 }.to_wave();
        // SAFETY: as above.
        unsafe {
            let init = method::<Init>(client, 3);
            assert_eq!(init(client, 1, 0, 1_000_000, 0, format.as_ptr(), std::ptr::null()), AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED);
            assert_eq!(init(client, SHARED, EVENT_CALLBACK, 1_000_000, 0, format.as_ptr(), std::ptr::null()), S_OK);
            assert_eq!(
                init(client, SHARED, EVENT_CALLBACK, 1_000_000, 0, format.as_ptr(), std::ptr::null()),
                AUDCLNT_E_ALREADY_INITIALIZED
            );
        }
        type Count = unsafe extern "system" fn(*mut c_void, *mut u32) -> i32;
        let (mut size, mut padding) = (0u32, 0u32);
        let event = unsafe { CreateEventW(None, false, false, None) }.unwrap();
        let (mut render, mut clock) = (std::ptr::null_mut(), std::ptr::null_mut());
        type Service = unsafe extern "system" fn(*mut c_void, *const GUID, Out) -> i32;
        type Plain = unsafe extern "system" fn(*mut c_void) -> i32;
        // SAFETY: as above.
        unsafe {
            assert_eq!(method::<Count>(client, 4)(client, &mut size), S_OK);
            assert_eq!(size, 4800, "100 ms at 48 kHz");
            assert_eq!(method::<Plain>(client, 10)(client), AUDCLNT_E_EVENTHANDLE_NOT_SET);
            type SetEvent = unsafe extern "system" fn(*mut c_void, HANDLE) -> i32;
            assert_eq!(method::<SetEvent>(client, 13)(client, event), S_OK);
            assert_eq!(method::<Service>(client, 14)(client, &IID_IAUDIO_RENDER_CLIENT, &mut render), S_OK);
            assert_eq!(method::<Service>(client, 14)(client, &IID_IAUDIO_CLOCK, &mut clock), S_OK);
        }
        type GetBuffer = unsafe extern "system" fn(*mut c_void, u32, *mut *mut u8) -> i32;
        type ReleaseBuffer = unsafe extern "system" fn(*mut c_void, u32, u32) -> i32;
        let mut data = std::ptr::null_mut();
        // SAFETY: as above; the buffer has room for the 960 frames asked for.
        unsafe {
            assert_eq!(method::<GetBuffer>(render, 3)(render, 4801, &mut data), AUDCLNT_E_BUFFER_TOO_LARGE);
            assert_eq!(method::<GetBuffer>(render, 3)(render, 960, &mut data), S_OK);
            assert_eq!(method::<GetBuffer>(render, 3)(render, 1, &mut data), AUDCLNT_E_OUT_OF_ORDER);
            let samples = std::slice::from_raw_parts_mut(data.cast::<i16>(), 960 * 2);
            samples.fill(8192);
            assert_eq!(method::<ReleaseBuffer>(render, 4)(render, 961, 0), AUDCLNT_E_INVALID_SIZE);
            assert_eq!(method::<ReleaseBuffer>(render, 4)(render, 960, 0), S_OK);
            assert_eq!(method::<Count>(client, 6)(client, &mut padding), S_OK);
            assert_eq!(padding, 960);
            assert_eq!(method::<Plain>(client, 10)(client), S_OK);
            assert_eq!(WaitForSingleObject(event, 2000).0, 0, "a period's event");
        }
        let t = std::time::Instant::now();
        while padding > 0 && t.elapsed() < std::time::Duration::from_secs(3) {
            // SAFETY: as above.
            unsafe { method::<Count>(client, 6)(client, &mut padding) };
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(padding, 0, "the mixer played it");
        let (mut position, mut frequency) = (0u64, 0u64);
        type Clock = unsafe extern "system" fn(*mut c_void, *mut u64, *mut u64) -> i32;
        // SAFETY: as above.
        unsafe {
            assert_eq!(method::<Count>(clock, 3)(clock, (&raw mut frequency).cast()), S_OK);
            assert_eq!(method::<Clock>(clock, 4)(clock, &mut position, std::ptr::null_mut()), S_OK);
            assert_eq!(method::<Plain>(client, 12)(client), AUDCLNT_E_NOT_STOPPED);
            assert_eq!(method::<Plain>(client, 11)(client), S_OK);
            assert_eq!(method::<Plain>(client, 11)(client), S_FALSE);
            assert_eq!(method::<Plain>(client, 12)(client), S_OK);
        }
        assert_eq!((frequency, position), (48_000, 960));
        let opened = mixer().stats.streams.load(Ordering::Relaxed);
        for obj in [clock, render, client, device, devices] {
            release(obj);
        }
        assert!(mixer().has_streams() || opened > 0);
        assert!(mixer().stats.streams.load(Ordering::Relaxed) < opened, "the stream closed with its client");
    }

    #[test]
    fn the_device_names_itself_and_its_format() {
        let devices = enumerator();
        let mut collection = std::ptr::null_mut();
        type Enum = unsafe extern "system" fn(*mut c_void, u32, u32, Out) -> i32;
        type Count = unsafe extern "system" fn(*mut c_void, *mut u32) -> i32;
        type Item = unsafe extern "system" fn(*mut c_void, u32, Out) -> i32;
        let (mut count, mut device, mut store) = (0u32, std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: the objects' methods with valid arguments.
        unsafe {
            assert_eq!(method::<Enum>(devices, 3)(devices, ALL, ACTIVE, &mut collection), S_OK);
            assert_eq!(method::<Count>(collection, 3)(collection, &mut count), S_OK);
            assert_eq!(count, 1);
            assert_eq!(method::<Item>(collection, 4)(collection, 1, &mut device), E_INVALIDARG);
            assert_eq!(method::<Item>(collection, 4)(collection, 0, &mut device), S_OK);
            let mut endpoint = std::ptr::null_mut();
            let mut flow = 9u32;
            let mut back = std::ptr::null_mut();
            type Query = unsafe extern "system" fn(*mut c_void, *const GUID, Out) -> i32;
            assert_eq!(method::<Query>(device, 0)(device, &IID_IMMENDPOINT, &mut endpoint), S_OK);
            assert_ne!(endpoint, device, "its own table");
            assert_eq!(method::<Count>(endpoint, 3)(endpoint, &mut flow), S_OK);
            assert_eq!(flow, RENDER);
            assert_eq!(method::<Query>(endpoint, 0)(endpoint, &IID_IMMDEVICE, &mut back), S_OK);
            assert_eq!(back, device, "one identity");
            release(back);
            release(endpoint);
            type Open = unsafe extern "system" fn(*mut c_void, u32, Out) -> i32;
            assert_eq!(method::<Open>(device, 4)(device, 0, &mut store), S_OK);
        }
        type Value = unsafe extern "system" fn(*mut c_void, *const PropertyKey, *mut PropVariant) -> i32;
        let mut v = PropVariant { vt: 0, reserved: [0; 3], data: [0; 2] };
        // SAFETY: as above; the values are read, then freed as PropVariantClear would.
        unsafe {
            let name = PropertyKey { fmtid: FRIENDLY_NAME.0, pid: FRIENDLY_NAME.1 };
            assert_eq!(method::<Value>(store, 5)(store, &name, &mut v), S_OK);
            assert_eq!(v.vt, 31);
            let p = v.data[0] as *const u16;
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(p, (0..).take_while(|&i| *p.add(i) != 0).count()));
            assert_eq!(text, "XSEmu Core");
            windows::Win32::System::Com::CoTaskMemFree(Some(p.cast()));
            let format = PropertyKey { fmtid: DEVICE_FORMAT.0, pid: DEVICE_FORMAT.1 };
            assert_eq!(method::<Value>(store, 5)(store, &format, &mut v), S_OK);
            assert_eq!((v.vt, v.data[0]), (65, 40));
            assert_eq!(Format::from_wave(std::slice::from_raw_parts(v.data[1] as *const u8, 40)), Some(Format::MIX));
            windows::Win32::System::Com::CoTaskMemFree(Some(v.data[1] as *const c_void));
        }
        for obj in [store, device, collection, devices] {
            release(obj);
        }
    }

    #[test]
    fn other_classes_are_the_pcs() {
        // SAFETY: joins this test thread to the multithreaded apartment.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let global_interface_table = GUID::from_u128(0x00000323_0000_0000_c000_000000000046);
        let mut out = std::ptr::null_mut();
        // SAFETY: CoCreateInstance's arguments.
        let hr = unsafe { co_create_instance(&global_interface_table, std::ptr::null_mut(), 1, &IUNKNOWN, &mut out) };
        assert_eq!(hr, S_OK);
        // SAFETY: the PC's object, released once.
        unsafe { method::<Release>(out, 2)(out) };
    }
}
