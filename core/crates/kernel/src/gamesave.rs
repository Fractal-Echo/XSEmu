//! `XGameSave` and `XGameSaveFiles` (`IXGameSaveImpl3`), the Core's own: a provider is the title's
//! saves for one SCID, kept by `saves.rs` in `<save folder>\\gamesave\\<SCID>`, and the files form's
//! folder is `<save folder>\\gamesavefiles\\<SCID>`. Nothing syncs: every container is local and
//! in sync. Asynchronous calls do the same work on the title's queue, through the PC runtime's
//! XAsync (`XAsyncBegin` with a provider of the Core's).

use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::{Arc, Mutex, OnceLock};

use windows::core::GUID;
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::gameruntime::win::{E_FAIL, E_INVALIDARG, E_NOTIMPL, E_POINTER, Hresult, ProviderData, S_OK, save_folder, threading};
use crate::gameruntime::{IUNKNOWN, XGAMESAVE};
use crate::saves::{self, Container, Error, QUOTA, Store, Update};

/// `IXGameSaveImpl` 1 to 3; each adds to the one before.
const INTERFACES: [u128; 3] = [XGAMESAVE, 0x704c3f58_e629_4cc2_b197_30511b996ee2, 0x1bfff3af_f14a_40a3_8e35_9ada906593f9];

const E_GS_INVALID_CONTAINER_NAME: Hresult = 0x8083_0001_u32 as i32;
const E_GS_OUT_OF_LOCAL_STORAGE: Hresult = 0x8083_0003_u32 as i32;
const E_GS_NO_ACCESS: Hresult = 0x8083_0002_u32 as i32;
const E_GS_UPDATE_TOO_BIG: Hresult = 0x8083_0005_u32 as i32;
const E_GS_QUOTA_EXCEEDED: Hresult = 0x8083_0006_u32 as i32;
const E_GS_PROVIDED_BUFFER_TOO_SMALL: Hresult = 0x8083_0007_u32 as i32;
const E_GS_BLOB_NOT_FOUND: Hresult = 0x8083_0008_u32 as i32;
const E_GS_NO_SERVICE_CONFIGURATION: Hresult = 0x8083_0009_u32 as i32;

/// The save object, or None for an interface it doesn't have or without a save folder.
pub(crate) fn object(interface: u128) -> Option<*mut c_void> {
    let found = INTERFACES.contains(&interface) || interface == IUNKNOWN;
    (found && save_folder(&[]).is_some()).then(|| (&raw const SAVE).cast_mut().cast())
}

fn hresult(e: &Error) -> Hresult {
    match e {
        Error::InvalidContainerName => E_GS_INVALID_CONTAINER_NAME,
        Error::InvalidBlobName => E_INVALIDARG,
        Error::UpdateTooBig => E_GS_UPDATE_TOO_BIG,
        Error::QuotaExceeded => E_GS_QUOTA_EXCEEDED,
        Error::BlobNotFound => E_GS_BLOB_NOT_FOUND,
        Error::Io(std::io::ErrorKind::StorageFull) => E_GS_OUT_OF_LOCAL_STORAGE,
        Error::Io(_) => E_FAIL,
    }
}

/// A provider: one SCID's containers. Every provider of a folder shares its store, so their
/// commits are one at a time and a read sees one commit whole.
type Provider = Store;

fn store_for(root: std::path::PathBuf) -> Arc<Store> {
    static STORES: OnceLock<Mutex<HashMap<std::path::PathBuf, Arc<Store>>>> = OnceLock::new();
    let mut stores = STORES.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    stores.entry(root.clone()).or_insert_with(|| Arc::new(Store::new(root))).clone()
}

/// The one player whose saves the Core keeps. The save folder isn't per user, so a second user's
/// provider is refused rather than given the first one's saves.
struct Player(Mutex<Option<usize>>);

impl Player {
    /// Admits `user` if it is the first user or the same one: `same` compares two handles, and
    /// `keep` makes a handle to hold on to.
    fn admit(&self, user: *mut c_void, same: impl Fn(usize, usize) -> bool, keep: impl Fn(usize) -> Option<usize>) -> Result<(), Hresult> {
        if user.is_null() {
            return Err(E_INVALIDARG);
        }
        let mut player = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match *player {
            Some(p) if p == user as usize || same(p, user as usize) => Ok(()),
            Some(_) => Err(E_GS_NO_ACCESS),
            None => {
                *player = Some(keep(user as usize).ok_or(E_FAIL)?);
                Ok(())
            }
        }
    }
}

static PLAYER: Player = Player(Mutex::new(None));

fn admit(user: *mut c_void) -> Result<(), Hresult> {
    if cfg!(test) {
        return PLAYER.admit(user, |_, _| false, Some);
    }
    let users = crate::gameruntime::win::users();
    PLAYER.admit(
        user,
        |a, b| users.is_some_and(|u| u.same(a as *mut c_void, b as *mut c_void)),
        |u| match users {
            Some(users) => users.duplicate(u as *mut c_void).map(|d| d as usize),
            None => Some(u),
        },
    )
}

struct ContainerHandle {
    provider: Arc<Provider>,
    name: String,
}

struct UpdateHandle {
    provider: Arc<Provider>,
    container: String,
    update: Mutex<Update>,
}

/// # Safety
/// `s` is null or a NUL-terminated string.
unsafe fn text(s: *const c_char) -> Option<String> {
    // SAFETY: the caller's contract.
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned())
}

