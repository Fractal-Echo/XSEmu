//! Root signatures. Every translated pipeline shares one host root signature (the binding
//! contract), so a console root signature is its serialized description, kept as the title gave
//! it, and an identity: setting a different one on a list drops its root arguments. Also the
//! `d3d12_xs` functions that write and read serialized root signatures, the blobs they hand out
//! and the deserializers.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Mutex;

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use super::abi::{Guid, IID_BLOB, Iface};
use super::com::{Class, Com, ComPtr, E_INVALIDARG, E_POINTER, Hresult, S_OK, Unknown, hand_out};
use super::device::Device;
use super::failures::failed;
use super::rootsig::{DescC, Described, Fit, RootSig, TableSpan, V1_0, V1_2, VersionedC};

pub struct RootSignature {
    /// The serialized root signature, a container with its `RTS0` part or the part alone.
    #[allow(dead_code, reason = "pipeline creation reads it")]
    pub blob: Vec<u8>,
    /// What each root parameter's descriptor table spans, from the blob; empty when it doesn't parse.
    pub tables: Vec<Option<TableSpan>>,
    /// Whether each root parameter is a table whose descriptors are static while it is set (`RootSig::static_tables`);
    /// empty when the blob doesn't parse.
    pub static_tables: Vec<bool>,
    /// What a program's root layout takes from it; nothing when the blob doesn't parse.
    pub fit: Fit,
    device: ComPtr<Device>,
}

impl RootSignature {
    /// # Safety
    /// `blob` points to `size` readable bytes.
    pub unsafe fn new(device: ComPtr<Device>, blob: *const c_void, size: usize) -> Option<RootSignature> {
        if blob.is_null() || size == 0 {
            return None;
        }
        let _scope = owner_scope(Owner::GpuObjects);
        // SAFETY: the caller's contract.
        let blob = unsafe { std::slice::from_raw_parts(blob.cast::<u8>(), size) }.to_vec();
        let parsed = RootSig::parse(&blob).ok();
        let tables = parsed.as_ref().map(RootSig::tables).unwrap_or_default();
        let static_tables = parsed.as_ref().map(RootSig::static_tables).unwrap_or_default();
        let fit = parsed.as_ref().map(RootSig::fit).unwrap_or_default();
        Some(RootSignature { blob, tables, static_tables, fit, device })
    }
}

impl Class for RootSignature {
    const IFACE: Iface = Iface::RootSignature;

    fn methods() -> Vec<(&'static str, usize)> {
        Vec::new()
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.device.clone().into())
    }
}

/// `ID3DBlob`: bytes the Core hands the title, a serialized root signature or an error message.
pub struct Blob {
    bytes: Vec<u8>,
}

impl Blob {
    pub fn new(bytes: Vec<u8>) -> Blob {
        Blob { bytes }
    }

    /// An error message, null-terminated as D3D's error blobs are.
    fn message(text: &str) -> Blob {
        let _scope = owner_scope(Owner::GpuObjects);
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        Blob { bytes }
    }
}

impl Class for Blob {
    const IFACE: Iface = Iface::Blob;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![("GetBufferPointer", buffer_pointer as *const () as usize), ("GetBufferSize", buffer_size as *const () as usize)]
    }
}

unsafe extern "system" fn buffer_pointer(p: *mut Com<Blob>) -> *mut c_void {
    // SAFETY: the table only reaches this through our blobs.
    unsafe { (*p).inner.bytes.as_ptr().cast_mut().cast() }
}

unsafe extern "system" fn buffer_size(p: *mut Com<Blob>) -> usize {
    // SAFETY: as above.
    unsafe { (*p).inner.bytes.len() }
}

/// The deserializers: the root signature as it was serialized, and its description at each
/// version asked for, kept while the deserializer lives as D3D's are.
pub struct Deserializer {
    sig: RootSig,
    unconverted: Described,
    converted: Mutex<HashMap<u32, Described>>,
}

