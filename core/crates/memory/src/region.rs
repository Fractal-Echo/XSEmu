//! Reserved address space on Windows: `VirtualAlloc` at an exact address, committed and protected
//! by page, released on drop. Committed bytes are charged to the region's owner.

use std::ffi::c_void;

use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_NOACCESS, PAGE_PROTECTION_FLAGS,
    PAGE_READONLY, PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
};
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use crate::protect::{Protect, page_span};

pub struct Region {
    base: *mut c_void,
    len: usize,
    committed: Charge,
}

// SAFETY: the region is plain address space; access to its bytes goes through &mut self or the
// caller's own synchronisation.
unsafe impl Send for Region {}
// SAFETY: as above.
unsafe impl Sync for Region {}

fn flags(p: Protect) -> PAGE_PROTECTION_FLAGS {
    match p {
        Protect::NoAccess => PAGE_NOACCESS,
        Protect::Read => PAGE_READONLY,
        Protect::ReadWrite => PAGE_READWRITE,
        Protect::Execute => PAGE_EXECUTE,
        Protect::ExecuteRead => PAGE_EXECUTE_READ,
        Protect::ExecuteReadWrite => PAGE_EXECUTE_READWRITE,
    }
}

impl Region {
    /// Reserves `len` bytes at `at` exactly (64 KiB aligned), or anywhere when `at` is `None`.
    pub fn reserve(at: Option<u64>, len: usize, owner: Owner) -> std::io::Result<Region> {
        let want = at.map(|a| a as *const c_void);
        // SAFETY: a plain reservation; nothing is accessed until committed.
        let base = unsafe { VirtualAlloc(want, len, MEM_RESERVE, PAGE_NOACCESS) };
        if base.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Region { base, len, committed: charge(owner, Domain::Ram, 0) })
    }

    pub fn base(&self) -> u64 {
        self.base as u64
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn span(&self, offset: usize, len: usize) -> std::io::Result<std::ops::Range<usize>> {
        let s = page_span(offset, len);
        if s.end > self.len {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "range outside the region"));
        }
        Ok(s)
    }

    /// Commits the pages covering `offset..offset + len`. Commit each range once: the charge counts
    /// every call.
    pub fn commit(&mut self, offset: usize, len: usize, p: Protect) -> std::io::Result<()> {
        let s = self.span(offset, len)?;
        // SAFETY: the span is inside this reservation.
        let at = unsafe { VirtualAlloc(Some(self.base.add(s.start)), s.len(), MEM_COMMIT, flags(p)) };
        if at.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let total = self.committed.bytes() + s.len() as u64;
        self.committed.resize(total.min(self.len as u64));
        Ok(())
    }

    pub fn protect(&self, offset: usize, len: usize, p: Protect) -> std::io::Result<()> {
        let s = self.span(offset, len)?;
        let mut old = PAGE_PROTECTION_FLAGS::default();
        // SAFETY: the span is inside this reservation.
        unsafe { VirtualProtect(self.base.add(s.start), s.len(), flags(p), &mut old) }.map_err(std::io::Error::other)
    }

    /// The region's bytes.
    ///
    /// # Safety
    /// Every page of the region must be committed and writable, and no other reference to its
    /// bytes may be alive.
    pub unsafe fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: the caller guarantees the pages are committed, writable and unaliased.
        unsafe { std::slice::from_raw_parts_mut(self.base.cast(), self.len) }
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: releases the whole reservation this value owns, once.
        let _ = unsafe { VirtualFree(self.base, 0, MEM_RELEASE) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xsemu_telemetry::ledger::LEDGER;

    #[test]
    fn a_region_reserves_commits_protects_and_charges_its_owner() {
        let before = LEDGER.bytes(Owner::TitleImage, Domain::Ram);
        let mut r = Region::reserve(None, 0x10000, Owner::TitleImage).unwrap();
        assert_eq!(r.base() % 0x10000, 0);
        r.commit(0, 0x2000, Protect::ReadWrite).unwrap();
        assert_eq!(LEDGER.bytes(Owner::TitleImage, Domain::Ram) - before, 0x2000);
        r.protect(0x1000, 1, Protect::Read).unwrap();
        assert!(r.protect(0xf000, 0x2000, Protect::Read).is_err());

        let at = r.base();
        drop(r);
        assert_eq!(LEDGER.bytes(Owner::TitleImage, Domain::Ram), before);
        let again = Region::reserve(Some(at), 0x10000, Owner::TitleImage).unwrap();
        assert_eq!(again.base(), at, "a released region's address can be reserved exactly");
        assert!(Region::reserve(Some(at), 0x10000, Owner::TitleImage).is_err(), "taken addresses are refused");
    }
}