/// A SCID as a folder name: a GUID's letters, digits and dashes.
fn scid_folder(scid: &str) -> Option<&str> {
    (!scid.is_empty() && scid.len() <= 64 && scid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')).then_some(scid)
}

fn open_provider(user: *mut c_void, scid: *const c_char) -> Result<Arc<Provider>, Hresult> {
    admit(user)?;
    // SAFETY: the title's string.
    let scid = unsafe { text(scid) }.ok_or(E_INVALIDARG)?;
    let folder = scid_folder(&scid).ok_or(E_GS_NO_SERVICE_CONFIGURATION)?;
    let root = save_folder(&["gamesave", folder]).ok_or(E_FAIL)?;
    Ok(store_for(root))
}

/// # Safety
/// `handle` is a provider this module handed out and hasn't closed.
unsafe fn provider<'a>(handle: *mut c_void) -> Option<&'a Arc<Provider>> {
    // SAFETY: the caller's contract.
    unsafe { handle.cast::<Arc<Provider>>().as_ref() }
}

/// # Safety
/// As [`provider`], for a container.
unsafe fn container<'a>(handle: *mut c_void) -> Option<&'a ContainerHandle> {
    // SAFETY: the caller's contract.
    unsafe { handle.cast::<ContainerHandle>().as_ref() }
}

/// # Safety
/// As [`provider`], for an update.
unsafe fn update<'a>(handle: *mut c_void) -> Option<&'a UpdateHandle> {
    // SAFETY: the caller's contract.
    unsafe { handle.cast::<UpdateHandle>().as_ref() }
}

fn remaining(p: &Provider) -> i64 {
    QUOTA.saturating_sub(p.used()) as i64
}

fn submit(u: &UpdateHandle) -> Hresult {
    let _scope = owner_scope(Owner::Storage);
    let update = u.update.lock().unwrap_or_else(|e| e.into_inner());
    match u.provider.submit(&u.container, &update) {
        Ok(()) => S_OK,
        Err(e) => hresult(&e),
    }
}

/// `XGameSaveContainerInfo`.
#[repr(C)]
struct ContainerInfo {
    name: *const c_char,
    display_name: *const c_char,
    blob_count: u32,
    total_size: u64,
    last_modified_time: i64,
    needs_sync: u8,
}

/// `XGameSaveBlobInfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct BlobInfo {
    name: *const c_char,
    size: u32,
}

/// `XGameSaveBlob`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Blob {
    info: BlobInfo,
    data: *mut u8,
}

type ContainerCallback = unsafe extern "system" fn(*const ContainerInfo, *mut c_void) -> u8;
type BlobCallback = unsafe extern "system" fn(*const BlobInfo, *mut c_void) -> u8;

/// Calls `callback` for each container until it returns false.
fn each_container(containers: &[Container], context: *mut c_void, callback: ContainerCallback) {
    for c in containers {
        let (Ok(name), Ok(display)) = (CString::new(c.name.as_str()), CString::new(c.display.as_str())) else { continue };
        let modified = c.modified.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        let info = ContainerInfo {
            name: name.as_ptr(),
            display_name: display.as_ptr(),
            blob_count: c.blobs.len() as u32,
            total_size: c.total(),
            last_modified_time: modified,
            needs_sync: 0,
        };
        // SAFETY: the title's callback, with an info that lives through the call.
        if unsafe { callback(&info, context) } == 0 {
            break;
        }
    }
}

/// Blobs read for the title, laid out as the console lays them: the `XGameSaveBlob` array, then
/// each name, then each blob's bytes, every pointer into the same buffer.
struct Blobs(Vec<(CString, Vec<u8>)>);

impl Blobs {
    fn read(c: &ContainerHandle, names: Option<Vec<String>>) -> Result<Blobs, Hresult> {
        let _scope = owner_scope(Owner::Storage);
        let read = c.provider.read(&c.name, names.as_deref()).map_err(|e| hresult(&e))?;
        let named = read.into_iter().map(|(name, bytes)| CString::new(name).map(|n| (n, bytes)));
        Ok(Blobs(named.collect::<Result<_, _>>().map_err(|_| E_INVALIDARG)?))
    }

    fn size(&self) -> usize {
        self.0.iter().map(|(n, b)| size_of::<Blob>() + n.as_bytes_with_nul().len() + b.len()).sum()
    }

    /// # Safety
    /// `at` holds [`Blobs::size`] bytes, aligned for `Blob`.
    unsafe fn write(&self, at: *mut u8) {
        let mut tail = self.0.len() * size_of::<Blob>();
        for (i, (name, bytes)) in self.0.iter().enumerate() {
            // SAFETY: every offset is inside the caller's buffer.
            unsafe {
                let name_at = at.add(tail);
                std::ptr::copy_nonoverlapping(name.as_ptr().cast::<u8>(), name_at, name.as_bytes_with_nul().len());
                tail += name.as_bytes_with_nul().len();
                let data_at = at.add(tail);
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), data_at, bytes.len());
                tail += bytes.len();
                let blob = Blob { info: BlobInfo { name: name_at.cast(), size: bytes.len() as u32 }, data: data_at };
                at.cast::<Blob>().add(i).write(blob);
            }
        }
    }
}

/// The names the title asks for, or None for all of them.
///
/// # Safety
/// `names` is null or holds `count` strings.
unsafe fn blob_names(names: *const *const c_char, count: u32) -> Option<Vec<String>> {
    if names.is_null() || count == 0 {
        return None;
    }
    // SAFETY: the caller's contract.
    Some((0..count as usize).filter_map(|i| unsafe { text(*names.add(i)) }).collect())
}

/// What an asynchronous call leaves for its result.
enum Payload {
    None,
    Bytes(Vec<u8>),
    Blobs(Blobs),
}

impl Payload {
    fn size(&self) -> usize {
        match self {
            Payload::None => 0,
            Payload::Bytes(b) => b.len(),
            Payload::Blobs(b) => b.size(),
        }
    }
}

