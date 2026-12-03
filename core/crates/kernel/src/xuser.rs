//! `XUser` (`IXUserImpl` and `IXUserGamertagImpl`), the Core's own: one offline player, signed in
//! from the start. The PC's runtime only adds a user its Gaming Services account picker has signed
//! in for a registered game, so a title it runs adds none and waits at its own sign-in prompt. The
//! Core's player has no account: nothing it does reaches the network, so its tokens and gamer
//! picture fail as offline. Asynchronous calls complete on the title's queue through the PC
//! runtime's XAsync, as the save class's do.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::core::GUID;

use crate::gameruntime::win::{E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_POINTER, Hresult, S_OK};
use crate::gameruntime::{IUNKNOWN, XUSER};
use crate::gamesave::{Payload, async_result, run_async};

/// `IXUserImpl` 2 to 6; each adds to the one before, so one table answers them all.
const XUSER_LATER: [u128; 5] = [
    0xeb9bf948_18dc_4d82_bbcc_40e0a809c4c0,
    0x1bf2f8c5_d507_4e52_bb05_f726d0e71161,
    0x079415e3_6727_437f_8e9d_8f8f9b2439f7,
    0x26f3c674_a2fe_44fa_b6c4_a323bc94ff53,
    0x5131d685_4394_4ee6_8c18_bfb5d4aef1ff,
];
/// `IXUserGamertagImpl`.
const XUSER_GAMERTAG: u128 = 0xcef4fac0_7676_4a94_a119_4c43f9eb5b74;

