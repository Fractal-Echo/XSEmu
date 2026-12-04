//! The COM surface of spatial sound (`crate::spatial`): the `ISpatialAudioClient` (and
//! `ISpatialAudioClient2`) the endpoint's device activates, its format enumerator, its render
//! streams (plain and HRTF) with `IAudioClock`, `IAudioClock2` and `IAudioStreamVolume` as
//! services, and their objects. Each method's first call and every stream's activation are
//! logged; a slot past the end of a table logs its interface and slot and fails with `E_NOTIMPL`.

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
use windows::Win32::System::Threading::{GetCurrentProcess, SetEvent};
use windows::core::GUID;

use super::{
    CLOCK, CLOCK2, Com, E_INVALIDARG, E_POINTER, IID_IAUDIO_CLOCK, IID_IAUDIO_CLOCK2, IID_IAUDIO_STREAM_VOLUME, Out, PropVariant, S_FALSE,
    S_OK, STREAM_VOLUME, Service, Table, add_ref, query, read_format, refused, release,
};
use crate::output::{self, mixer};
use crate::spatial::{self as model, Object, Params, SpatialStream};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

pub(super) const IID_ISPATIAL_AUDIO_CLIENT: GUID = GUID::from_u128(0xbbf8e066_aaaa_49be_9a4d_fd2a858ea27f);
const IID_ISPATIAL_AUDIO_CLIENT2: GUID = GUID::from_u128(0xcaabe452_a66a_4bee_a93e_e320463f6a53);
const IID_IAUDIO_FORMAT_ENUMERATOR: GUID = GUID::from_u128(0xdcdaa858_895a_4a22_a5eb_67bda506096d);
const IID_STREAM_BASE: GUID = GUID::from_u128(0xfeaaf403_c1d8_450d_aa05_e0ccee7502a8);
const IID_STREAM: GUID = GUID::from_u128(0xbab5f473_b423_477b_85f5_b5a332a04153);
const IID_STREAM_HRTF: GUID = GUID::from_u128(0xe08deef9_5363_406e_9fdc_080ee247bbe0);
const IID_STREAM_METADATA: GUID = GUID::from_u128(0xbbc9c907_48d5_4a2e_a0c7_f7f0d67c1fb1);
const IID_OBJECT_BASE: GUID = GUID::from_u128(0xcce0b8f2_8d4d_4efb_a8cf_3d6ecf1c30e0);
const IID_OBJECT: GUID = GUID::from_u128(0xdde28967_521b_46e5_8f00_bd6f2bc8ab1d);
const IID_OBJECT_HRTF: GUID = GUID::from_u128(0xd7436ade_1978_4e14_aba0_555bd8eb83b4);

const E_NOTIMPL: i32 = 0x8000_4001_u32 as i32;
const VT_BLOB: u16 = 65;
/// Slots each table has past its interface's last method, which log and fail.
const SPARE: usize = 4;