type Work = Box<dyn FnOnce() -> (Hresult, Payload) + Send>;

/// One asynchronous call: its work until it runs, then its result.
struct Job {
    work: Option<Work>,
    payload: Payload,
}

/// Runs `work` on the title's queue for `async_block`. `identity` names the call, so its
/// `Result` function can only read a block this call began.
fn run_async(async_block: *mut c_void, identity: *const c_void, work: Work) -> Hresult {
    if async_block.is_null() {
        return E_INVALIDARG;
    }
    let Some(t) = threading() else { return E_NOTIMPL };
    let job = Box::into_raw(Box::new(Job { work: Some(work), payload: Payload::None }));
    t.begin(async_block, job.cast(), identity, provider_op)
}

unsafe extern "system" fn provider_op(op: u32, data: *mut ProviderData) -> Hresult {
    const BEGIN: u32 = 0;
    const DO_WORK: u32 = 1;
    const GET_RESULT: u32 = 2;
    const CLEANUP: u32 = 4;
    let Some(t) = threading() else { return E_FAIL };
    // SAFETY: XAsync's data for the call this provider began.
    let data = unsafe { &mut *data };
    let job = data.context.cast::<Job>();
    match op {
        BEGIN => t.schedule(data.async_block),
        DO_WORK => {
            // SAFETY: the job this call began with, alive until cleanup.
            let job = unsafe { &mut *job };
            let (hr, payload) = job.work.take().map_or((E_FAIL, Payload::None), |w| w());
            let size = if hr >= 0 { payload.size() } else { 0 };
            job.payload = payload;
            t.complete(data.async_block, hr, size);
            S_OK
        }
        GET_RESULT => {
            // SAFETY: as above; XAsync checked the buffer against the size given at completion.
            let job = unsafe { &*job };
            match &job.payload {
                Payload::None => {}
                // SAFETY: the title's buffer of at least the payload's size.
                Payload::Bytes(b) => unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), data.buffer.cast::<u8>(), b.len()) },
                // SAFETY: as above.
                Payload::Blobs(b) => unsafe { b.write(data.buffer.cast()) },
            }
            S_OK
        }
        CLEANUP => {
            // SAFETY: the job this call began with, freed once.
            drop(unsafe { Box::from_raw(job) });
            S_OK
        }
        _ => S_OK,
    }
}

/// Reads an asynchronous call's result into `buffer`.
fn async_result(async_block: *mut c_void, identity: *const c_void, size: usize, buffer: *mut c_void, used: *mut usize) -> Hresult {
    if async_block.is_null() {
        return E_INVALIDARG;
    }
    threading().map_or(E_NOTIMPL, |t| t.result(async_block, identity, size, buffer, used))
}

/// A provider handle as the bytes of its pointer, the result of the asynchronous initialize.
fn handle_bytes(p: Arc<Provider>) -> Vec<u8> {
    (Box::into_raw(Box::new(p)) as usize).to_ne_bytes().to_vec()
}

macro_rules! out {
    ($p:expr, $v:expr) => {{
        if $p.is_null() {
            return E_POINTER;
        }
        // SAFETY: the title's out-pointer, checked non-null.
        unsafe { $p.write($v) };
    }};
}

type This = *mut c_void;

unsafe extern "system" fn query_interface(this: This, interface: *const GUID, out: *mut *mut c_void) -> Hresult {
    if interface.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's id, checked non-null.
    let interface = unsafe { (*interface).to_u128() };
    let found = INTERFACES.contains(&interface) || interface == IUNKNOWN;
    // SAFETY: the caller's out-pointer, checked non-null.
    unsafe { out.write(if found { this } else { std::ptr::null_mut() }) };
    if found { S_OK } else { crate::gameruntime::win::E_NOINTERFACE }
}

/// The object is static: counting references changes nothing.
unsafe extern "system" fn add_ref(_: This) -> u32 {
    1
}

unsafe extern "system" fn release(_: This) -> u32 {
    1
}

unsafe extern "system" fn initialize_provider(
    _: This,
    user: *mut c_void,
    scid: *const c_char,
    _sync: u8,
    out: *mut *mut c_void,
) -> Hresult {
    match open_provider(user, scid) {
        Ok(p) => {
            out!(out, Box::into_raw(Box::new(p)).cast());
            S_OK
        }
        Err(hr) => hr,
    }
}

unsafe extern "system" fn initialize_provider_async(
    _: This,
    user: *mut c_void,
    scid: *const c_char,
    _sync: u8,
    block: *mut c_void,
) -> Hresult {
    let provider = open_provider(user, scid);
    run_async(
        block,
        initialize_provider_result as *const c_void,
        Box::new(move || match provider {
            Ok(p) => (S_OK, Payload::Bytes(handle_bytes(p))),
            Err(hr) => (hr, Payload::None),
        }),
    )
}

unsafe extern "system" fn initialize_provider_result(_: This, block: *mut c_void, out: *mut *mut c_void) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    async_result(block, initialize_provider_result as *const c_void, size_of::<usize>(), out.cast(), std::ptr::null_mut())
}

unsafe extern "system" fn close_provider(_: This, handle: *mut c_void) {
    if !handle.is_null() {
        // SAFETY: a provider this module handed out, closed once.
        drop(unsafe { Box::from_raw(handle.cast::<Arc<Provider>>()) });
    }
}

unsafe extern "system" fn get_remaining_quota(_: This, handle: *mut c_void, out: *mut i64) -> Hresult {
    // SAFETY: the title's provider.
    let Some(p) = (unsafe { provider(handle) }) else { return E_INVALIDARG };
    out!(out, remaining(p));
    S_OK
}