const E_GAMEUSER_DEFERRAL_NOT_AVAILABLE: Hresult = 0x8924_5103_u32 as i32;
const E_GAMEUSER_USER_NOT_FOUND: Hresult = 0x8924_5104_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INSUFFICIENT_BUFFER)`.
const E_NOT_SUFFICIENT_BUFFER: Hresult = 0x8007_007a_u32 as i32;
/// What a call that needs the network fails with: `HRESULT_FROM_WIN32(ERROR_NETWORK_UNREACHABLE)`.
const E_OFFLINE: Hresult = 0x8007_04cf_u32 as i32;

/// The player's local id, Xbox user id and gamertag.
const LOCAL_ID: u64 = 1;
const XUID: u64 = 0x0009_0000_0000_0001;
const GAMERTAG: &str = "Player";

/// `XUserState::SignedIn`, `XUserAgeGroup::Adult`.
const SIGNED_IN: u32 = 0;
const ADULT: u32 = 3;
/// `XUserGamertagComponent`: classic, modern, modern suffix, unique modern; each one's size
/// with its terminator.
const GAMERTAG_SIZES: [usize; 4] = [16, 97, 15, 101];

/// The player's handle: every handle the Core gives is this one address, so a duplicate is the
/// same handle and closing one changes nothing.
static PLAYER: u8 = 0;

pub(crate) fn player() -> *mut c_void {
    (&raw const PLAYER).cast_mut().cast()
}

fn known(user: *mut c_void) -> bool {
    user == player()
}

/// The user object for `interface`, or None for an interface the Core doesn't have.
pub(crate) fn object(interface: u128) -> Option<*mut c_void> {
    match interface {
        XUSER | IUNKNOWN => Some((&raw const USER).cast_mut().cast()),
        i if XUSER_LATER.contains(&i) => Some((&raw const USER).cast_mut().cast()),
        XUSER_GAMERTAG => Some((&raw const NAMES).cast_mut().cast()),
        _ => None,
    }
}

/// The text of a gamertag component, or why it can't be given in `size` bytes.
fn gamertag(component: u32) -> Option<&'static str> {
    GAMERTAG_SIZES.get(component as usize).map(|_| if component == 2 { "" } else { GAMERTAG })
}

type This = *mut c_void;
type Handle = *mut c_void;
type Block = *mut c_void;

/// `IXUserImpl6`: `IUnknown`, then the family's functions in order.
#[repr(C)]
struct UserTable {
    query_interface: unsafe extern "system" fn(This, *const GUID, *mut *mut c_void) -> Hresult,
    add_ref: unsafe extern "system" fn(This) -> u32,
    release: unsafe extern "system" fn(This) -> u32,
    duplicate_handle: unsafe extern "system" fn(This, Handle, *mut Handle) -> Hresult,
    close_handle: unsafe extern "system" fn(This, Handle),
    compare: unsafe extern "system" fn(This, Handle, Handle) -> i32,
    get_max_users: unsafe extern "system" fn(This, *mut u32) -> Hresult,
    add_async: unsafe extern "system" fn(This, u32, Block) -> Hresult,
    add_result: unsafe extern "system" fn(This, Block, *mut Handle) -> Hresult,
    get_local_id: unsafe extern "system" fn(This, Handle, *mut u64) -> Hresult,
    find_user_by_local_id: unsafe extern "system" fn(This, u64, *mut Handle) -> Hresult,
    get_id: unsafe extern "system" fn(This, Handle, *mut u64) -> Hresult,
    find_user_by_id: unsafe extern "system" fn(This, u64, *mut Handle) -> Hresult,
    get_is_guest: unsafe extern "system" fn(This, Handle, *mut u8) -> Hresult,
    get_state: unsafe extern "system" fn(This, Handle, *mut u32) -> Hresult,
    unknown: unsafe extern "system" fn(This) -> Hresult,
    get_gamer_picture_async: unsafe extern "system" fn(This, Handle, u32, Block) -> Hresult,
    get_gamer_picture_result_size: unsafe extern "system" fn(This, Block, *mut usize) -> Hresult,
    get_gamer_picture_result: unsafe extern "system" fn(This, Block, usize, *mut c_void, *mut usize) -> Hresult,
    get_age_group: unsafe extern "system" fn(This, Handle, *mut u32) -> Hresult,
    check_privilege: unsafe extern "system" fn(This, Handle, u32, u32, *mut u8, *mut u32) -> Hresult,
    resolve_privilege_with_ui_async: unsafe extern "system" fn(This, Handle, u32, u32, Block) -> Hresult,
    resolve_privilege_with_ui_result: unsafe extern "system" fn(This, Block) -> Hresult,
    get_token_and_signature_async: unsafe extern "system" fn(
        This,
        Handle,
        u32,
        *const c_void,
        *const c_void,
        usize,
        *const c_void,
        usize,
        *const c_void,
        Block,
    ) -> Hresult,
    get_token_and_signature_result_size: unsafe extern "system" fn(This, Block, *mut usize) -> Hresult,
    get_token_and_signature_result: unsafe extern "system" fn(This, Block, usize, *mut c_void, *mut *mut c_void, *mut usize) -> Hresult,
    get_token_and_signature_utf16_async: unsafe extern "system" fn(
        This,
        Handle,
        u32,
        *const c_void,
        *const c_void,
        usize,
        *const c_void,
        usize,
        *const c_void,
        Block,
    ) -> Hresult,
    get_token_and_signature_utf16_result_size: unsafe extern "system" fn(This, Block, *mut usize) -> Hresult,
    get_token_and_signature_utf16_result:
        unsafe extern "system" fn(This, Block, usize, *mut c_void, *mut *mut c_void, *mut usize) -> Hresult,
    resolve_issue_with_ui_async: unsafe extern "system" fn(This, Handle, *const c_void, Block) -> Hresult,
    resolve_issue_with_ui_result: unsafe extern "system" fn(This, Block) -> Hresult,
    resolve_issue_with_ui_utf16_async: unsafe extern "system" fn(This, Handle, *const c_void, Block) -> Hresult,
    resolve_issue_with_ui_utf16_result: unsafe extern "system" fn(This, Block) -> Hresult,
    register_for_change_event: unsafe extern "system" fn(This, *mut c_void, *mut c_void, *mut c_void, *mut u64) -> Hresult,
    unregister_for_change_event: unsafe extern "system" fn(This, u64, u8) -> u8,
    get_sign_out_deferral: unsafe extern "system" fn(This, *mut *mut c_void) -> Hresult,
    close_sign_out_deferral_handle: unsafe extern "system" fn(This, *mut c_void),
    add_by_id_with_ui_async: unsafe extern "system" fn(This, u64, Block) -> Hresult,
    add_by_id_with_ui_result: unsafe extern "system" fn(This, Block, *mut Handle) -> Hresult,
    get_msa_token_silently_async: unsafe extern "system" fn(This, Handle, u32, *const c_void, Block) -> Hresult,
    get_msa_token_silently_result: unsafe extern "system" fn(This, Block, usize, *mut c_void, *mut usize) -> Hresult,
    get_msa_token_silently_result_size: unsafe extern "system" fn(This, Block, *mut usize) -> Hresult,
    is_store_user: unsafe extern "system" fn(This, Handle) -> u8,
    remote_connect_set_event_handlers: unsafe extern "system" fn(This, *mut c_void, *const c_void) -> Hresult,
    remote_connect_cancel_prompt: unsafe extern "system" fn(This, *mut c_void) -> Hresult,
    spop_prompt_set_event_handlers: unsafe extern "system" fn(This, *mut c_void, *const c_void, *mut c_void) -> Hresult,
    spop_prompt_complete: unsafe extern "system" fn(This, *mut c_void, u32) -> Hresult,
    is_sign_out_present: unsafe extern "system" fn(This) -> u8,
    sign_out_async: unsafe extern "system" fn(This) -> Hresult,
    sign_out_result: unsafe extern "system" fn(This) -> Hresult,
}

/// `IXUserGamertagImpl`.
#[repr(C)]
struct GamertagTable {
    query_interface: unsafe extern "system" fn(This, *const GUID, *mut *mut c_void) -> Hresult,
    add_ref: unsafe extern "system" fn(This) -> u32,
    release: unsafe extern "system" fn(This) -> u32,
    get_gamertag: unsafe extern "system" fn(This, Handle, u32, usize, *mut u8, *mut usize) -> Hresult,
}

#[repr(C)]
struct Object<T: 'static> {
    table: &'static T,
}

// SAFETY: the object is immutable: a pointer to a table of functions.
unsafe impl<T> Sync for Object<T> {}

static USER: Object<UserTable> = Object {
    table: &UserTable {
        query_interface,
        add_ref,
        release,
        duplicate_handle,
        close_handle,
        compare,
        get_max_users,
        add_async,
        add_result,
        get_local_id,
        find_user_by_local_id,
        get_id,
        find_user_by_id,
        get_is_guest,
        get_state,
        unknown,
        get_gamer_picture_async,
        get_gamer_picture_result_size,
        get_gamer_picture_result,
        get_age_group,
        check_privilege,
        resolve_privilege_with_ui_async,
        resolve_privilege_with_ui_result,
        get_token_and_signature_async,
        get_token_and_signature_result_size,
        get_token_and_signature_result,
        get_token_and_signature_utf16_async: get_token_and_signature_async,
        get_token_and_signature_utf16_result_size: get_token_and_signature_result_size,
        get_token_and_signature_utf16_result: get_token_and_signature_result,
        resolve_issue_with_ui_async,
        resolve_issue_with_ui_result,
        resolve_issue_with_ui_utf16_async: resolve_issue_with_ui_async,
        resolve_issue_with_ui_utf16_result: resolve_issue_with_ui_result,
        register_for_change_event,
        unregister_for_change_event,
        get_sign_out_deferral,
        close_sign_out_deferral_handle,
        add_by_id_with_ui_async,
        add_by_id_with_ui_result,
        get_msa_token_silently_async,
        get_msa_token_silently_result,
        get_msa_token_silently_result_size,
        is_store_user,
        remote_connect_set_event_handlers: no_prompts,
        remote_connect_cancel_prompt: no_prompt,
        spop_prompt_set_event_handlers,
        spop_prompt_complete,
        is_sign_out_present,
        sign_out_async: unknown,
        sign_out_result: unknown,
    },
};

static NAMES: Object<GamertagTable> = Object { table: &GamertagTable { query_interface, add_ref, release, get_gamertag } };

/// Writes `value` through `out`, or fails with `E_POINTER` for a null one.
///
/// # Safety
/// `out` is null or writable.
unsafe fn give<T>(out: *mut T, value: T) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's out-pointer, checked non-null.
    unsafe { out.write(value) };
    S_OK
}

/// Gives the player's handle for a user that is the player, else fails with `E_GAMEUSER_USER_NOT_FOUND`.
///
/// # Safety
/// `out` is null or writable.
unsafe fn find(found: bool, out: *mut Handle) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's out-pointer, checked non-null.
    unsafe { out.write(if found { player() } else { std::ptr::null_mut() }) };
    if found { S_OK } else { E_GAMEUSER_USER_NOT_FOUND }
}

/// Answers a fact about the player through `out`.
///
/// # Safety
/// `out` is null or writable.
unsafe fn about<T>(user: Handle, out: *mut T, value: T) -> Hresult {
    if !known(user) {
        return E_INVALIDARG;
    }
    // SAFETY: the caller's contract.
    unsafe { give(out, value) }
}

unsafe extern "system" fn query_interface(_: This, interface: *const GUID, out: *mut *mut c_void) -> Hresult {
    if interface.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the caller's id and out-pointer, checked non-null.
    let object = object(unsafe { (*interface).to_u128() });
    // SAFETY: as above.
    unsafe { out.write(object.unwrap_or(std::ptr::null_mut())) };
    if object.is_some() { S_OK } else { E_NOINTERFACE }
}

/// The objects are static: counting references changes nothing.
unsafe extern "system" fn add_ref(_: This) -> u32 {
    1
}

unsafe extern "system" fn release(_: This) -> u32 {
    1
}

unsafe extern "system" fn duplicate_handle(_: This, user: Handle, out: *mut Handle) -> Hresult {
    // SAFETY: the caller's out-pointer.
    unsafe { about(user, out, player()) }
}

unsafe extern "system" fn close_handle(_: This, _: Handle) {}

unsafe extern "system" fn compare(_: This, a: Handle, b: Handle) -> i32 {
    match (a as usize).cmp(&(b as usize)) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

unsafe extern "system" fn get_max_users(_: This, out: *mut u32) -> Hresult {
    // SAFETY: the caller's out-pointer.
    unsafe { give(out, 1) }
}

/// Every way of adding a user adds the player at once, with no UI: there is no one else to pick.
unsafe extern "system" fn add_async(_: This, _options: u32, block: Block) -> Hresult {
    run_async(block, add_result as *const c_void, Box::new(|| (S_OK, Payload::Bytes((player() as usize).to_ne_bytes().to_vec()))))
}

unsafe extern "system" fn add_result(_: This, block: Block, out: *mut Handle) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    async_result(block, add_result as *const c_void, size_of::<Handle>(), out.cast(), std::ptr::null_mut())
}

unsafe extern "system" fn get_local_id(_: This, user: Handle, out: *mut u64) -> Hresult {
    // SAFETY: the caller's out-pointer.
    unsafe { about(user, out, LOCAL_ID) }
}

unsafe extern "system" fn find_user_by_local_id(_: This, id: u64, out: *mut Handle) -> Hresult {
    // SAFETY: the caller's out-pointer.
    unsafe { find(id == LOCAL_ID, out) }
}

unsafe extern "system" fn get_id(_: This, user: Handle, out: *mut u64) -> Hresult {
    // SAFETY: the caller's out-pointer.
    unsafe { about(user, out, XUID) }
}

unsafe extern "system" fn find_user_by_id(_: This, id: u64, out: *mut Handle) -> Hresult {
    // SAFETY: the caller's out-pointer.
    unsafe { find(id == XUID, out) }
}

unsafe extern "system" fn get_is_guest(_: This, user: Handle, out: *mut u8) -> Hresult {
    // SAFETY: the caller's out-pointer.
    unsafe { about(user, out, 0) }
}

unsafe extern "system" fn get_state(_: This, user: Handle, out: *mut u32) -> Hresult {
    // SAFETY: the caller's out-pointer.
    unsafe { about(user, out, SIGNED_IN) }
}

/// A slot whose arguments aren't known: it fails without reading them, whatever they are.
unsafe extern "system" fn unknown(_: This) -> Hresult {
    E_NOTIMPL
}

/// A call the network would answer, which fails on the title's queue as offline.
fn offline(user: Handle, block: Block, identity: *const c_void) -> Hresult {
    if !known(user) {
        return E_INVALIDARG;
    }
    run_async(block, identity, Box::new(|| (E_OFFLINE, Payload::None)))
}

/// A call that would show UI, which has nothing to resolve: it succeeds on the title's queue.
fn resolved(user: Handle, block: Block, identity: *const c_void) -> Hresult {
    if !known(user) {
        return E_INVALIDARG;
    }
    run_async(block, identity, Box::new(|| (S_OK, Payload::None)))
}

/// The size of a failed call's result: none, with the call's failure.
///
/// # Safety
/// `size` is null or writable.
unsafe fn no_result_size(block: Block, identity: *const c_void, size: *mut usize) -> Hresult {
    // SAFETY: the caller's out-pointer.
    let hr = unsafe { give(size, 0) };
    if hr < 0 { hr } else { async_result(block, identity, 0, std::ptr::null_mut(), std::ptr::null_mut()) }
}

unsafe extern "system" fn get_gamer_picture_async(_: This, user: Handle, _size: u32, block: Block) -> Hresult {
    offline(user, block, get_gamer_picture_async as *const c_void)
}

unsafe extern "system" fn get_gamer_picture_result_size(_: This, block: Block, size: *mut usize) -> Hresult {
    // SAFETY: the caller's out-pointer.
    unsafe { no_result_size(block, get_gamer_picture_async as *const c_void, size) }
}

unsafe extern "system" fn get_gamer_picture_result(_: This, block: Block, size: usize, buffer: *mut c_void, used: *mut usize) -> Hresult {
    async_result(block, get_gamer_picture_async as *const c_void, size, buffer, used)
}

unsafe extern "system" fn get_age_group(_: This, user: Handle, out: *mut u32) -> Hresult {
    // SAFETY: the caller's out-pointer.
    unsafe { about(user, out, ADULT) }
}

/// The player has every privilege: nothing on the PC restricts it.
unsafe extern "system" fn check_privilege(
    _: This,
    user: Handle,
    _options: u32,
    _privilege: u32,
    has: *mut u8,
    reason: *mut u32,
) -> Hresult {
    if !reason.is_null() {
        // SAFETY: the caller's optional out-pointer, checked non-null.
        unsafe { reason.write(0) };
    }
    // SAFETY: the caller's out-pointer.
    unsafe { about(user, has, 1) }
}

unsafe extern "system" fn resolve_privilege_with_ui_async(_: This, user: Handle, _options: u32, _privilege: u32, block: Block) -> Hresult {
    resolved(user, block, resolve_privilege_with_ui_async as *const c_void)
}

unsafe extern "system" fn resolve_privilege_with_ui_result(_: This, block: Block) -> Hresult {
    async_result(block, resolve_privilege_with_ui_async as *const c_void, 0, std::ptr::null_mut(), std::ptr::null_mut())
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn get_token_and_signature_async(
    _: This,
    user: Handle,
    _options: u32,
    _method: *const c_void,
    _url: *const c_void,
    _header_count: usize,
    _headers: *const c_void,
    _body_size: usize,
    _body: *const c_void,
    block: Block,
) -> Hresult {
    offline(user, block, get_token_and_signature_async as *const c_void)
}

unsafe extern "system" fn get_token_and_signature_result_size(_: This, block: Block, size: *mut usize) -> Hresult {
    // SAFETY: the caller's out-pointer.
    unsafe { no_result_size(block, get_token_and_signature_async as *const c_void, size) }
}

unsafe extern "system" fn get_token_and_signature_result(
    _: This,
    block: Block,
    size: usize,
    buffer: *mut c_void,
    data: *mut *mut c_void,
    used: *mut usize,
) -> Hresult {
    if !data.is_null() {
        // SAFETY: the caller's optional out-pointer, checked non-null.
        unsafe { data.write(std::ptr::null_mut()) };
    }
    async_result(block, get_token_and_signature_async as *const c_void, size, buffer, used)
}

unsafe extern "system" fn resolve_issue_with_ui_async(_: This, user: Handle, _url: *const c_void, block: Block) -> Hresult {
    resolved(user, block, resolve_issue_with_ui_async as *const c_void)
}

unsafe extern "system" fn resolve_issue_with_ui_result(_: This, block: Block) -> Hresult {
    async_result(block, resolve_issue_with_ui_async as *const c_void, 0, std::ptr::null_mut(), std::ptr::null_mut())
}

/// The player never changes, so a change callback is never called; its token is still unique.
unsafe extern "system" fn register_for_change_event(
    _: This,
    _queue: *mut c_void,
    _context: *mut c_void,
    callback: *mut c_void,
    token: *mut u64,
) -> Hresult {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    if callback.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the caller's out-pointer.
    unsafe { give(token, NEXT.fetch_add(1, Ordering::Relaxed)) }
}

unsafe extern "system" fn unregister_for_change_event(_: This, _token: u64, _wait: u8) -> u8 {
    1
}

/// The player is never signed out, so there is no sign-out to defer.
unsafe extern "system" fn get_sign_out_deferral(_: This, out: *mut *mut c_void) -> Hresult {
    if !out.is_null() {
        // SAFETY: the caller's out-pointer, checked non-null.
        unsafe { out.write(std::ptr::null_mut()) };
    }
    E_GAMEUSER_DEFERRAL_NOT_AVAILABLE
}

unsafe extern "system" fn close_sign_out_deferral_handle(_: This, _: *mut c_void) {}

/// Adding a user by id adds the player when the id is the player's: there is no one else.
unsafe extern "system" fn add_by_id_with_ui_async(_: This, id: u64, block: Block) -> Hresult {
    let result = if id == XUID {
        (S_OK, Payload::Bytes((player() as usize).to_ne_bytes().to_vec()))
    } else {
        (E_GAMEUSER_USER_NOT_FOUND, Payload::None)
    };
    run_async(block, add_by_id_with_ui_result as *const c_void, Box::new(move || result))
}

unsafe extern "system" fn add_by_id_with_ui_result(_: This, block: Block, out: *mut Handle) -> Hresult {
    if out.is_null() {
        return E_POINTER;
    }
    async_result(block, add_by_id_with_ui_result as *const c_void, size_of::<Handle>(), out.cast(), std::ptr::null_mut())
}

unsafe extern "system" fn get_msa_token_silently_async(
    _: This,
    user: Handle,
    _options: u32,
    _scope: *const c_void,
    block: Block,
) -> Hresult {
    offline(user, block, get_msa_token_silently_async as *const c_void)
}

unsafe extern "system" fn get_msa_token_silently_result(
    _: This,
    block: Block,
    size: usize,
    buffer: *mut c_void,
    used: *mut usize,
) -> Hresult {
    async_result(block, get_msa_token_silently_async as *const c_void, size, buffer, used)
}

unsafe extern "system" fn get_msa_token_silently_result_size(_: This, block: Block, size: *mut usize) -> Hresult {
    // SAFETY: the caller's out-pointer.
    unsafe { no_result_size(block, get_msa_token_silently_async as *const c_void, size) }
}

/// The console's answer: its user is always the store's.
unsafe extern "system" fn is_store_user(_: This, user: Handle) -> u8 {
    u8::from(known(user))
}

/// The player never needs a remote-connect or SPOP prompt, so the handlers are never called.
unsafe extern "system" fn no_prompts(_: This, _queue: *mut c_void, _handlers: *const c_void) -> Hresult {
    S_OK
}

unsafe extern "system" fn no_prompt(_: This, _operation: *mut c_void) -> Hresult {
    S_OK
}

unsafe extern "system" fn spop_prompt_set_event_handlers(
    _: This,
    _queue: *mut c_void,
    _handler: *const c_void,
    _context: *mut c_void,
) -> Hresult {
    S_OK
}

unsafe extern "system" fn spop_prompt_complete(_: This, _operation: *mut c_void, _result: u32) -> Hresult {
    S_OK
}

/// The player can't be signed out.
unsafe extern "system" fn is_sign_out_present(_: This) -> u8 {
    0
}

unsafe extern "system" fn get_gamertag(_: This, user: Handle, component: u32, size: usize, buffer: *mut u8, used: *mut usize) -> Hresult {
    let Some(text) = gamertag(component).filter(|_| known(user)) else { return E_INVALIDARG };
    if buffer.is_null() {
        return E_POINTER;
    }
    if size < text.len() + 1 {
        return E_NOT_SUFFICIENT_BUFFER;
    }
    // SAFETY: the title's buffer of `size` bytes, which holds the text and its terminator.
    unsafe {
        std::ptr::copy_nonoverlapping(text.as_ptr(), buffer, text.len());
        buffer.add(text.len()).write(0);
    }
    if !used.is_null() {
        // SAFETY: the caller's optional out-pointer, checked non-null.
        unsafe { used.write(text.len() + 1) };
    }
    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user() -> &'static UserTable {
        USER.table
    }

    const THIS: This = std::ptr::null_mut();

    #[test]
    fn the_player_is_one_signed_in_offline_user() {
        let t = user();
        let p = player();
        let other = 0x10 as Handle;
        let (mut id, mut state, mut flag, mut reason, mut group) = (0u64, 9u32, 9u8, 9u32, 0u32);
        let mut out = std::ptr::dangling_mut::<c_void>();
        // SAFETY: this test's handles and out-pointers.
        unsafe {
            assert_eq!((t.duplicate_handle)(THIS, p, &mut out), S_OK);
            assert_eq!(out, p, "a duplicate is the same handle");
            (t.close_handle)(THIS, out);
            assert_eq!((t.compare)(THIS, p, out), 0);
            assert_ne!((t.compare)(THIS, p, other), 0);
            assert_eq!((t.get_local_id)(THIS, p, &mut id), S_OK);
            assert_eq!((t.find_user_by_local_id)(THIS, id, &mut out), S_OK);
            assert_eq!(out, p);
            assert_eq!((t.find_user_by_local_id)(THIS, id + 1, &mut out), E_GAMEUSER_USER_NOT_FOUND);
            assert!(out.is_null());
            assert_eq!((t.get_id)(THIS, p, &mut id), S_OK);
            assert_eq!((t.find_user_by_id)(THIS, id, &mut out), S_OK);
            assert_eq!(out, p);
            assert_eq!((t.get_state)(THIS, p, &mut state), S_OK);
            assert_eq!(state, SIGNED_IN);
            assert_eq!((t.get_is_guest)(THIS, p, &mut flag), S_OK);
            assert_eq!(flag, 0);
            assert_eq!((t.get_age_group)(THIS, p, &mut group), S_OK);
            assert_eq!(group, ADULT);
            assert_eq!((t.check_privilege)(THIS, p, 0, 254, &mut flag, &mut reason), S_OK);
            assert_eq!((flag, reason), (1, 0));
            assert_eq!((t.get_state)(THIS, other, &mut state), E_INVALIDARG, "only the player's handle");
            assert_eq!((t.get_state)(THIS, p, std::ptr::null_mut()), E_POINTER);
            assert_eq!((t.get_sign_out_deferral)(THIS, &mut out), E_GAMEUSER_DEFERRAL_NOT_AVAILABLE);
            assert_eq!((t.add_async)(THIS, 1, std::ptr::null_mut()), E_INVALIDARG, "an asynchronous call needs a block");
            assert_eq!((t.is_store_user)(THIS, p), 1);
            assert_eq!((t.is_sign_out_present)(THIS), 0);
        }
    }

    #[test]
    fn a_gamertag_fits_its_buffer_or_fails() {
        let t = NAMES.table;
        let mut buffer = [0xffu8; 16];
        let mut used = 0;
        // SAFETY: this test's buffer and out-pointers.
        unsafe {
            assert_eq!((t.get_gamertag)(THIS, player(), 0, buffer.len(), buffer.as_mut_ptr(), &mut used), S_OK);
            assert_eq!(&buffer[..used], b"Player\0");
            assert_eq!((t.get_gamertag)(THIS, player(), 1, 6, buffer.as_mut_ptr(), &mut used), E_NOT_SUFFICIENT_BUFFER);
            assert_eq!((t.get_gamertag)(THIS, player(), 2, 1, buffer.as_mut_ptr(), &mut used), S_OK);
            assert_eq!(used, 1, "no suffix");
            assert_eq!((t.get_gamertag)(THIS, player(), 4, 16, buffer.as_mut_ptr(), &mut used), E_INVALIDARG);
        }
    }

    #[test]
    fn the_user_class_has_its_interfaces_and_no_others() {
        assert_eq!(object(XUSER), Some((&raw const USER).cast_mut().cast()));
        assert_eq!(object(IUNKNOWN), object(XUSER));
        assert_eq!(object(XUSER_GAMERTAG), Some((&raw const NAMES).cast_mut().cast()));
        for later in XUSER_LATER {
            assert_eq!(object(later), object(XUSER), "one table answers IXUserImpl 2 to 6");
        }
        assert_eq!(object(0x1234), None);
        let mut out = std::ptr::dangling_mut::<c_void>();
        // SAFETY: this test's id and out-pointer.
        unsafe {
            assert_eq!(query_interface(THIS, &GUID::from_u128(XUSER_GAMERTAG), &mut out), S_OK);
            assert_eq!(out, object(XUSER_GAMERTAG).unwrap());
        }
    }
}
