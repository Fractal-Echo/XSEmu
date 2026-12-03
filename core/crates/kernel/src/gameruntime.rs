//! The game runtime's classes the Core answers itself, in front of the PC's (`kernel.gameruntime =
//! host`). A title asks `xgameruntime.dll`'s `QueryApiImpl` for each API family's object by class
//! id; the Core's `QueryApiImpl` answers persistent local storage and saves (`gamesave.rs`) from a
//! folder of the title's own in the sandbox, and passes every other class to the PC's runtime.
//!
//! Saves never reach the PC's Gaming Services, which would sync them with the player's real cloud
//! saves and keep them in a folder outside the sandbox: a save class the Core doesn't answer fails,
//! it never falls through. The class and interface ids and the method order are the runtime's ABI,
//! as the xgameruntime-docs project records them (THIRD_PARTY.md).
#![cfg_attr(not(windows), allow(dead_code))]

use std::path::PathBuf;
use std::sync::OnceLock;

/// The save classes: the Core answers them or they fail.
pub(crate) const XGAMESAVE: u128 = 0x704c3f58_e629_4cc2_b197_30511b996fe2;
const XPERSISTENTLOCALSTORAGE: u128 = 0xf4faf4d4_2d04_4fce_b3e0_474a713a3e84;
/// `IXPersistentLocalStorageImpl` 1 to 3; each adds to the one before.
const PLS_INTERFACES: [u128; 3] = [XPERSISTENTLOCALSTORAGE, 0xd29411df_0794_4553_8b27_95fc02d0f75d, 0x41a4e10c_5a7e_41d9_8c37_37bde62a07d6];
pub(crate) const IUNKNOWN: u128 = 0x00000000_0000_0000_c000_000000000046;
/// The threading class, the PC runtime's XAsync, which completes the Core's asynchronous calls.
const XTHREADING: u128 = 0x073b7dcb_1fcf_4030_94be_e3c9eb623428;
/// The user class, the PC runtime's: the Core's saves keep one user's.
const XUSER: u128 = 0x01acd177_91f9_4763_a38e_ccbb55ce32e0;

/// Who answers a class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    PersistentLocalStorage,
    Save,
    Host,
}

fn answer(class: u128) -> Answer {
    match class {
        XPERSISTENTLOCALSTORAGE => Answer::PersistentLocalStorage,
        XGAMESAVE => Answer::Save,
        _ => Answer::Host,
    }
}

/// The sandbox and the title's save folder in it.
static FOLDER: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();

/// The title's own save folder, in the sandbox (`<sandbox>\saves\<title id>`), once per process.
/// Until it is set, the save classes fail.
pub fn set_folder(sandbox: PathBuf, folder: PathBuf) -> Result<(), String> {
    FOLDER.set((sandbox, folder)).map_err(|_| "the save folder is already set".to_owned())
}

/// The bytes the files under `folder` hold.
pub(crate) fn used(folder: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(folder) else { return 0 };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => used(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map_or(0, |m| m.len()),
            _ => 0,
        })
        .sum()
}

#[cfg(windows)]
pub use self::win::exports;

#[cfg(windows)]
pub(crate) mod win {
    use std::ffi::c_void;

    use windows::core::GUID;

    use super::*;
    use crate::{Export, Name};

    pub(crate) type Hresult = i32;
    pub(crate) const S_OK: Hresult = 0;
    pub(crate) const E_NOTIMPL: Hresult = 0x8000_4001_u32 as i32;
    pub(crate) const E_NOINTERFACE: Hresult = 0x8000_4002_u32 as i32;
    pub(crate) const E_POINTER: Hresult = 0x8000_4003_u32 as i32;
    pub(crate) const E_FAIL: Hresult = 0x8000_4005_u32 as i32;
    pub(crate) const E_INVALIDARG: Hresult = 0x8007_0057_u32 as i32;
    /// What the runtime answers for a class it doesn't have: `HRESULT_FROM_WIN32(ERROR_NOT_SUPPORTED)`.
    pub(crate) const NOT_SUPPORTED: Hresult = 0x8007_0032_u32 as i32;

    type QueryApiImpl = unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> Hresult;

    pub fn exports() -> Vec<Export> {
        vec![Export { family: "xgameruntime", name: "QueryApiImpl", address: query_api_impl as *const () as u64 }]
    }