unsafe extern "system" fn get_remaining_quota_async(_: This, handle: *mut c_void, block: *mut c_void) -> Hresult {
    // SAFETY: the title's provider.
    let Some(p) = (unsafe { provider(handle) }).cloned() else { return E_INVALIDARG };
    run_async(
        block,
        get_remaining_quota_result as *const c_void,
        Box::new(move || (S_OK, Payload::Bytes(remaining(&p).to_ne_bytes().to_vec()))),
    )
}

unsafe extern "system" fn get_remaining_quota_result(_: This, block: *mut c_void, out: *mut i64) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    async_result(block, get_remaining_quota_result as *const c_void, size_of::<i64>(), out.cast(), std::ptr::null_mut())
}

fn delete(p: &Provider, name: &str) -> Hresult {
    p.delete(name).map_or_else(|e| hresult(&e), |()| S_OK)
}

unsafe extern "system" fn delete_container(_: This, handle: *mut c_void, name: *const c_char) -> Hresult {
    // SAFETY: the title's provider and string.
    let (Some(p), Some(name)) = (unsafe { provider(handle) }, unsafe { text(name) }) else { return E_INVALIDARG };
    delete(p, &name)
}

unsafe extern "system" fn delete_container_async(_: This, handle: *mut c_void, name: *const c_char, block: *mut c_void) -> Hresult {
    // SAFETY: the title's provider and string.
    let (Some(p), Some(name)) = (unsafe { provider(handle) }.cloned(), unsafe { text(name) }) else { return E_INVALIDARG };
    run_async(block, delete_container_result as *const c_void, Box::new(move || (delete(&p, &name), Payload::None)))
}

unsafe extern "system" fn delete_container_result(_: This, block: *mut c_void) -> Hresult {
    async_result(block, delete_container_result as *const c_void, 0, std::ptr::null_mut(), std::ptr::null_mut())
}

