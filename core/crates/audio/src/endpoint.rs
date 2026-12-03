//! The title's audio endpoint: the MMDevice API a title reaches through `CoCreateInstance` of
//! `MMDeviceEnumerator`, answered by the Core so the title's streams play through its mixer
//! (`output`). One render device, the Core's, active and default for every role; no capture
//! device. Its `IAudioClient` (up to `IAudioClient3`) takes a shared-mode stream in any PCM or
//! float format, which the mixer converts; `IAudioRenderClient`, `IAudioClock`,
//! `ISimpleAudioVolume` and `IAudioStreamVolume` are its services. Every other class goes to the
//! PC's `CoCreateInstance`. An interface the endpoint doesn't have is refused with
//! `E_NOINTERFACE` and logged once.

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Com::{CoTaskMemAlloc, CoTaskMemFree};
use windows::Win32::System::Threading::SetEvent;
use windows::core::GUID;

use crate::output::mix::{Format, RATE, Stream};
use crate::output::{self, mixer};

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
    fn new<const N: usize>(table: &'static Table<N>, iids: &'static [GUID], inner: T) -> *mut c_void {
        Box::into_raw(Box::new(Com { table: (&raw const table.0).cast(), refs: AtomicU32::new(1), iids, inner })).cast()
    }
}

/// The object an interface pointer of type `T` points at.
///
/// # Safety
/// `this` comes from [`Com::new`] with the same `T` and holds a reference.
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
    let devices = Com::new(&ENUMERATOR, &[IID_IMMDEVICE_ENUMERATOR], ());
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

