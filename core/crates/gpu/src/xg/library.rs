// Ported from TuxBox (https://github.com/brcly/TuxBox) at c1139ab, `runtime/xg/src/library.rs`,
// licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0).
// Changed for XSEmu on 2026-12-03: HRESULTs and paths for the Core; hardware version 4 (Lockhart)
// by default, versions without checked layouts refused.
// Part of XSEmu, GPL-3.0-or-later; see THIRD_PARTY.md.
//! Process-wide initialization, the hardware version and the caller-visible recursive XG lock.
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread::{self, ThreadId};

use crate::formats::xg_layout::Hardware;
use crate::xs::com::E_INVALIDARG;

static INITIALIZED: AtomicBool = AtomicBool::new(false);
/// The `XG_HARDWARE_VERSION` layouts are computed for: 4, Lockhart (Series S), the Core's console,
/// until the title sets another the Core models.
static VERSION: AtomicU32 = AtomicU32::new(4);
static LOCK_ENABLED: AtomicBool = AtomicBool::new(false);
static OWNER: Mutex<Option<(ThreadId, usize)>> = Mutex::new(None);
static RELEASED: Condvar = Condvar::new();

pub(super) extern "system" fn enable(enabled: u32) {
    LOCK_ENABLED.store(enabled != 0, Ordering::Release);
}

pub(super) extern "system" fn enter() -> i32 {
    if !LOCK_ENABLED.load(Ordering::Acquire) {
        return 0;
    }
    let id = thread::current().id();
    let owner = OWNER.lock().unwrap_or_else(|e| e.into_inner());
    let mut owner = RELEASED.wait_while(owner, |held| held.is_some_and(|(who, _)| who != id)).unwrap_or_else(|e| e.into_inner());
    owner.get_or_insert((id, 0)).1 += 1;
    1
}

pub(super) extern "system" fn leave() {
    let mut owner = OWNER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((id, depth)) = owner.as_mut()
        && *id == thread::current().id()
    {
        *depth -= 1;
        if *depth == 0 {
            *owner = None;
            RELEASED.notify_one();
        }
    }
}

pub(super) struct Guard(bool);

impl Guard {
    pub(super) fn acquire() -> Self {
        Self(enter() != 0)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if self.0 {
            leave();
        }
    }
}

pub(super) extern "system" fn initialize() -> i32 {
    i32::from(INITIALIZED.swap(true, Ordering::AcqRel))
}

pub(super) extern "system" fn terminate() -> i32 {
    i32::from(!INITIALIZED.swap(false, Ordering::AcqRel))
}

/// The console declares no result; a version without checked layouts keeps the current one and
/// answers `E_INVALIDARG` for whoever reads it.
pub(super) extern "system" fn set_hardware_version(version: u32) -> i32 {
    if Hardware::from_version(version).is_none() {
        return super::checked("XGSetHardwareVersion", || format!("version = {version}"), || E_INVALIDARG);
    }
    VERSION.store(version, Ordering::Release);
    initialize()
}

pub(super) fn hardware() -> Hardware {
    Hardware::from_version(VERSION.load(Ordering::Acquire)).unwrap_or(Hardware::Lockhart)
}