impl Deserializer {
    fn new(blob: &[u8]) -> Result<Deserializer, String> {
        let _scope = owner_scope(Owner::GpuObjects);
        let sig = RootSig::parse(blob)?;
        let unconverted = sig.described();
        Ok(Deserializer { sig, unconverted, converted: Mutex::new(HashMap::new()) })
    }

    fn at(&self, version: u32) -> *const VersionedC {
        if version == self.sig.version {
            return &*self.unconverted.versioned;
        }
        let _scope = owner_scope(Owner::GpuObjects);
        let mut converted = self.converted.lock().unwrap_or_else(|e| e.into_inner());
        &*converted.entry(version).or_insert_with(|| self.sig.at_version(version).described()).versioned
    }
}

/// `ID3D12RootSignatureDeserializer`: the description at 1.0.
pub struct RootSignatureDeserializer(Deserializer);

/// `ID3D12VersionedRootSignatureDeserializer`.
pub struct VersionedRootSignatureDeserializer(Deserializer);

impl Class for RootSignatureDeserializer {
    const IFACE: Iface = Iface::RootSignatureDeserializer;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![("GetRootSignature", root_signature_desc as *const () as usize)]
    }
}

impl Class for VersionedRootSignatureDeserializer {
    const IFACE: Iface = Iface::VersionedRootSignatureDeserializer;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![
            ("GetRootSignatureDescAtVersion", desc_at_version as *const () as usize),
            ("GetUnconvertedRootSignatureDesc", unconverted_desc as *const () as usize),
        ]
    }
}

/// `GetRootSignatureDesc()`: the `D3D12_ROOT_SIGNATURE_DESC` inside the 1.0 description.
unsafe extern "system" fn root_signature_desc(p: *mut Com<RootSignatureDeserializer>) -> *const DescC {
    // SAFETY: the table only reaches this through our deserializers; the description lives as
    // long as the deserializer.
    unsafe { &raw const (*(*p).inner.0.at(V1_0)).desc }
}

unsafe extern "system" fn desc_at_version(
    p: *mut Com<VersionedRootSignatureDeserializer>,
    version: u32,
    out: *mut *const VersionedC,
) -> Hresult {
    let hr = if out.is_null() {
        E_INVALIDARG
    } else if !(V1_0..=V1_2).contains(&version) {
        // SAFETY: the title's out pointer.
        unsafe { *out = std::ptr::null() };
        E_INVALIDARG
    } else {
        // SAFETY: as above; the table only reaches this through our deserializers.
        unsafe { *out = (*p).inner.0.at(version) };
        S_OK
    };
    failed(hr, "ID3D12VersionedRootSignatureDeserializer::GetRootSignatureDescAtVersion", || format!("version = {version:#x}"))
}

unsafe extern "system" fn unconverted_desc(p: *mut Com<VersionedRootSignatureDeserializer>) -> *const VersionedC {
    // SAFETY: the table only reaches this through our deserializers.
    unsafe { &*(*p).inner.0.unconverted.versioned }
}

/// Hands out a serialized root signature, or an error blob with why it isn't one.
///
/// # Safety
/// `blob` and `error` are null or writable.
unsafe fn serialized(sig: Result<RootSig, String>, blob: *mut *mut c_void, error: *mut *mut c_void) -> Hresult {
    if !error.is_null() {
        // SAFETY: the caller's contract.
        unsafe { *error = std::ptr::null_mut() };
    }
    if blob.is_null() {
        return E_POINTER;
    }
    // SAFETY: as above.
    unsafe { *blob = std::ptr::null_mut() };
    match sig {
        Ok(s) => {
            let bytes = {
                let _scope = owner_scope(Owner::GpuObjects);
                s.to_container()
            };
            // SAFETY: as above.
            unsafe { ComPtr::new(Blob::new(bytes)).query(&IID_BLOB, blob) }
        }
        Err(why) => {
            if !error.is_null() {
                // SAFETY: as above.
                unsafe { ComPtr::new(Blob::message(&why)).query(&IID_BLOB, error) };
            }
            E_INVALIDARG
        }
    }
}