fn new_device() -> *mut c_void {
    Com::new(&DEVICE, &[IID_IMMDEVICE, IID_IMMENDPOINT], ())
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
    unsafe { *out = Com::new(&COLLECTION, &[IID_IMMDEVICE_COLLECTION], count) };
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

static DEVICE: Table<8> = Table([
    query::<()> as *const (),
    add_ref::<()> as *const (),
    release::<()> as *const (),
    activate as *const (),
    open_property_store as *const (),
    get_id as *const (),
    get_state as *const (),
    get_data_flow as *const (),
]);

unsafe extern "system" fn activate(_: *mut c_void, iid: *const GUID, _context: u32, _params: *const c_void, out: Out) -> i32 {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's interface ID and out pointer.
    unsafe {
        *out = std::ptr::null_mut();
        if [IID_IAUDIO_CLIENT, IID_IAUDIO_CLIENT2, IID_IAUDIO_CLIENT3].contains(&*iid) {
            *out = Com::new(&CLIENT, &[IID_IAUDIO_CLIENT, IID_IAUDIO_CLIENT2, IID_IAUDIO_CLIENT3], Client::default());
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
    unsafe { *out = Com::new(&PROPERTIES, &[IID_IPROPERTY_STORE], ()) };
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

/// `IMMEndpoint::GetDataFlow`, at the slot after `IMMDevice`'s, on the same object.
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

unsafe extern "system" fn initialize(this: *mut c_void, mode: u32, flags: u32, duration: i64, _period: i64, format: *const u8, _session: *const GUID) -> i32 {
    // SAFETY: a client.
    open(unsafe { self::this::<Client>(this) }, mode, flags, duration, format)
}

unsafe extern "system" fn initialize_shared_audio_stream(this: *mut c_void, flags: u32, period: u32, format: *const u8, _session: *const GUID) -> i32 {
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
            add_ref::<Client>(this);
            Box::into_raw(Box::new(Com { table, refs: AtomicU32::new(1), iids, inner: Service { client: this, stream: stream.clone() } }))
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

unsafe extern "system" fn shared_mode_engine_period(_: *mut c_void, format: *const u8, default: *mut u32, fundamental: *mut u32, min: *mut u32, max: *mut u32) -> i32 {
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

/// A client's service: it keeps the client alive, and plays through its stream.
struct Service {
    client: *mut c_void,
    stream: Arc<Stream>,
}

impl Drop for Service {
    fn drop(&mut self) {
        // SAFETY: the reference `get_service` took.
        unsafe { release::<Client>(self.client) };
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
    let client = unsafe { self::this::<Client>(self::this::<Service>(this).client) };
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
    let client = unsafe { self::this::<Client>(self::this::<Service>(this).client) };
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

/// The volume a muted stream remembers, kept apart from what it plays at.
static MUTED: Mutex<Vec<(usize, f32)>> = Mutex::new(Vec::new());

fn key(stream: &Arc<Stream>) -> usize {
    Arc::as_ptr(stream) as usize
}

unsafe extern "system" fn set_master_volume(this: *mut c_void, level: f32, _context: *const GUID) -> i32 {
    if !(0.0..=1.0).contains(&level) {
        return E_INVALIDARG;
    }
    // SAFETY: a volume.
    let stream = &unsafe { self::this::<Service>(this) }.stream;
    let mut muted = MUTED.lock().unwrap_or_else(|e| e.into_inner());
    match muted.iter_mut().find(|(k, _)| *k == key(stream)) {
        Some((_, kept)) => *kept = level,
        None => stream.set_volume(level),
    }
    S_OK
}

unsafe extern "system" fn master_volume(this: *mut c_void, out: *mut f32) -> i32 {
    // SAFETY: a volume.
    let stream = &unsafe { self::this::<Service>(this) }.stream;
    let muted = MUTED.lock().unwrap_or_else(|e| e.into_inner());
    answer!(out, Ok::<f32, i32>(muted.iter().find(|(k, _)| *k == key(stream)).map_or_else(|| stream.volume(), |m| m.1)))
}

unsafe extern "system" fn set_mute(this: *mut c_void, mute: i32, _context: *const GUID) -> i32 {
    // SAFETY: a volume.
    let stream = &unsafe { self::this::<Service>(this) }.stream;
    let mut muted = MUTED.lock().unwrap_or_else(|e| e.into_inner());
    let at = muted.iter().position(|(k, _)| *k == key(stream));
    match (mute != 0, at) {
        (true, None) => {
            muted.push((key(stream), stream.volume()));
            stream.set_volume(0.0);
        }
        (false, Some(i)) => stream.set_volume(muted.swap_remove(i).1),
        _ => {}
    }
    S_OK
}

unsafe extern "system" fn mute(this: *mut c_void, out: *mut i32) -> i32 {
    // SAFETY: a volume.
    let stream = &unsafe { self::this::<Service>(this) }.stream;
    let muted = MUTED.lock().unwrap_or_else(|e| e.into_inner());
    answer!(out, Ok::<i32, i32>(i32::from(muted.iter().any(|(k, _)| *k == key(stream)))))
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

/// Channel volumes set one by one move the whole stream: the mixer has one volume per stream.
unsafe extern "system" fn set_channel_volume(this: *mut c_void, channel: u32, level: f32) -> i32 {
    // SAFETY: a volume.
    let stream = &unsafe { self::this::<Service>(this) }.stream;
    if channel >= u32::from(stream.format().channels) || !(0.0..=1.0).contains(&level) {
        return E_INVALIDARG;
    }
    stream.set_volume(level);
    S_OK
}

unsafe extern "system" fn channel_volume(this: *mut c_void, channel: u32, out: *mut f32) -> i32 {
    // SAFETY: a volume.
    let stream = &unsafe { self::this::<Service>(this) }.stream;
    if channel >= u32::from(stream.format().channels) {
        return E_INVALIDARG;
    }
    answer!(out, Ok::<f32, i32>(stream.volume()))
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
    stream.set_volume(levels.iter().copied().fold(0.0, f32::max));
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
    unsafe { std::slice::from_raw_parts_mut(levels, count as usize) }.fill(stream.volume());
    S_OK
}