/// Logs the first call of a method.
macro_rules! first {
    ($name:literal) => {{
        static SEEN: AtomicBool = AtomicBool::new(false);
        if !SEEN.swap(true, Ordering::Relaxed) {
            eprintln!(concat!("xsemu-core: audio spatial: first call of ", $name));
        }
    }};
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

fn hresult(r: Result<(), i32>) -> i32 {
    r.err().unwrap_or(S_OK)
}

const INTERFACES: [&str; 6] = [
    "ISpatialAudioClient2",
    "IAudioFormatEnumerator",
    "ISpatialAudioObjectRenderStream",
    "ISpatialAudioObjectRenderStreamForHrtf",
    "ISpatialAudioObject",
    "ISpatialAudioObjectForHrtf",
];

/// A slot past the end of interface `I`'s table: logged once, and refused.
unsafe extern "system" fn spare<const I: usize, const S: usize>(_: *mut c_void) -> i32 {
    static SEEN: Mutex<Option<HashSet<(usize, usize)>>> = Mutex::new(None);
    if SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert((I, S)) {
        eprintln!("xsemu-core: audio spatial: {} slot {S} called, past its last method (E_NOTIMPL)", INTERFACES[I]);
    }
    E_NOTIMPL
}

/// The device was asked for `ISpatialAudioClient`, with these activation parameters.
pub(super) fn activated(params: *const PropVariant) {
    first!("IMMDevice::Activate(ISpatialAudioClient)");
    if !params.is_null() {
        // SAFETY: the caller's PROPVARIANT.
        let vt = unsafe { (*params).vt };
        eprintln!("xsemu-core: audio spatial: ISpatialAudioClient activated with a PROPVARIANT of type {vt}, which is ignored");
    }
}

pub(super) fn new_client() -> *mut c_void {
    Com::create(&CLIENT, &[IID_ISPATIAL_AUDIO_CLIENT, IID_ISPATIAL_AUDIO_CLIENT2], ())
}

static CLIENT: Table<{ 13 + SPARE }> = Table([
    query::<()> as *const (),
    add_ref::<()> as *const (),
    release::<()> as *const (),
    static_object_position as *const (),
    native_static_object_type_mask as *const (),
    max_dynamic_object_count as *const (),
    supported_formats as *const (),
    max_frame_count as *const (),
    is_object_format_supported as *const (),
    is_stream_available as *const (),
    activate_stream as *const (),
    is_offload_capable as *const (),
    max_frame_count_for_category as *const (),
    spare::<0, 13> as *const (),
    spare::<0, 14> as *const (),
    spare::<0, 15> as *const (),
    spare::<0, 16> as *const (),
]);

unsafe extern "system" fn static_object_position(_: *mut c_void, kind: u32, x: *mut f32, y: *mut f32, z: *mut f32) -> i32 {
    first!("ISpatialAudioClient::GetStaticObjectPosition");
    if x.is_null() || y.is_null() || z.is_null() {
        return E_POINTER;
    }
    let Some([px, py, pz]) = model::static_position(kind) else { return E_INVALIDARG };
    // SAFETY: the caller's out pointers.
    unsafe {
        *x = px;
        *y = py;
        *z = pz;
    }
    S_OK
}

unsafe extern "system" fn native_static_object_type_mask(_: *mut c_void, out: *mut u32) -> i32 {
    first!("ISpatialAudioClient::GetNativeStaticObjectTypeMask");
    answer!(out, Ok::<u32, i32>(model::NATIVE_STATIC))
}

unsafe extern "system" fn max_dynamic_object_count(_: *mut c_void, out: *mut u32) -> i32 {
    first!("ISpatialAudioClient::GetMaxDynamicObjectCount");
    answer!(out, Ok::<u32, i32>(model::MAX_DYNAMIC))
}

unsafe extern "system" fn supported_formats(_: *mut c_void, out: Out) -> i32 {
    first!("ISpatialAudioClient::GetSupportedAudioObjectFormatEnumerator");
    answer!(out, Ok::<*mut c_void, i32>(Com::create(&FORMATS, &[IID_IAUDIO_FORMAT_ENUMERATOR], model::object_format_wave())))
}

/// An object format the title gave: one the objects can be in, or why not.
///
/// # Safety
/// `format` is null or a readable `WAVEFORMATEX`.
unsafe fn object_format(format: *const u8) -> Result<crate::output::mix::Format, i32> {
    if format.is_null() {
        return Err(E_POINTER);
    }
    // SAFETY: as the caller promises.
    match unsafe { read_format(format) } {
        Some(f) if model::object_format_supported(&f) => Ok(f),
        _ => Err(model::AUDCLNT_E_UNSUPPORTED_FORMAT),
    }
}

unsafe extern "system" fn max_frame_count(_: *mut c_void, format: *const u8, out: *mut u32) -> i32 {
    first!("ISpatialAudioClient::GetMaxFrameCount");
    // SAFETY: the caller's format.
    answer!(out, unsafe { object_format(format) }.map(|f| model::frames_per_pass(f.rate)))
}

unsafe extern "system" fn is_object_format_supported(_: *mut c_void, format: *const u8) -> i32 {
    first!("ISpatialAudioClient::IsAudioObjectFormatSupported");
    // SAFETY: the caller's format.
    hresult(unsafe { object_format(format) }.map(drop))
}

unsafe extern "system" fn is_stream_available(_: *mut c_void, iid: *const GUID, _info: *const PropVariant) -> i32 {
    first!("ISpatialAudioClient::IsSpatialAudioStreamAvailable");
    if iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's interface ID.
    if [IID_STREAM, IID_STREAM_HRTF].contains(unsafe { &*iid }) { S_OK } else { model::SPTLAUDCLNT_E_STREAM_NOT_AVAILABLE }
}

unsafe extern "system" fn is_offload_capable(_: *mut c_void, _category: u32, out: *mut i32) -> i32 {
    first!("ISpatialAudioClient2::IsOffloadCapable");
    answer!(out, Ok::<i32, i32>(0))
}

unsafe extern "system" fn max_frame_count_for_category(
    _: *mut c_void,
    _category: u32,
    _offload: i32,
    format: *const u8,
    out: *mut u32,
) -> i32 {
    first!("ISpatialAudioClient2::GetMaxFrameCountForCategory");
    // SAFETY: the caller's format.
    answer!(out, unsafe { object_format(format) }.map(|f| model::frames_per_pass(f.rate)))
}

/// `SpatialAudioObjectRenderStreamActivationParams` (packed: 40 bytes, 44 for its second
/// version with options) or `SpatialAudioHrtfActivationParams` (72, and 76), as far as the
/// Core reads them.
struct Activation {
    format: *const u8,
    statics: u32,
    min_dynamic: u32,
    max_dynamic: u32,
    category: u32,
    event: u64,
    notify: u64,
    options: Option<u32>,
}

impl Activation {
    fn parse(blob: &[u8], hrtf: bool) -> Option<Activation> {
        let u32_at = |at: usize| blob.get(at..at + 4).map(|v| u32::from_le_bytes([v[0], v[1], v[2], v[3]]));
        let u64_at = |at: usize| blob.get(at..at + 8).map(|v| u64::from_le_bytes(v.try_into().unwrap_or_default()));
        let options_at = if hrtf { 72 } else { 40 };
        Some(Activation {
            format: u64_at(0)? as usize as *const u8,
            statics: u32_at(8)?,
            min_dynamic: u32_at(12)?,
            max_dynamic: u32_at(16)?,
            category: u32_at(20)?,
            event: u64_at(24)?,
            notify: u64_at(32)?,
            options: if hrtf && blob.len() < 72 { return None } else { u32_at(options_at) },
        })
    }
}

unsafe extern "system" fn activate_stream(_: *mut c_void, params: *const PropVariant, iid: *const GUID, out: Out) -> i32 {
    first!("ISpatialAudioClient::ActivateSpatialAudioStream");
    if params.is_null() || iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's interface ID, PROPVARIANT and out pointer.
    let (iid, params) = unsafe {
        *out = std::ptr::null_mut();
        (*iid, &*params)
    };
    let hrtf = match iid {
        IID_STREAM => false,
        IID_STREAM_HRTF => true,
        IID_STREAM_METADATA => {
            eprintln!(
                "xsemu-core: audio spatial: a metadata stream was asked for; there is no metadata format (SPTLAUDCLNT_E_STREAM_NOT_AVAILABLE)"
            );
            return model::SPTLAUDCLNT_E_STREAM_NOT_AVAILABLE;
        }
        _ => return refused("ISpatialAudioClient::ActivateSpatialAudioStream", &iid),
    };
    let (size, data) = (params.data[0] as u32 as usize, params.data[1] as usize as *const u8);
    if params.vt != VT_BLOB || data.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the blob the title describes.
    let blob = unsafe { std::slice::from_raw_parts(data, size) };
    let Some(a) = Activation::parse(blob, hrtf) else { return E_INVALIDARG };
    // SAFETY: the format the title's parameters point at.
    let format = unsafe { read_format(a.format) };
    eprintln!(
        "xsemu-core: audio spatial: {} activated with {size} bytes: objects {format:?}, static channels {:#x}, dynamic objects {} to {}, category {}, event {}, notify {}, options {:?}",
        if hrtf { "ISpatialAudioObjectRenderStreamForHrtf" } else { "ISpatialAudioObjectRenderStream" },
        a.statics,
        a.min_dynamic,
        a.max_dynamic,
        a.category,
        if a.event == 0 { "none" } else { "set" },
        if a.notify == 0 { "none" } else { "set" },
        a.options,
    );
    if a.format.is_null() {
        return E_INVALIDARG;
    }
    let Some(format) = format else { return model::AUDCLNT_E_UNSUPPORTED_FORMAT };
    output::start();
    let stream =
        match SpatialStream::open(mixer(), Params { format, statics: a.statics, min_dynamic: a.min_dynamic, max_dynamic: a.max_dynamic }) {
            Ok(s) => s,
            Err(hr) => {
                eprintln!("xsemu-core: audio spatial: the stream is refused ({hr:#010x})");
                return hr;
            }
        };
    if a.event != 0 {
        let event = match Event::duplicate(a.event) {
            Ok(e) => e,
            Err(hr) => {
                eprintln!("xsemu-core: audio spatial: the stream's event couldn't be duplicated ({hr:#010x})");
                return hr;
            }
        };
        let _scope = owner_scope(Owner::Audio);
        stream.set_event(Some(Arc::new(move || event.set())));
    }
    let (table, iids): (*const (), &'static [GUID]) = if hrtf {
        ((&raw const STREAM_HRTF.0).cast(), &[IID_STREAM_BASE, IID_STREAM_HRTF])
    } else {
        ((&raw const STREAM.0).cast(), &[IID_STREAM_BASE, IID_STREAM])
    };
    let _scope = owner_scope(Owner::Audio);
    let object = Box::into_raw(Box::new(Com { table, refs: AtomicU32::new(1), iids, inner: StreamCom { stream, hrtf } }));
    // SAFETY: the caller's out pointer.
    unsafe { *out = object.cast() };
    S_OK
}

/// The stream's own handle to the title's event, so the title may close the one it gave.
struct Event(isize);

impl Event {
    fn duplicate(handle: u64) -> Result<Event, i32> {
        let mut own = HANDLE::default();
        // SAFETY: duplicates a handle of this process into this process.
        unsafe {
            let process = GetCurrentProcess();
            DuplicateHandle(process, HANDLE(handle as usize as *mut c_void), process, &mut own, 0, false, DUPLICATE_SAME_ACCESS)
        }
        .map_err(|e| e.code().0)?;
        Ok(Event(own.0 as isize))
    }

    fn set(&self) {
        // SAFETY: the stream's own handle, open until this is dropped.
        let _ = unsafe { SetEvent(HANDLE(self.0 as *mut c_void)) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the stream's own handle, closed once.
        let _ = unsafe { CloseHandle(HANDLE(self.0 as *mut c_void)) };
    }
}

static FORMATS: Table<{ 5 + SPARE }> = Table([
    query::<[u8; 18]> as *const (),
    add_ref::<[u8; 18]> as *const (),
    release::<[u8; 18]> as *const (),
    format_count as *const (),
    format_at as *const (),
    spare::<1, 5> as *const (),
    spare::<1, 6> as *const (),
    spare::<1, 7> as *const (),
    spare::<1, 8> as *const (),
]);

unsafe extern "system" fn format_count(_: *mut c_void, out: *mut u32) -> i32 {
    first!("IAudioFormatEnumerator::GetCount");
    answer!(out, Ok::<u32, i32>(1))
}

/// The enumerator's one format, which it owns: the pointer is good while the enumerator is.
unsafe extern "system" fn format_at(this: *mut c_void, index: u32, out: *mut *const u8) -> i32 {
    first!("IAudioFormatEnumerator::GetFormat");
    // SAFETY: an enumerator.
    let wave = unsafe { super::this::<[u8; 18]>(this) };
    answer!(out, if index == 0 { Ok(wave.as_ptr()) } else { Err(E_INVALIDARG) })
}

/// A spatial stream the title holds.
struct StreamCom {
    stream: Arc<SpatialStream>,
    hrtf: bool,
}

impl Drop for StreamCom {
    fn drop(&mut self) {
        self.stream.stop();
        self.stream.set_event(None);
    }
}

/// The stream an interface pointer of a spatial stream belongs to.
///
/// # Safety
/// `this` is a spatial stream holding a reference.
unsafe fn stream<'a>(this: *mut c_void) -> &'a SpatialStream {
    // SAFETY: as the caller promises.
    unsafe { &super::this::<StreamCom>(this).stream }
}

macro_rules! stream_table {
    ($name:ident, $i:literal, $activate:expr) => {
        static $name: Table<{ 11 + SPARE }> = Table([
            query::<StreamCom> as *const (),
            add_ref::<StreamCom> as *const (),
            release::<StreamCom> as *const (),
            available_dynamic as *const (),
            stream_service as *const (),
            stream_start as *const (),
            stream_stop as *const (),
            stream_reset as *const (),
            begin as *const (),
            end as *const (),
            $activate as *const (),
            spare::<$i, 11> as *const (),
            spare::<$i, 12> as *const (),
            spare::<$i, 13> as *const (),
            spare::<$i, 14> as *const (),
        ]);
    };
}

stream_table!(STREAM, 2, activate_object);
stream_table!(STREAM_HRTF, 3, activate_object);

unsafe extern "system" fn available_dynamic(this: *mut c_void, out: *mut u32) -> i32 {
    first!("ISpatialAudioObjectRenderStream::GetAvailableDynamicObjectCount");
    // SAFETY: a stream.
    answer!(out, Ok::<u32, i32>(unsafe { stream(this) }.available_dynamic()))
}

unsafe extern "system" fn stream_service(this: *mut c_void, iid: *const GUID, out: Out) -> i32 {
    first!("ISpatialAudioObjectRenderStream::GetService");
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a stream; the caller's interface ID and out pointer.
    unsafe {
        *out = std::ptr::null_mut();
        let iid = *iid;
        let (table, iids): (*const (), &'static [GUID]) = match iid {
            IID_IAUDIO_CLOCK => ((&raw const CLOCK.0).cast(), &[IID_IAUDIO_CLOCK]),
            IID_IAUDIO_CLOCK2 => ((&raw const CLOCK2.0).cast(), &[IID_IAUDIO_CLOCK2]),
            IID_IAUDIO_STREAM_VOLUME => ((&raw const STREAM_VOLUME.0).cast(), &[IID_IAUDIO_STREAM_VOLUME]),
            _ => return refused("ISpatialAudioObjectRenderStream::GetService", &iid),
        };
        let _scope = owner_scope(Owner::Audio);
        add_ref::<StreamCom>(this);
        let service = Service { owner: this, release_owner: release::<StreamCom>, stream: stream(this).out().clone() };
        *out = Box::into_raw(Box::new(Com { table, refs: AtomicU32::new(1), iids, inner: service })).cast();
    }
    S_OK
}

unsafe extern "system" fn stream_start(this: *mut c_void) -> i32 {
    first!("ISpatialAudioObjectRenderStream::Start");
    // SAFETY: a stream.
    hresult(unsafe { stream(this) }.start())
}

unsafe extern "system" fn stream_stop(this: *mut c_void) -> i32 {
    first!("ISpatialAudioObjectRenderStream::Stop");
    // SAFETY: a stream.
    if unsafe { stream(this) }.stop() { S_OK } else { S_FALSE }
}

unsafe extern "system" fn stream_reset(this: *mut c_void) -> i32 {
    first!("ISpatialAudioObjectRenderStream::Reset");
    // SAFETY: a stream.
    hresult(unsafe { stream(this) }.reset())
}

unsafe extern "system" fn begin(this: *mut c_void, available: *mut u32, frames: *mut u32) -> i32 {
    first!("ISpatialAudioObjectRenderStream::BeginUpdatingAudioObjects");
    if available.is_null() || frames.is_null() {
        return E_POINTER;
    }
    // SAFETY: a stream.
    match unsafe { stream(this) }.begin() {
        Ok((a, f)) => {
            // SAFETY: the caller's out pointers.
            unsafe {
                *available = a;
                *frames = f;
            }
            S_OK
        }
        Err(hr) => hr,
    }
}

unsafe extern "system" fn end(this: *mut c_void) -> i32 {
    first!("ISpatialAudioObjectRenderStream::EndUpdatingAudioObjects");
    // SAFETY: a stream.
    hresult(unsafe { stream(this) }.end())
}

/// `ActivateSpatialAudioObject`, or `ActivateSpatialAudioObjectForHrtf` on an HRTF stream.
unsafe extern "system" fn activate_object(this: *mut c_void, kind: u32, out: Out) -> i32 {
    first!("ISpatialAudioObjectRenderStream::ActivateSpatialAudioObject");
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: a stream, and the caller's out pointer.
    unsafe {
        *out = std::ptr::null_mut();
        let owner = super::this::<StreamCom>(this);
        let object = match owner.stream.activate(kind) {
            Ok(o) => o,
            Err(hr) => return hr,
        };
        let (table, iids): (*const (), &'static [GUID]) = if owner.hrtf {
            ((&raw const OBJECT_HRTF.0).cast(), &[IID_OBJECT_BASE, IID_OBJECT_HRTF])
        } else {
            ((&raw const OBJECT.0).cast(), &[IID_OBJECT_BASE, IID_OBJECT])
        };
        let _scope = owner_scope(Owner::Audio);
        let inner = ObjectCom { stream: owner.stream.clone(), object };
        *out = Box::into_raw(Box::new(Com { table, refs: AtomicU32::new(1), iids, inner })).cast();
    }
    S_OK
}

/// An object the title holds; letting go of it frees its place in the stream.
struct ObjectCom {
    stream: Arc<SpatialStream>,
    object: Arc<Object>,
}

impl Drop for ObjectCom {
    fn drop(&mut self) {
        self.stream.release(&self.object);
    }
}

/// The object an interface pointer of an object belongs to.
///
/// # Safety
/// `this` is an object holding a reference.
unsafe fn object<'a>(this: *mut c_void) -> &'a ObjectCom {
    // SAFETY: as the caller promises.
    unsafe { super::this::<ObjectCom>(this) }
}

static OBJECT: Table<{ 9 + SPARE }> = Table([
    query::<ObjectCom> as *const (),
    add_ref::<ObjectCom> as *const (),
    release::<ObjectCom> as *const (),
    get_buffer as *const (),
    set_end_of_stream as *const (),
    is_active as *const (),
    object_type as *const (),
    set_position as *const (),
    set_volume as *const (),
    spare::<4, 9> as *const (),
    spare::<4, 10> as *const (),
    spare::<4, 11> as *const (),
    spare::<4, 12> as *const (),
]);

static OBJECT_HRTF: Table<{ 13 + SPARE }> = Table([
    query::<ObjectCom> as *const (),
    add_ref::<ObjectCom> as *const (),
    release::<ObjectCom> as *const (),
    get_buffer as *const (),
    set_end_of_stream as *const (),
    is_active as *const (),
    object_type as *const (),
    set_position as *const (),
    set_gain as *const (),
    set_orientation as *const (),
    set_environment as *const (),
    set_distance_decay as *const (),
    set_directivity as *const (),
    spare::<5, 13> as *const (),
    spare::<5, 14> as *const (),
    spare::<5, 15> as *const (),
    spare::<5, 16> as *const (),
]);

unsafe extern "system" fn get_buffer(this: *mut c_void, buffer: *mut *mut u8, length: *mut u32) -> i32 {
    first!("ISpatialAudioObject::GetBuffer");
    if buffer.is_null() || length.is_null() {
        return E_POINTER;
    }
    // SAFETY: an object.
    let o = unsafe { object(this) };
    match o.stream.buffer(&o.object) {
        Ok((p, len)) => {
            // SAFETY: the caller's out pointers.
            unsafe {
                *buffer = p;
                *length = len;
            }
            S_OK
        }
        Err(hr) => hr,
    }
}

unsafe extern "system" fn set_end_of_stream(this: *mut c_void, frames: u32) -> i32 {
    first!("ISpatialAudioObject::SetEndOfStream");
    // SAFETY: an object.
    let o = unsafe { object(this) };
    hresult(o.stream.end_of_stream(&o.object, frames))
}

unsafe extern "system" fn is_active(this: *mut c_void, out: *mut i32) -> i32 {
    first!("ISpatialAudioObject::IsActive");
    // SAFETY: an object.
    answer!(out, Ok::<i32, i32>(i32::from(unsafe { object(this) }.object.is_active())))
}

unsafe extern "system" fn object_type(this: *mut c_void, out: *mut u32) -> i32 {
    first!("ISpatialAudioObject::GetAudioObjectType");
    // SAFETY: an object.
    answer!(out, Ok::<u32, i32>(unsafe { object(this) }.object.kind()))
}

unsafe extern "system" fn set_position(this: *mut c_void, x: f32, y: f32, z: f32) -> i32 {
    first!("ISpatialAudioObject::SetPosition");
    // SAFETY: an object.
    let o = unsafe { object(this) };
    hresult(o.stream.set_position(&o.object, [x, y, z]))
}

unsafe extern "system" fn set_volume(this: *mut c_void, volume: f32) -> i32 {
    first!("ISpatialAudioObject::SetVolume");
    // SAFETY: an object.
    let o = unsafe { object(this) };
    hresult(o.stream.set_volume(&o.object, volume))
}

/// An HRTF object's `SetGain`, in decibels.
unsafe extern "system" fn set_gain(this: *mut c_void, decibels: f32) -> i32 {
    first!("ISpatialAudioObjectForHrtf::SetGain");
    // SAFETY: an object.
    let o = unsafe { object(this) };
    hresult(o.stream.set_volume(&o.object, 10f32.powf(decibels / 20.0)))
}

/// An HRTF property the stereo pan doesn't use: checked like the others, and kept nowhere.
fn hrtf_property(this: *mut c_void, value: *const c_void) -> i32 {
    if value.is_null() {
        return E_POINTER;
    }
    // SAFETY: an object.
    let o = unsafe { object(this) };
    hresult(o.stream.touch(&o.object))
}

unsafe extern "system" fn set_orientation(this: *mut c_void, orientation: *const c_void) -> i32 {
    first!("ISpatialAudioObjectForHrtf::SetOrientation");
    hrtf_property(this, orientation)
}

unsafe extern "system" fn set_environment(this: *mut c_void, _environment: u32) -> i32 {
    first!("ISpatialAudioObjectForHrtf::SetEnvironment");
    hrtf_property(this, this)
}

unsafe extern "system" fn set_distance_decay(this: *mut c_void, decay: *const c_void) -> i32 {
    first!("ISpatialAudioObjectForHrtf::SetDistanceDecay");
    hrtf_property(this, decay)
}

unsafe extern "system" fn set_directivity(this: *mut c_void, directivity: *const c_void) -> i32 {
    first!("ISpatialAudioObjectForHrtf::SetDirectivity");
    hrtf_property(this, directivity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    /// Method `slot` of the interface `obj`, typed as `F`.
    ///
    /// # Safety
    /// `obj` is one of the endpoint's objects, whose table has the slot, and `F` is its type.
    unsafe fn method<F>(obj: *mut c_void, slot: usize) -> F {
        // SAFETY: as the caller promises.
        unsafe { std::mem::transmute_copy(&*(*(obj as *const *const *const ())).add(slot)) }
    }

    type Release = unsafe extern "system" fn(*mut c_void) -> u32;
    type Query = unsafe extern "system" fn(*mut c_void, *const GUID, Out) -> i32;
    type U32 = unsafe extern "system" fn(*mut c_void, *mut u32) -> i32;
    type NoArgs = unsafe extern "system" fn(*mut c_void) -> i32;

    fn release(obj: *mut c_void) -> u32 {
        // SAFETY: one of the endpoint's objects, holding a reference.
        unsafe { method::<Release>(obj, 2)(obj) }
    }

    /// The Core's spatial client, from the endpoint's default device.
    fn client() -> *mut c_void {
        let (mut devices, mut device, mut client) = (std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
        type Default = unsafe extern "system" fn(*mut c_void, u32, u32, Out) -> i32;
        type Activate = unsafe extern "system" fn(*mut c_void, *const GUID, u32, *const c_void, Out) -> i32;
        // SAFETY: the endpoint's methods with valid arguments.
        unsafe {
            let enumerator = GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
            let iid = GUID::from_u128(0xa95664d2_9614_4f35_a746_de8db63617e6);
            assert_eq!(super::super::co_create_instance(&enumerator, std::ptr::null_mut(), 0x17, &iid, &mut devices), S_OK);
            assert_eq!(method::<Default>(devices, 4)(devices, 0, 0, &mut device), S_OK);
            assert_eq!(method::<Activate>(device, 3)(device, &IID_ISPATIAL_AUDIO_CLIENT, 0x17, std::ptr::null(), &mut client), S_OK);
        }
        release(device);
        release(devices);
        client
    }

    #[test]
    fn the_client_says_what_the_console_has() {
        let client = client();
        let (mut mask, mut count, mut formats, mut n, mut frames) = (0u32, 0u32, std::ptr::null_mut(), 0u32, 0u32);
        let mut wave: *const u8 = std::ptr::null();
        type Formats = unsafe extern "system" fn(*mut c_void, Out) -> i32;
        type Format = unsafe extern "system" fn(*mut c_void, u32, *mut *const u8) -> i32;
        type Frames = unsafe extern "system" fn(*mut c_void, *const u8, *mut u32) -> i32;
        type Supported = unsafe extern "system" fn(*mut c_void, *const u8) -> i32;
        type Available = unsafe extern "system" fn(*mut c_void, *const GUID, *const c_void) -> i32;
        type Position = unsafe extern "system" fn(*mut c_void, u32, *mut f32, *mut f32, *mut f32) -> i32;
        let (mut x, mut y, mut z) = (0f32, 0f32, 0f32);
        let mut second = std::ptr::null_mut();
        // SAFETY: the client's methods with valid arguments.
        unsafe {
            assert_eq!(method::<Query>(client, 0)(client, &IID_ISPATIAL_AUDIO_CLIENT2, &mut second), S_OK);
            release(second);
            assert_eq!(method::<U32>(client, 4)(client, &mut mask), S_OK);
            assert_eq!(mask, model::NATIVE_STATIC);
            assert_eq!(method::<U32>(client, 5)(client, &mut count), S_OK);
            assert_eq!(count, 220);
            assert_eq!(method::<Formats>(client, 6)(client, &mut formats), S_OK);
            assert_eq!(method::<U32>(formats, 3)(formats, &mut n), S_OK);
            assert_eq!(n, 1);
            assert_eq!(method::<Format>(formats, 4)(formats, 1, &mut wave), E_INVALIDARG);
            assert_eq!(method::<Format>(formats, 4)(formats, 0, &mut wave), S_OK);
            assert_eq!(crate::output::mix::Format::from_wave(std::slice::from_raw_parts(wave, 18)), Some(model::OBJECT_FORMAT));
            assert_eq!(method::<Supported>(client, 8)(client, wave), S_OK);
            assert_eq!(method::<Frames>(client, 7)(client, wave, &mut frames), S_OK);
            assert_eq!(frames, 480);
            let stereo = crate::output::mix::Format::MIX.to_wave();
            assert_eq!(method::<Supported>(client, 8)(client, stereo.as_ptr()), model::AUDCLNT_E_UNSUPPORTED_FORMAT);
            assert_eq!(method::<Available>(client, 9)(client, &IID_STREAM, std::ptr::null()), S_OK);
            assert_eq!(
                method::<Available>(client, 9)(client, &IID_STREAM_METADATA, std::ptr::null()),
                model::SPTLAUDCLNT_E_STREAM_NOT_AVAILABLE
            );
            assert_eq!(method::<Position>(client, 3)(client, model::FRONT_RIGHT, &mut x, &mut y, &mut z), S_OK);
            assert!(x > 0.0 && y == 0.0 && z < 0.0);
            assert_eq!(method::<Position>(client, 3)(client, model::DYNAMIC, &mut x, &mut y, &mut z), E_INVALIDARG);
            assert_eq!(method::<NoArgs>(client, 13)(client), E_NOTIMPL, "a spare slot");
        }
        release(formats);
        release(client);
    }

    #[test]
    fn a_title_plays_objects_through_a_stream() {
        output::set_mode(output::Mode::Null);
        let client = client();
        let wave = model::object_format_wave();
        // SAFETY: a fresh auto-reset event.
        let event = unsafe { CreateEventW(None, false, false, None) }.unwrap();
        let mut params = [0u8; 40];
        params[0..8].copy_from_slice(&(wave.as_ptr() as u64).to_le_bytes());
        params[8..12].copy_from_slice(&(model::FRONT_LEFT | model::FRONT_RIGHT).to_le_bytes());
        params[16..20].copy_from_slice(&8u32.to_le_bytes());
        params[24..32].copy_from_slice(&(event.0 as u64).to_le_bytes());
        let blob = PropVariant { vt: VT_BLOB, reserved: [0; 3], data: [40, params.as_ptr() as u64] };
        let mut stream = std::ptr::null_mut();
        type Activate = unsafe extern "system" fn(*mut c_void, *const PropVariant, *const GUID, Out) -> i32;
        type Object = unsafe extern "system" fn(*mut c_void, u32, Out) -> i32;
        type Begin = unsafe extern "system" fn(*mut c_void, *mut u32, *mut u32) -> i32;
        type Buffer = unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32) -> i32;
        type Position = unsafe extern "system" fn(*mut c_void, f32, f32, f32) -> i32;
        let (mut left, mut dynamic, mut clock) = (std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: the client's and stream's methods with valid arguments.
        unsafe {
            let short = PropVariant { vt: VT_BLOB, reserved: [0; 3], data: [32, params.as_ptr() as u64] };
            assert_eq!(method::<Activate>(client, 10)(client, &short, &IID_STREAM, &mut stream), E_INVALIDARG);
            assert_eq!(method::<Activate>(client, 10)(client, &blob, &IID_STREAM, &mut stream), S_OK);
            let kept = Event::duplicate(event.0 as u64).unwrap();
            CloseHandle(event).unwrap();
            let event = HANDLE(kept.0 as *mut c_void);
            assert_eq!(method::<Object>(stream, 10)(stream, model::FRONT_LEFT, &mut left), S_OK);
            assert_eq!(method::<Object>(stream, 10)(stream, model::DYNAMIC, &mut dynamic), S_OK);
            let mut available = 0;
            assert_eq!(method::<U32>(stream, 3)(stream, &mut available), S_OK);
            assert_eq!(available, 7);
            assert_eq!(method::<Query>(stream, 4)(stream, &IID_IAUDIO_CLOCK, &mut clock), S_OK);
            assert_eq!(method::<NoArgs>(stream, 5)(stream), S_OK);
            for _ in 0..3 {
                assert_eq!(WaitForSingleObject(event, 2000).0, 0, "the event is set for each pass");
                let (mut available, mut frames) = (0, 0);
                assert_eq!(method::<Begin>(stream, 8)(stream, &mut available, &mut frames), S_OK);
                assert_eq!(frames, 480);
                for (object, value) in [(left, 0.5f32), (dynamic, 0.25)] {
                    let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                    assert_eq!(method::<Buffer>(object, 3)(object, &mut p, &mut len), S_OK);
                    std::slice::from_raw_parts_mut(p.cast::<f32>(), len as usize / 4).fill(value);
                }
                assert_eq!(method::<Position>(dynamic, 7)(dynamic, 1.0, 0.0, 0.0), S_OK);
                assert_eq!(method::<Position>(left, 7)(left, 1.0, 0.0, 0.0), model::SPTLAUDCLNT_E_PROPERTY_NOT_SUPPORTED);
                assert_eq!(method::<NoArgs>(stream, 9)(stream), S_OK);
            }
            let mut played = 0u64;
            type ClockPosition = unsafe extern "system" fn(*mut c_void, *mut u64, *mut u64) -> i32;
            let t = std::time::Instant::now();
            while played == 0 && t.elapsed() < std::time::Duration::from_secs(2) {
                assert_eq!(method::<ClockPosition>(clock, 4)(clock, &mut played, std::ptr::null_mut()), S_OK);
            }
            assert!(played > 0, "the mixer plays the passes");
            assert_eq!(method::<NoArgs>(stream, 6)(stream), S_OK);
        }
        for obj in [clock, left, dynamic] {
            release(obj);
        }
        let mut available = 0;
        // SAFETY: the stream's method with a valid argument.
        unsafe { assert_eq!(method::<U32>(stream, 3)(stream, &mut available), S_OK) };
        assert_eq!(available, 8, "a released object gives back its place");
        assert_eq!(release(stream), 0);
        release(client);
    }
}
