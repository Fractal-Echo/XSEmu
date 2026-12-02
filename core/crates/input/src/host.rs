//! The PC's GameInput: `System32\GameInput.dll`, loaded the first time a title asks for GameInput.

use std::ffi::c_void;

use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{s, w};

use crate::abi::{GAME_INPUT, Guid};

type Create = unsafe extern "system" fn(out: *mut *mut c_void) -> i32;
type QueryInterface = unsafe extern "system" fn(this: *mut c_void, iid: *const Guid, out: *mut *mut c_void) -> i32;
type Release = unsafe extern "system" fn(this: *mut c_void) -> u32;

/// Creates the PC's `IGameInput` and checks it is the console's API (the same interface ID), or
/// says why not.
pub fn create() -> Result<usize, String> {
    // SAFETY: loads a system DLL by name from System32 only.
    let module = unsafe { LoadLibraryExW(w!("GameInput.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
        .map_err(|e| format!("GameInput.dll: {}", e.message()))?;
    // SAFETY: looks up an export of the module just loaded.
    let create = unsafe { GetProcAddress(module, s!("GameInputCreate")) }.ok_or("GameInput.dll has no GameInputCreate")?;
    // SAFETY: GameInputCreate has this signature in every version of the original API.
    let create: Create = unsafe { std::mem::transmute(create) };
    let mut gi = std::ptr::null_mut();
    // SAFETY: writes one interface pointer.
    let hr = unsafe { create(&mut gi) };
    if hr < 0 || gi.is_null() {
        return Err(format!("GameInputCreate failed: 0x{:08x}", hr as u32));
    }
    // SAFETY: `gi` is a COM object: QueryInterface and Release are its first slots.
    unsafe {
        let table = *(gi as *const *const usize);
        let query: QueryInterface = std::mem::transmute(*table);
        let release: Release = std::mem::transmute(*table.add(2));
        let mut same = std::ptr::null_mut();
        let hr = query(gi, &GAME_INPUT.iid, &mut same);
        release(gi);
        if hr < 0 || same.is_null() {
            return Err(format!("the PC's GameInput isn't the console's API (QueryInterface 0x{:08x})", hr as u32));
        }
        Ok(same as usize)
    }
}