/// `D3D12SerializeVersionedRootSignature(desc, blob, error)`.
pub unsafe extern "system" fn serialize_versioned(desc: *const VersionedC, blob: *mut *mut c_void, error: *mut *mut c_void) -> Hresult {
    let _scope = owner_scope(Owner::GpuObjects);
    // SAFETY: the title's description, or null.
    let d = unsafe { desc.as_ref() };
    // SAFETY: the description's pointers hold their counts, as the title promises.
    let sig = d.ok_or_else(|| "no description".to_string()).and_then(|d| unsafe { RootSig::from_desc(d.version, &d.desc) });
    let why = sig.as_ref().err().cloned();
    // SAFETY: the title's out pointers.
    let hr = unsafe { serialized(sig, blob, error) };
    failed(hr, "d3d12_xs::D3D12SerializeVersionedRootSignature", || {
        format!("version = {:?}: {}", d.map(|d| d.version), why.unwrap_or_default())
    })
}

/// `D3D12SerializeRootSignature(desc, version, blob, error)`: version 1.0 only, as on the PC.
pub unsafe extern "system" fn serialize(desc: *const DescC, version: u32, blob: *mut *mut c_void, error: *mut *mut c_void) -> Hresult {
    let _scope = owner_scope(Owner::GpuObjects);
    // SAFETY: the title's description, or null.
    let d = unsafe { desc.as_ref() };
    let sig = match (d, version) {
        (None, _) => Err("no description".to_string()),
        // SAFETY: the description's pointers hold their counts.
        (Some(d), V1_0) => unsafe { RootSig::from_desc(V1_0, d) },
        (Some(_), v) => Err(format!("D3D12SerializeRootSignature takes version 1.0, not {v:#x}")),
    };
    let why = sig.as_ref().err().cloned();
    // SAFETY: the title's out pointers.
    let hr = unsafe { serialized(sig, blob, error) };
    failed(hr, "d3d12_xs::D3D12SerializeRootSignature", || why.unwrap_or_default())
}

/// The bytes of a deserializer's blob.
///
/// # Safety
/// `data` points to `size` readable bytes.
unsafe fn deserializer(data: *const c_void, size: usize) -> Result<Deserializer, String> {
    if data.is_null() || size == 0 {
        return Err("no data".into());
    }
    // SAFETY: the caller's contract.
    Deserializer::new(unsafe { std::slice::from_raw_parts(data.cast(), size) })
}

/// `D3D12CreateRootSignatureDeserializer(data, size, iid, out)`.
pub unsafe extern "system" fn create_deserializer(data: *const c_void, size: usize, iid: *const Guid, out: *mut *mut c_void) -> Hresult {
    // SAFETY: the title's blob.
    let made = unsafe { deserializer(data, size) };
    let why = made.as_ref().err().cloned();
    let hr = match made {
        // SAFETY: the title's IID and out pointer.
        Ok(d) => unsafe { hand_out(RootSignatureDeserializer(d), iid, out) },
        Err(_) => E_INVALIDARG,
    };
    failed(hr, "d3d12_xs::D3D12CreateRootSignatureDeserializer", || format!("{size} bytes: {}", why.unwrap_or_default()))
}

/// `D3D12CreateVersionedRootSignatureDeserializer(data, size, iid, out)`.
pub unsafe extern "system" fn create_versioned_deserializer(
    data: *const c_void,
    size: usize,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    // SAFETY: the title's blob.
    let made = unsafe { deserializer(data, size) };
    let why = made.as_ref().err().cloned();
    let hr = match made {
        // SAFETY: the title's IID and out pointer.
        Ok(d) => unsafe { hand_out(VersionedRootSignatureDeserializer(d), iid, out) },
        Err(_) => E_INVALIDARG,
    };
    failed(hr, "d3d12_xs::D3D12CreateVersionedRootSignatureDeserializer", || format!("{size} bytes: {}", why.unwrap_or_default()))
}