/// A container that doesn't exist is `S_OK` with no callback.
unsafe extern "system" fn get_container_info(
    _: This,
    handle: *mut c_void,
    name: *const c_char,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> Hresult {
    // SAFETY: the title's provider and string.
    let (Some(p), Some(name), Some(callback)) = (unsafe { provider(handle) }, unsafe { text(name) }, callback) else { return E_INVALIDARG };
    if !saves::valid_container_name(&name) {
        return E_GS_INVALID_CONTAINER_NAME;
    }
    each_container(&p.container(&name).into_iter().collect::<Vec<_>>(), context, callback);
    S_OK
}

unsafe extern "system" fn enumerate_container_info(
    _: This,
    handle: *mut c_void,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> Hresult {
    // SAFETY: the title's provider.
    let (Some(p), Some(callback)) = (unsafe { provider(handle) }, callback) else { return E_INVALIDARG };
    each_container(&p.containers(), context, callback);
    S_OK
}

unsafe extern "system" fn enumerate_container_info_by_name(
    _: This,
    handle: *mut c_void,
    prefix: *const c_char,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> Hresult {
    // SAFETY: the title's provider and string.
    let (Some(p), Some(callback)) = (unsafe { provider(handle) }, callback) else { return E_INVALIDARG };
    // SAFETY: as above.
    let prefix = unsafe { text(prefix) }.unwrap_or_default();
    let all: Vec<Container> = p.containers().into_iter().filter(|c| c.name.starts_with(&prefix)).collect();
    each_container(&all, context, callback);
    S_OK
}

unsafe extern "system" fn create_container(_: This, handle: *mut c_void, name: *const c_char, out: *mut *mut c_void) -> Hresult {
    // SAFETY: the title's provider and string.
    let (Some(p), Some(name)) = (unsafe { provider(handle) }, unsafe { text(name) }) else { return E_INVALIDARG };
    if !saves::valid_container_name(&name) {
        return E_GS_INVALID_CONTAINER_NAME;
    }
    out!(out, Box::into_raw(Box::new(ContainerHandle { provider: p.clone(), name })).cast());
    S_OK
}

unsafe extern "system" fn close_container(_: This, handle: *mut c_void) {
    if !handle.is_null() {
        // SAFETY: a container this module handed out, closed once.
        drop(unsafe { Box::from_raw(handle.cast::<ContainerHandle>()) });
    }
}

fn each_blob(c: &ContainerHandle, prefix: &str, context: *mut c_void, callback: BlobCallback) {
    let blobs: BTreeMap<String, u64> = c.provider.container(&c.name).map(|c| c.blobs).unwrap_or_default();
    for (name, size) in blobs.iter().filter(|(n, _)| n.starts_with(prefix)) {
        let Ok(name) = CString::new(name.as_str()) else { continue };
        let info = BlobInfo { name: name.as_ptr(), size: *size as u32 };
        // SAFETY: the title's callback, with an info that lives through the call.
        if unsafe { callback(&info, context) } == 0 {
            break;
        }
    }
}

unsafe extern "system" fn enumerate_blob_info(
    _: This,
    handle: *mut c_void,
    context: *mut c_void,
    callback: Option<BlobCallback>,
) -> Hresult {
    // SAFETY: the title's container.
    let (Some(c), Some(callback)) = (unsafe { container(handle) }, callback) else { return E_INVALIDARG };
    each_blob(c, "", context, callback);
    S_OK
}

unsafe extern "system" fn enumerate_blob_info_by_name(
    _: This,
    handle: *mut c_void,
    prefix: *const c_char,
    context: *mut c_void,
    callback: Option<BlobCallback>,
) -> Hresult {
    // SAFETY: the title's container and string.
    let (Some(c), Some(callback)) = (unsafe { container(handle) }, callback) else { return E_INVALIDARG };
    // SAFETY: as above.
    each_blob(c, &unsafe { text(prefix) }.unwrap_or_default(), context, callback);
    S_OK
}

unsafe extern "system" fn read_blob_data(
    _: This,
    handle: *mut c_void,
    names: *const *const c_char,
    count: *mut u32,
    size: usize,
    out: *mut Blob,
) -> Hresult {
    if count.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title's container, names and count.
    let Some(c) = (unsafe { container(handle) }) else { return E_INVALIDARG };
    // SAFETY: as above.
    let blobs = match Blobs::read(c, unsafe { blob_names(names, *count) }) {
        Ok(b) => b,
        Err(hr) => return hr,
    };
    if size < blobs.size() {
        return E_GS_PROVIDED_BUFFER_TOO_SMALL;
    }
    // SAFETY: the title's buffer of `size` bytes, which holds the layout, and its count.
    unsafe {
        blobs.write(out.cast());
        count.write(blobs.0.len() as u32);
    }
    S_OK
}

unsafe extern "system" fn read_blob_data_async(
    _: This,
    handle: *mut c_void,
    names: *const *const c_char,
    count: u32,
    block: *mut c_void,
) -> Hresult {
    // SAFETY: the title's container.
    let Some(c) = (unsafe { container(handle) }) else { return E_INVALIDARG };
    let c = ContainerHandle { provider: c.provider.clone(), name: c.name.clone() };
    // SAFETY: the title's names.
    let names = unsafe { blob_names(names, count) };
    run_async(
        block,
        read_blob_data_result as *const c_void,
        Box::new(move || match Blobs::read(&c, names) {
            Ok(b) => (S_OK, Payload::Blobs(b)),
            Err(hr) => (hr, Payload::None),
        }),
    )
}

/// The count is the array's length: the first name follows the last entry.
unsafe extern "system" fn read_blob_data_result(_: This, block: *mut c_void, size: usize, out: *mut Blob, count: *mut u32) -> Hresult {
    if out.is_null() || count.is_null() {
        return E_INVALIDARG;
    }
    let mut used = 0;
    let hr = async_result(block, read_blob_data_result as *const c_void, size, out.cast(), &mut used);
    if hr < 0 {
        return hr;
    }
    // SAFETY: the layout XAsync just copied into the title's buffer.
    let n = if used == 0 { 0 } else { unsafe { ((*out).info.name as usize - out as usize) / size_of::<Blob>() } };
    // SAFETY: the title's out-pointer, checked non-null.
    unsafe { count.write(n as u32) };
    hr
}

unsafe extern "system" fn create_update(_: This, handle: *mut c_void, display: *const c_char, out: *mut *mut c_void) -> Hresult {
    // SAFETY: the title's container and string.
    let Some(c) = (unsafe { container(handle) }) else { return E_INVALIDARG };
    // SAFETY: as above.
    let display = unsafe { text(display) };
    if display.as_ref().is_some_and(|d| d.len() > saves::MAX_DISPLAY_NAME) {
        return E_INVALIDARG;
    }
    let u = UpdateHandle {
        provider: c.provider.clone(),
        container: c.name.clone(),
        update: Mutex::new(Update { display, ..Update::default() }),
    };
    out!(out, Box::into_raw(Box::new(u)).cast());
    S_OK
}

unsafe extern "system" fn close_update(_: This, handle: *mut c_void) {
    if !handle.is_null() {
        // SAFETY: an update this module handed out, closed once.
        drop(unsafe { Box::from_raw(handle.cast::<UpdateHandle>()) });
    }
}

unsafe extern "system" fn submit_blob_write(_: This, handle: *mut c_void, name: *const c_char, data: *const u8, size: usize) -> Hresult {
    // SAFETY: the title's update and string.
    let (Some(u), Some(name)) = (unsafe { update(handle) }, unsafe { text(name) }) else { return E_INVALIDARG };
    if (data.is_null() && size != 0) || !saves::valid_blob_name(&name) {
        return E_INVALIDARG;
    }
    if size as u64 > saves::MAX_UPDATE {
        return E_GS_UPDATE_TOO_BIG;
    }
    let _scope = owner_scope(Owner::Storage);
    // SAFETY: the title's `size` bytes.
    let bytes = if size == 0 { Vec::new() } else { unsafe { std::slice::from_raw_parts(data, size) }.to_vec() };
    let mut update = u.update.lock().unwrap_or_else(|e| e.into_inner());
    update.deletes.retain(|d| *d != name);
    update.writes.insert(name, bytes);
    S_OK
}

unsafe extern "system" fn submit_blob_delete(_: This, handle: *mut c_void, name: *const c_char) -> Hresult {
    // SAFETY: the title's update and string.
    let (Some(u), Some(name)) = (unsafe { update(handle) }, unsafe { text(name) }) else { return E_INVALIDARG };
    if !saves::valid_blob_name(&name) {
        return E_INVALIDARG;
    }
    let mut update = u.update.lock().unwrap_or_else(|e| e.into_inner());
    update.writes.remove(&name);
    update.deletes.push(name);
    S_OK
}

unsafe extern "system" fn submit_update(_: This, handle: *mut c_void) -> Hresult {
    // SAFETY: the title's update.
    unsafe { update(handle) }.map_or(E_INVALIDARG, submit)
}

unsafe extern "system" fn submit_update_async(_: This, handle: *mut c_void, block: *mut c_void) -> Hresult {
    // SAFETY: the title's update.
    let Some(u) = (unsafe { update(handle) }) else { return E_INVALIDARG };
    let _scope = owner_scope(Owner::Storage);
    let snapshot = UpdateHandle {
        provider: u.provider.clone(),
        container: u.container.clone(),
        update: Mutex::new(u.update.lock().unwrap_or_else(|e| e.into_inner()).clone()),
    };
    run_async(block, submit_update_result as *const c_void, Box::new(move || (submit(&snapshot), Payload::None)))
}

unsafe extern "system" fn submit_update_result(_: This, block: *mut c_void) -> Hresult {
    async_result(block, submit_update_result as *const c_void, 0, std::ptr::null_mut(), std::ptr::null_mut())
}

/// `XGameSaveFiles`: a plain folder per SCID, with no UI.
fn files_folder(user: *mut c_void, scid: *const c_char) -> Result<String, Hresult> {
    admit(user)?;
    // SAFETY: the title's string.
    let scid = unsafe { text(scid) }.ok_or(E_INVALIDARG)?;
    let folder = scid_folder(&scid).ok_or(E_GS_NO_SERVICE_CONFIGURATION)?;
    let path = save_folder(&["gamesavefiles", folder]).ok_or(E_FAIL)?;
    path.to_str().map(str::to_owned).ok_or(E_FAIL)
}

unsafe extern "system" fn files_get_folder_with_ui_async(_: This, user: *mut c_void, scid: *const c_char, block: *mut c_void) -> Hresult {
    let folder = files_folder(user, scid);
    run_async(
        block,
        files_get_folder_with_ui_result as *const c_void,
        Box::new(move || match folder {
            Ok(f) => (S_OK, Payload::Bytes(f.into_bytes().into_iter().chain([0]).collect())),
            Err(hr) => (hr, Payload::None),
        }),
    )
}

unsafe extern "system" fn files_get_folder_with_ui_result(_: This, block: *mut c_void, size: usize, out: *mut c_char) -> Hresult {
    if out.is_null() {
        return E_INVALIDARG;
    }
    async_result(block, files_get_folder_with_ui_result as *const c_void, size, out.cast(), std::ptr::null_mut())
}

unsafe extern "system" fn files_get_remaining_quota(_: This, user: *mut c_void, scid: *const c_char, out: *mut i64) -> Hresult {
    match files_folder(user, scid) {
        Ok(f) => {
            out!(out, QUOTA.saturating_sub(crate::gameruntime::used(std::path::Path::new(&f))) as i64);
            S_OK
        }
        Err(hr) => hr,
    }
}

/// `IXGameSaveImpl3`: `IUnknown`, then the family's functions in order.
#[repr(C)]
struct Table {
    query_interface: unsafe extern "system" fn(This, *const GUID, *mut *mut c_void) -> Hresult,
    add_ref: unsafe extern "system" fn(This) -> u32,
    release: unsafe extern "system" fn(This) -> u32,
    initialize_provider: unsafe extern "system" fn(This, *mut c_void, *const c_char, u8, *mut *mut c_void) -> Hresult,
    initialize_provider_async: unsafe extern "system" fn(This, *mut c_void, *const c_char, u8, *mut c_void) -> Hresult,
    initialize_provider_result: unsafe extern "system" fn(This, *mut c_void, *mut *mut c_void) -> Hresult,
    close_provider: unsafe extern "system" fn(This, *mut c_void),
    get_remaining_quota: unsafe extern "system" fn(This, *mut c_void, *mut i64) -> Hresult,
    get_remaining_quota_async: unsafe extern "system" fn(This, *mut c_void, *mut c_void) -> Hresult,
    get_remaining_quota_result: unsafe extern "system" fn(This, *mut c_void, *mut i64) -> Hresult,
    delete_container: unsafe extern "system" fn(This, *mut c_void, *const c_char) -> Hresult,
    delete_container_async: unsafe extern "system" fn(This, *mut c_void, *const c_char, *mut c_void) -> Hresult,
    delete_container_result: unsafe extern "system" fn(This, *mut c_void) -> Hresult,
    get_container_info: unsafe extern "system" fn(This, *mut c_void, *const c_char, *mut c_void, Option<ContainerCallback>) -> Hresult,
    enumerate_container_info: unsafe extern "system" fn(This, *mut c_void, *mut c_void, Option<ContainerCallback>) -> Hresult,
    enumerate_container_info_by_name:
        unsafe extern "system" fn(This, *mut c_void, *const c_char, *mut c_void, Option<ContainerCallback>) -> Hresult,
    create_container: unsafe extern "system" fn(This, *mut c_void, *const c_char, *mut *mut c_void) -> Hresult,
    close_container: unsafe extern "system" fn(This, *mut c_void),
    enumerate_blob_info: unsafe extern "system" fn(This, *mut c_void, *mut c_void, Option<BlobCallback>) -> Hresult,
    enumerate_blob_info_by_name: unsafe extern "system" fn(This, *mut c_void, *const c_char, *mut c_void, Option<BlobCallback>) -> Hresult,
    read_blob_data: unsafe extern "system" fn(This, *mut c_void, *const *const c_char, *mut u32, usize, *mut Blob) -> Hresult,
    read_blob_data_async: unsafe extern "system" fn(This, *mut c_void, *const *const c_char, u32, *mut c_void) -> Hresult,
    read_blob_data_result: unsafe extern "system" fn(This, *mut c_void, usize, *mut Blob, *mut u32) -> Hresult,
    create_update: unsafe extern "system" fn(This, *mut c_void, *const c_char, *mut *mut c_void) -> Hresult,
    close_update: unsafe extern "system" fn(This, *mut c_void),
    submit_blob_write: unsafe extern "system" fn(This, *mut c_void, *const c_char, *const u8, usize) -> Hresult,
    submit_blob_delete: unsafe extern "system" fn(This, *mut c_void, *const c_char) -> Hresult,
    submit_update: unsafe extern "system" fn(This, *mut c_void) -> Hresult,
    submit_update_async: unsafe extern "system" fn(This, *mut c_void, *mut c_void) -> Hresult,
    submit_update_result: unsafe extern "system" fn(This, *mut c_void) -> Hresult,
    files_get_folder_with_ui_async: unsafe extern "system" fn(This, *mut c_void, *const c_char, *mut c_void) -> Hresult,
    files_get_folder_with_ui_result: unsafe extern "system" fn(This, *mut c_void, usize, *mut c_char) -> Hresult,
    files_get_remaining_quota: unsafe extern "system" fn(This, *mut c_void, *const c_char, *mut i64) -> Hresult,
    /// `IXGameSaveImpl3`'s own functions, whose layout isn't known: each fails.
    unknown: [unsafe extern "system" fn(This) -> Hresult; UNKNOWN_SLOTS],
}

const UNKNOWN_SLOTS: usize = 8;

/// A function past the known ones. Win64's caller cleans the stack, so one function answers any
/// arguments.
unsafe extern "system" fn unknown(_: This) -> Hresult {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| eprintln!("xsemu-core: gamesave: the title called a save function past XGameSaveFilesGetRemainingQuota"));
    E_NOTIMPL
}

#[repr(C)]
struct Object {
    table: &'static Table,
}

// SAFETY: the object is immutable: a pointer to a table of functions.
unsafe impl Sync for Object {}

static SAVE: Object = Object {
    table: &Table {
        query_interface,
        add_ref,
        release,
        initialize_provider,
        initialize_provider_async,
        initialize_provider_result,
        close_provider,
        get_remaining_quota,
        get_remaining_quota_async,
        get_remaining_quota_result,
        delete_container,
        delete_container_async,
        delete_container_result,
        get_container_info,
        enumerate_container_info,
        enumerate_container_info_by_name,
        create_container,
        close_container,
        enumerate_blob_info,
        enumerate_blob_info_by_name,
        read_blob_data,
        read_blob_data_async,
        read_blob_data_result,
        create_update,
        close_update,
        submit_blob_write,
        submit_blob_delete,
        submit_update,
        submit_update_async,
        submit_update_result,
        files_get_folder_with_ui_async,
        files_get_folder_with_ui_result,
        files_get_remaining_quota,
        unknown: [unknown; UNKNOWN_SLOTS],
    },
};

#[cfg(test)]
mod tests {
    use super::*;

    const SCID: &CStr = c"00000000-0000-0000-0000-00006a1b2c3d";
    /// The one user of every test in the process: a handle only compared, never used.
    const USER: *mut c_void = 0x1000 as *mut c_void;

    fn this() -> This {
        object(XGAMESAVE).unwrap()
    }

    unsafe extern "system" fn collect_container(info: *const ContainerInfo, context: *mut c_void) -> u8 {
        // SAFETY: this test's vector and the info of the call.
        unsafe {
            let info = &*info;
            let name = CStr::from_ptr(info.name).to_string_lossy().into_owned();
            let display = CStr::from_ptr(info.display_name).to_string_lossy().into_owned();
            (*context.cast::<Vec<(String, String, u32, u64)>>()).push((name, display, info.blob_count, info.total_size));
        }
        1
    }

    unsafe extern "system" fn collect_blob(info: *const BlobInfo, context: *mut c_void) -> u8 {
        // SAFETY: as above.
        unsafe {
            let name = CStr::from_ptr((*info).name).to_string_lossy().into_owned();
            (*context.cast::<Vec<(String, u32)>>()).push((name, (*info).size));
        }
        1
    }

    #[test]
    fn the_save_object_is_the_cores_with_a_save_folder() {
        crate::gameruntime::win::tests::test_folder();
        for interface in INTERFACES.into_iter().chain([IUNKNOWN]) {
            assert_eq!(object(interface), Some((&raw const SAVE).cast_mut().cast()));
        }
        assert_eq!(object(0x1234), None);
    }

    #[test]
    fn a_provider_is_a_folder_of_containers_in_the_sandbox() {
        let (_, folder) = crate::gameruntime::win::tests::test_folder();
        let this = this();
        let t = SAVE.table;
        let mut provider = std::ptr::null_mut();
        // SAFETY: the object, handles and buffers of this test.
        unsafe {
            assert_eq!((t.initialize_provider)(this, USER, c"../outside".as_ptr(), 0, &mut provider), E_GS_NO_SERVICE_CONFIGURATION);
            assert_eq!((t.initialize_provider)(this, USER, SCID.as_ptr(), 0, &mut provider), S_OK);
            let mut quota = 0;
            assert_eq!((t.get_remaining_quota)(this, provider, &mut quota), S_OK);
            assert_eq!(quota, QUOTA as i64);

            let mut container = std::ptr::null_mut();
            assert_eq!((t.create_container)(this, provider, c"bad\\name".as_ptr(), &mut container), E_GS_INVALID_CONTAINER_NAME);
            assert_eq!((t.create_container)(this, provider, c"slot/1".as_ptr(), &mut container), S_OK);
            let mut update = std::ptr::null_mut();
            assert_eq!((t.create_update)(this, container, c"Chapter 1".as_ptr(), &mut update), S_OK);
            assert_eq!((t.submit_blob_write)(this, update, c"head".as_ptr(), b"abc".as_ptr(), 3), S_OK);
            assert_eq!((t.submit_blob_write)(this, update, c"body".as_ptr(), b"0123456789".as_ptr(), 10), S_OK);
            assert_eq!((t.submit_blob_write)(this, update, c"gone".as_ptr(), b"x".as_ptr(), 1), S_OK);
            assert_eq!((t.submit_blob_delete)(this, update, c"gone".as_ptr()), S_OK);
            assert_eq!(
                (t.submit_blob_write)(this, update, c"big".as_ptr(), b"x".as_ptr(), saves::MAX_UPDATE as usize + 1),
                E_GS_UPDATE_TOO_BIG
            );
            assert_eq!((t.submit_update)(this, update), S_OK);
            (t.close_update)(this, update);

            let scid = SCID.to_str().unwrap();
            let marker = folder.join("gamesave").join(scid).join("slot%2F1").join("b").join("~xclsave.current");
            assert!(marker.is_file(), "the launcher's layout in the save folder");

            let mut containers: Vec<(String, String, u32, u64)> = Vec::new();
            let context = (&raw mut containers).cast();
            assert_eq!((t.enumerate_container_info)(this, provider, context, Some(collect_container)), S_OK);
            assert_eq!(containers, [("slot/1".to_owned(), "Chapter 1".to_owned(), 2, 13)]);
            containers.clear();
            assert_eq!((t.get_container_info)(this, provider, c"missing".as_ptr(), context, Some(collect_container)), S_OK);
            assert!(containers.is_empty(), "no callback for a container that isn't there");
            assert_eq!((t.enumerate_container_info_by_name)(this, provider, c"slot".as_ptr(), context, Some(collect_container)), S_OK);
            assert_eq!(containers.len(), 1);

            let mut blobs: Vec<(String, u32)> = Vec::new();
            assert_eq!((t.enumerate_blob_info)(this, container, (&raw mut blobs).cast(), Some(collect_blob)), S_OK);
            assert_eq!(blobs, [("body".to_owned(), 10), ("head".to_owned(), 3)]);

            let mut buffer = vec![0u64; 16];
            let mut count = 0;
            let size = buffer.len() * 8;
            let out = buffer.as_mut_ptr().cast::<Blob>();
            assert_eq!((t.read_blob_data)(this, container, std::ptr::null(), &mut count, 8, out), E_GS_PROVIDED_BUFFER_TOO_SMALL);
            let names = [c"head".as_ptr()];
            count = 1;
            assert_eq!((t.read_blob_data)(this, container, names.as_ptr(), &mut count, size, out), S_OK);
            assert_eq!(count, 1);
            let blob = *out;
            assert_eq!(CStr::from_ptr(blob.info.name), c"head");
            assert_eq!(std::slice::from_raw_parts(blob.data, blob.info.size as usize), b"abc");
            assert!((blob.data as usize) < out as usize + size, "the bytes are in the title's buffer");
            let names = [c"nothere".as_ptr()];
            count = 1;
            assert_eq!((t.read_blob_data)(this, container, names.as_ptr(), &mut count, size, out), E_GS_BLOB_NOT_FOUND);

            assert_eq!((t.get_remaining_quota)(this, provider, &mut quota), S_OK);
            assert_eq!(quota, QUOTA as i64 - 13);
            (t.close_container)(this, container);
            assert_eq!((t.delete_container)(this, provider, c"slot/1".as_ptr()), S_OK);
            containers.clear();
            assert_eq!((t.enumerate_container_info)(this, provider, (&raw mut containers).cast(), Some(collect_container)), S_OK);
            assert!(containers.is_empty());
            (t.close_provider)(this, provider);
        }
    }

    #[test]
    fn saves_are_one_players() {
        let player = Player(Mutex::new(None));
        let (a, b, c) = (0x10 as *mut c_void, 0x20 as *mut c_void, 0x30 as *mut c_void);
        let same = |x: usize, y: usize| (x, y) == (0x10, 0x20);
        assert_eq!(player.admit(std::ptr::null_mut(), same, Some), Err(E_INVALIDARG));
        assert_eq!(player.admit(a, same, Some), Ok(()), "the first user");
        assert_eq!(player.admit(a, same, Some), Ok(()));
        assert_eq!(player.admit(b, same, Some), Ok(()), "another handle of the same user");
        assert_eq!(player.admit(c, same, Some), Err(E_GS_NO_ACCESS), "never another user's saves");
        let none = Player(Mutex::new(None));
        assert_eq!(none.admit(a, same, |_| None), Err(E_FAIL), "no handle to keep");
        assert_eq!(none.admit(c, same, Some), Ok(()));
    }

    #[test]
    fn providers_of_one_folder_share_a_store() {
        crate::gameruntime::win::tests::test_folder();
        let (a, b) = (open_provider(USER, SCID.as_ptr()).unwrap(), open_provider(USER, SCID.as_ptr()).unwrap());
        assert!(Arc::ptr_eq(&a, &b), "one store, so one commit at a time");
        assert!(!Arc::ptr_eq(&a, &open_provider(USER, c"00000000-0000-0000-0000-0000ffffffff".as_ptr()).unwrap()));
    }

    #[test]
    fn an_asynchronous_call_needs_a_block() {
        crate::gameruntime::win::tests::test_folder();
        let t = SAVE.table;
        let mut provider = std::ptr::null_mut();
        // SAFETY: the object and handles of this test.
        unsafe {
            assert_eq!((t.initialize_provider)(this(), USER, SCID.as_ptr(), 0, &mut provider), S_OK);
            assert_eq!((t.get_remaining_quota_async)(this(), provider, std::ptr::null_mut()), E_INVALIDARG);
            assert_eq!((t.initialize_provider_async)(this(), USER, SCID.as_ptr(), 0, std::ptr::null_mut()), E_INVALIDARG);
            assert_eq!((t.unknown[0])(this()), E_NOTIMPL);
            (t.close_provider)(this(), provider);
        }
    }
}