    /// The PC runtime's `QueryApiImpl`, only while the PC's runtime answers (`kernel.gameruntime`).
    fn host_query() -> Option<QueryApiImpl> {
        if crate::game_runtime() != crate::GameRuntime::Host {
            return None;
        }
        let at = crate::host::lookup("xgameruntime.dll", Name::Name("QueryApiImpl"))?;
        // SAFETY: the PC runtime's `QueryApiImpl`, whose signature this is.
        Some(unsafe { std::mem::transmute::<u64, QueryApiImpl>(at) })
    }

    extern "system" fn query_api_impl(class: *const GUID, interface: *const GUID, out: *mut *mut c_void) -> Hresult {
        if class.is_null() || interface.is_null() || out.is_null() {
            return E_POINTER;
        }
        // SAFETY: the caller's ids and out-pointer, checked non-null.
        let (class, interface) = unsafe { ((*class).to_u128(), (*interface).to_u128()) };
        let answer = answer(class);
        if answer != Answer::Host {
            static SAID: [std::sync::Once; 2] = [const { std::sync::Once::new() }; 2];
            SAID[usize::from(answer == Answer::Save)].call_once(|| {
                eprintln!("xsemu-core: gameruntime: the title asked for class {class:032x}: {answer:?}, never the PC's runtime");
            });
        }
        match answer {
            Answer::PersistentLocalStorage => {
                let found = PLS_INTERFACES.contains(&interface) || interface == IUNKNOWN;
                let object = if found { (&raw const PLS).cast_mut().cast() } else { std::ptr::null_mut() };
                // SAFETY: as above.
                unsafe { out.write(object) };
                if found { S_OK } else { E_NOINTERFACE }
            }
            Answer::Save => {
                let object = crate::gamesave::object(interface);
                // SAFETY: as above.
                unsafe { out.write(object.unwrap_or(std::ptr::null_mut())) };
                save_result(FOLDER.get().is_some(), object.is_some())
            }
            Answer::Host => match host_query() {
                // SAFETY: the caller's arguments, passed on to the PC runtime.
                Some(host) => unsafe { host(&GUID::from_u128(class), &GUID::from_u128(interface), out) },
                None => NOT_SUPPORTED,
            },
        }
    }

    /// Persistent local storage: `<save folder>\pls\`, made on first use. None when a folder on
    /// the way is a junction or link, which could lead out of the sandbox.
    fn pls_folder() -> Option<String> {
        let (sandbox, folder) = FOLDER.get()?;
        pls_in(sandbox, folder)
    }

    /// The save class without a save folder fails as a class the runtime doesn't have.
    fn save_result(folder: bool, object: bool) -> Hresult {
        match (folder, object) {
            (false, _) => NOT_SUPPORTED,
            (true, true) => S_OK,
            (true, false) => E_NOINTERFACE,
        }
    }

    fn pls_in(sandbox: &std::path::Path, folder: &std::path::Path) -> Option<String> {
        made_in(sandbox, &folder.join("pls")).map(|path| format!("{path}\\"))
    }

    /// `<save folder>\\<rest>`, made if it isn't there, as a Windows path; None without a save
    /// folder or when a folder on the way is a junction or link.
    pub(crate) fn save_folder(rest: &[&str]) -> Option<PathBuf> {
        let (sandbox, folder) = FOLDER.get()?;
        let path = rest.iter().fold(folder.clone(), |p, r| p.join(r));
        made_in(sandbox, &path).map(PathBuf::from)
    }

    /// Makes `path`, which must be in `sandbox`, without following a junction or link on the way.
    fn made_in(sandbox: &std::path::Path, folder: &std::path::Path) -> Option<String> {
        let windows = |p: &std::path::Path| Some(p.to_str()?.replace('/', "\\").trim_end_matches('\\').to_owned());
        let (base, path) = (windows(sandbox)?, windows(folder)?);
        let inside = path.strip_prefix(&base).is_some_and(|rest| rest.starts_with('\\'));
        if !inside || crate::files::crosses_link(&base, &path) {
            return None;
        }
        std::fs::create_dir_all(&path).ok()?;
        (!crate::files::crosses_link(&base, &path)).then_some(path)
    }

    /// `IXPersistentLocalStorageImpl3`: `IUnknown`, then the family's functions in order.
    #[repr(C)]
    struct PlsTable {
        query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> Hresult,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        get_path_size: unsafe extern "system" fn(*mut c_void, *mut usize) -> Hresult,
        get_path: unsafe extern "system" fn(*mut c_void, usize, *mut u8, *mut usize) -> Hresult,
        get_space_info: unsafe extern "system" fn(*mut c_void, *mut SpaceInfo) -> Hresult,
        prompt_for_space_async: unsafe extern "system" fn(*mut c_void, u64, *mut c_void) -> Hresult,
        prompt_for_space_result: unsafe extern "system" fn(*mut c_void, *mut c_void) -> Hresult,
        mount_for_package: unsafe extern "system" fn(*mut c_void, *const u8, *mut *mut c_void) -> Hresult,
    }

    #[repr(C)]
    struct Object<T: 'static> {
        table: &'static T,
    }

    // SAFETY: the object is immutable: a pointer to a table of functions.
    unsafe impl<T> Sync for Object<T> {}

    static PLS: Object<PlsTable> = Object {
        table: &PlsTable {
            query_interface: pls_query_interface,
            add_ref,
            release,
            get_path_size,
            get_path,
            get_space_info,
            prompt_for_space_async,
            prompt_for_space_result,
            mount_for_package,
        },
    };

    /// `XPersistentLocalStorageSpaceInfo`.
    #[repr(C)]
    struct SpaceInfo {
        available_free_bytes: u64,
        total_free_bytes: u64,
        used_bytes: u64,
        total_bytes: u64,
    }

    unsafe extern "system" fn pls_query_interface(this: *mut c_void, interface: *const GUID, out: *mut *mut c_void) -> Hresult {
        if interface.is_null() || out.is_null() {
            return E_POINTER;
        }
        // SAFETY: the caller's id and out-pointer, checked non-null.
        let interface = unsafe { (*interface).to_u128() };
        let found = PLS_INTERFACES.contains(&interface) || interface == IUNKNOWN;
        // SAFETY: as above.
        unsafe { out.write(if found { this } else { std::ptr::null_mut() }) };
        if found { S_OK } else { E_NOINTERFACE }
    }

    /// The objects are static: counting references changes nothing.
    unsafe extern "system" fn add_ref(_: *mut c_void) -> u32 {
        1
    }

    unsafe extern "system" fn release(_: *mut c_void) -> u32 {
        1
    }

    unsafe extern "system" fn get_path_size(_: *mut c_void, size: *mut usize) -> Hresult {
        if size.is_null() {
            return E_INVALIDARG;
        }
        let Some(path) = pls_folder() else { return E_FAIL };
        // SAFETY: the caller's out-pointer, checked non-null.
        unsafe { size.write(path.len() + 1) };
        S_OK
    }

    /// The folder as UTF-8 with its terminator; a buffer too small for it is `E_FAIL`, as on the
    /// console.
    unsafe extern "system" fn get_path(_: *mut c_void, size: usize, path: *mut u8, used: *mut usize) -> Hresult {
        if path.is_null() {
            return E_INVALIDARG;
        }
        let Some(folder) = pls_folder() else { return E_FAIL };
        if size < folder.len() + 1 {
            return E_FAIL;
        }
        // SAFETY: the caller's buffer of `size` bytes, which holds the path and its terminator.
        unsafe {
            std::ptr::copy_nonoverlapping(folder.as_ptr(), path, folder.len());
            path.add(folder.len()).write(0);
            if !used.is_null() {
                used.write(folder.len() + 1);
            }
        }
        S_OK
    }

    unsafe extern "system" fn get_space_info(_: *mut c_void, info: *mut SpaceInfo) -> Hresult {
        if info.is_null() {
            return E_INVALIDARG;
        }
        let Some(folder) = pls_folder() else { return E_FAIL };
        let Some((available, _, free)) = crate::files::disk_space(&folder) else { return E_FAIL };
        let used_bytes = used(std::path::Path::new(&folder));
        // SAFETY: the caller's out-pointer, checked non-null.
        unsafe {
            info.write(SpaceInfo {
                available_free_bytes: available,
                total_free_bytes: free,
                used_bytes,
                total_bytes: used_bytes + available,
            })
        };
        S_OK
    }

    /// The PC runtime's XAsync, which completes the Core's asynchronous calls on the title's queue.
    pub(crate) struct Threading(*mut *const usize);

    // SAFETY: the PC runtime's threading object, which it keeps for the process.
    unsafe impl Send for Threading {}
    // SAFETY: as above.
    unsafe impl Sync for Threading {}

    /// `IXThreadingImpl`'s slots after `IUnknown`: `XAsyncGetStatus`, `XAsyncRun`, `XAsyncBegin`,
    /// `XAsyncSchedule`, `XAsyncComplete` and `XAsyncGetResult`.
    const ASYNC_GET_STATUS: usize = 3;
    const ASYNC_RUN: usize = 6;
    const ASYNC_BEGIN: usize = 7;
    const ASYNC_SCHEDULE: usize = 9;
    const ASYNC_COMPLETE: usize = 10;
    const ASYNC_GET_RESULT: usize = 11;

    /// `XAsyncProvider`: called with an `XAsyncOp` and the call's `XAsyncProviderData`.
    pub(crate) type Provider = unsafe extern "system" fn(u32, *mut ProviderData) -> Hresult;

    #[repr(C)]
    pub(crate) struct ProviderData {
        pub(crate) async_block: *mut c_void,
        pub(crate) buffer_size: usize,
        pub(crate) buffer: *mut c_void,
        pub(crate) context: *mut c_void,
    }

    /// The PC runtime's users (`IXUserImpl`), which the Core's saves compare handles with.
    pub(crate) struct Users(*mut *const usize);

    // SAFETY: the PC runtime's user object, which it keeps for the process.
    unsafe impl Send for Users {}
    // SAFETY: as above.
    unsafe impl Sync for Users {}

    /// `IXUserImpl`'s slots after `IUnknown`: `XUserDuplicateHandle`, `XUserCloseHandle`,
    /// `XUserCompare`.
    const USER_DUPLICATE: usize = 3;
    const USER_COMPARE: usize = 5;

    pub(crate) fn users() -> Option<&'static Users> {
        static USERS: OnceLock<Option<Users>> = OnceLock::new();
        USERS
            .get_or_init(|| {
                let host = host_query()?;
                let mut object = std::ptr::null_mut();
                let class = GUID::from_u128(XUSER);
                // SAFETY: asks the PC runtime for its user object.
                let hr = unsafe { host(&class, &class, &mut object) };
                (hr >= 0 && !object.is_null()).then(|| Users(object.cast()))
            })
            .as_ref()
    }

    impl Users {
        /// # Safety
        /// `slot` holds a method of this signature.
        unsafe fn method<F: Copy>(&self, slot: usize) -> F {
            // SAFETY: the object's first field is its table; the caller names the slot's type.
            unsafe { std::mem::transmute_copy(&*(*self.0).add(slot)) }
        }

        /// Whether two of the title's user handles are one user (`XUserCompare` is 0).
        pub(crate) fn same(&self, a: *mut c_void, b: *mut c_void) -> bool {
            type Compare = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> i32;
            // SAFETY: `XUserCompare`'s slot, with the title's handles.
            unsafe { self.method::<Compare>(USER_COMPARE)(self.0.cast(), a, b) == 0 }
        }

        /// A handle of the Core's own to the same user, kept after the title closes its own.
        pub(crate) fn duplicate(&self, user: *mut c_void) -> Option<*mut c_void> {
            type Duplicate = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> Hresult;
            let mut out = std::ptr::null_mut();
            // SAFETY: `XUserDuplicateHandle`'s slot, with the title's handle and an out-pointer.
            let hr = unsafe { self.method::<Duplicate>(USER_DUPLICATE)(self.0.cast(), user, &mut out) };
            (hr >= 0 && !out.is_null()).then_some(out)
        }
    }

    pub(crate) fn threading() -> Option<&'static Threading> {
        static THREADING: OnceLock<Option<Threading>> = OnceLock::new();
        THREADING
            .get_or_init(|| {
                let host = host_query()?;
                let mut object = std::ptr::null_mut();
                let class = GUID::from_u128(XTHREADING);
                // SAFETY: asks the PC runtime for its threading object.
                let hr = unsafe { host(&class, &class, &mut object) };
                (hr >= 0 && !object.is_null()).then(|| Threading(object.cast()))
            })
            .as_ref()
    }

    impl Threading {
        /// # Safety
        /// `slot` holds a method of this signature.
        unsafe fn method<F: Copy>(&self, slot: usize) -> F {
            // SAFETY: the object's first field is its table; the caller names the slot's type.
            unsafe { std::mem::transmute_copy(&*(*self.0).add(slot)) }
        }

        fn run(&self, async_block: *mut c_void, work: unsafe extern "system" fn(*mut c_void) -> Hresult) -> Hresult {
            type Run = unsafe extern "system" fn(*mut c_void, *mut c_void, unsafe extern "system" fn(*mut c_void) -> Hresult) -> Hresult;
            // SAFETY: `XAsyncRun`'s slot, called on the runtime's object with the title's block.
            unsafe { self.method::<Run>(ASYNC_RUN)(self.0.cast(), async_block, work) }
        }

        pub(crate) fn begin(&self, async_block: *mut c_void, context: *mut c_void, identity: *const c_void, provider: Provider) -> Hresult {
            type Begin = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *const c_void, *const u8, Provider) -> Hresult;
            // SAFETY: `XAsyncBegin`'s slot, with the title's block and the Core's provider.
            unsafe { self.method::<Begin>(ASYNC_BEGIN)(self.0.cast(), async_block, context, identity, std::ptr::null(), provider) }
        }

        pub(crate) fn schedule(&self, async_block: *mut c_void) -> Hresult {
            type Schedule = unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> Hresult;
            // SAFETY: `XAsyncSchedule`'s slot, with no delay.
            unsafe { self.method::<Schedule>(ASYNC_SCHEDULE)(self.0.cast(), async_block, 0) }
        }

        pub(crate) fn complete(&self, async_block: *mut c_void, result: Hresult, size: usize) {
            type Complete = unsafe extern "system" fn(*mut c_void, *mut c_void, Hresult, usize);
            // SAFETY: `XAsyncComplete`'s slot.
            unsafe { self.method::<Complete>(ASYNC_COMPLETE)(self.0.cast(), async_block, result, size) }
        }

        pub(crate) fn result(
            &self,
            async_block: *mut c_void,
            identity: *const c_void,
            size: usize,
            buffer: *mut c_void,
            used: *mut usize,
        ) -> Hresult {
            type Result = unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, usize, *mut c_void, *mut usize) -> Hresult;
            // SAFETY: `XAsyncGetResult`'s slot, with the title's buffer.
            unsafe { self.method::<Result>(ASYNC_GET_RESULT)(self.0.cast(), async_block, identity, size, buffer, used) }
        }

        fn status(&self, async_block: *mut c_void) -> Hresult {
            type Status = unsafe extern "system" fn(*mut c_void, *mut c_void, u8) -> Hresult;
            // SAFETY: `XAsyncGetStatus`'s slot, without waiting.
            unsafe { self.method::<Status>(ASYNC_GET_STATUS)(self.0.cast(), async_block, 0) }
        }
    }

    unsafe extern "system" fn granted(_: *mut c_void) -> Hresult {
        S_OK
    }

    /// The space a title asks for is the PC's disk: the prompt is granted at once, with no UI.
    unsafe extern "system" fn prompt_for_space_async(_: *mut c_void, _requested: u64, async_block: *mut c_void) -> Hresult {
        if async_block.is_null() {
            return E_INVALIDARG;
        }
        match threading() {
            Some(t) => t.run(async_block, granted),
            None => E_NOTIMPL,
        }
    }

    unsafe extern "system" fn prompt_for_space_result(_: *mut c_void, async_block: *mut c_void) -> Hresult {
        if async_block.is_null() {
            return E_INVALIDARG;
        }
        threading().map_or(E_NOTIMPL, |t| t.status(async_block))
    }

    /// Another package's storage isn't the title's to mount.
    unsafe extern "system" fn mount_for_package(_: *mut c_void, _package: *const u8, handle: *mut *mut c_void) -> Hresult {
        if !handle.is_null() {
            // SAFETY: the caller's out-pointer, checked non-null.
            unsafe { handle.write(std::ptr::null_mut()) };
        }
        E_NOTIMPL
    }

    #[cfg(test)]
    pub(crate) mod tests {
        use super::*;

        fn query(class: u128, interface: u128) -> (Hresult, *mut c_void) {
            let mut out = std::ptr::dangling_mut::<c_void>();
            let hr = query_api_impl(&GUID::from_u128(class), &GUID::from_u128(interface), &mut out);
            (hr, out)
        }

        /// The save folder every test in the process shares; set once, never removed while tests run.
        pub(crate) fn test_folder() -> &'static (PathBuf, PathBuf) {
            let root = std::env::temp_dir().join(format!("xsemu-saves-{}", std::process::id()));
            let _ = set_folder(root.clone(), root.join("saves").join("1A2B3C4D"));
            FOLDER.get().unwrap()
        }

        #[test]
        fn the_save_classes_never_reach_the_pcs_runtime() {
            assert_eq!(save_result(false, false), NOT_SUPPORTED, "no save folder: refused, not passed on");
            assert_eq!(save_result(false, true), NOT_SUPPORTED);
            test_folder();
            assert_eq!(query(XGAMESAVE, XGAMESAVE), (S_OK, crate::gamesave::object(XGAMESAVE).unwrap()), "the Core's own");
            assert_eq!(query(XGAMESAVE, 0x1234), (E_NOINTERFACE, std::ptr::null_mut()));
            let (hr, object) = query(XPERSISTENTLOCALSTORAGE, PLS_INTERFACES[2]);
            assert_eq!((hr, object), (S_OK, (&raw const PLS).cast_mut().cast()), "the Core's own");
            assert_eq!(query(XPERSISTENTLOCALSTORAGE, 0x1234), (E_NOINTERFACE, std::ptr::null_mut()));
        }

        #[test]
        fn persistent_local_storage_is_a_folder_in_the_sandbox() {
            test_folder();
            let pls = (&raw const PLS).cast_mut().cast::<c_void>();
            let mut size = 0;
            // SAFETY: the object and out-pointers of this test.
            unsafe {
                assert_eq!(get_path_size(pls, &mut size), S_OK);
                let mut path = vec![0xffu8; size];
                let mut used = 0;
                assert_eq!(get_path(pls, size - 1, path.as_mut_ptr(), &mut used), E_FAIL, "a short buffer");
                assert_eq!(get_path(pls, size, path.as_mut_ptr(), &mut used), S_OK);
                assert_eq!((used, path[size - 1]), (size, 0));
                let path = std::str::from_utf8(&path[..size - 1]).unwrap();
                let expected = FOLDER.get().unwrap().1.join("pls");
                assert_eq!(path, format!("{}\\", expected.display()));
                assert!(expected.is_dir());
                std::fs::write(expected.join("a.bin"), [0u8; 100]).unwrap();
                let mut info = SpaceInfo { available_free_bytes: 0, total_free_bytes: 0, used_bytes: 0, total_bytes: 0 };
                assert_eq!(get_space_info(pls, &mut info), S_OK);
                assert_eq!(info.used_bytes, 100);
                assert!(info.total_bytes >= 100 && info.available_free_bytes > 0);
                let mut handle = std::ptr::dangling_mut::<c_void>();
                assert_eq!(mount_for_package(pls, c"Other.Title".as_ptr().cast(), &mut handle), E_NOTIMPL);
                assert!(handle.is_null());
            }
        }

        #[test]
        fn persistent_local_storage_never_follows_a_junction_out_of_the_sandbox() {
            let root = std::env::temp_dir().join(format!("xsemu-saves-junction-{}", std::process::id()));
            let (sandbox, outside) = (root.join("sandbox"), root.join("outside"));
            std::fs::create_dir_all(sandbox.join("saves")).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            let link = sandbox.join("saves").join("1A2B3C4D");
            let made = std::process::Command::new("cmd").arg("/C").arg("mklink").arg("/J").arg(&link).arg(&outside).output().unwrap();
            assert!(made.status.success(), "mklink /J");
            assert_eq!(pls_in(&sandbox, &link), None);
            assert!(!outside.join("pls").exists(), "nothing made through the junction");
            assert!(pls_in(&sandbox, &sandbox.join("saves").join("ABCD")).is_some());
            assert_eq!(pls_in(&sandbox, &root.join("elsewhere")), None, "outside the sandbox");
            let _ = std::fs::remove_dir(&link);
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_runtimes_other_classes_go_to_the_pc() {
        assert_eq!(answer(XPERSISTENTLOCALSTORAGE), Answer::PersistentLocalStorage);
        assert_eq!(answer(XGAMESAVE), Answer::Save);
        assert_eq!(answer(XTHREADING), Answer::Host);
    }
}
