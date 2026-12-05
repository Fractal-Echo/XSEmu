//! Reserved address space on Windows: `VirtualAlloc` at an exact address, committed and protected
//! by page, released on drop. Committed bytes are charged to the region's owner. A watched region
//! also tells which of its pages were written since the last time it was asked (`GetWriteWatch`),
//! which is how the tracker (`tracking.rs`) learns about title writes without guard pages.

use std::ffi::c_void;

use windows::Win32::System::Memory::{
    GetWriteWatch, MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_EXTENDED_PARAMETER, MEM_RELEASE, MEM_RESERVE,
    MemExtendedParameterAddressRequirements, PAGE_EXECUTE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_NOACCESS, PAGE_PROTECTION_FLAGS,
    PAGE_READONLY, PAGE_READWRITE, VIRTUAL_ALLOCATION_TYPE, VirtualAlloc, VirtualAlloc2, VirtualFree, VirtualProtect,
};
use xsemu_telemetry::ranges::{Span, span};
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use crate::console::ADDRESS_END;
use crate::protect::{PAGE, Protect, page_span};

const WRITE_WATCH_FLAG_RESET: u32 = 1;
const MEM_WRITE_WATCH: VIRTUAL_ALLOCATION_TYPE = VIRTUAL_ALLOCATION_TYPE(0x0020_0000);

pub struct Region {
    base: *mut c_void,
    len: usize,
    committed: Charge,
    _span: Span,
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
    /// Reserves `len` bytes at `at` exactly (64 KiB aligned), or anywhere below the console's
    /// [`ADDRESS_END`](crate::console::ADDRESS_END) when `at` is `None`.
    pub fn reserve(at: Option<u64>, len: usize, owner: Owner) -> std::io::Result<Region> {
        Self::reserve_as(at, len, owner, MEM_RESERVE)
    }

    /// As [`Region::reserve`], with the OS recording which pages get written; see [`Region::take_written`].
    pub fn reserve_watched(at: Option<u64>, len: usize, owner: Owner) -> std::io::Result<Region> {
        Self::reserve_as(at, len, owner, MEM_RESERVE | MEM_WRITE_WATCH)
    }

    /// Reserves `len` bytes wherever the OS picks below `highest` (the last byte's address), watched
    /// for writes as [`Region::reserve_watched`] when `watched`.
    pub fn reserve_below(highest: u64, len: usize, owner: Owner, watched: bool) -> std::io::Result<Region> {
        let kind = if watched { MEM_RESERVE | MEM_WRITE_WATCH } else { MEM_RESERVE };
        Self::reserve_picked(highest, len, owner, kind)
    }

    /// Reserves `len` bytes of `kind` wherever the OS picks below `highest`.
    fn reserve_picked(highest: u64, len: usize, owner: Owner, kind: VIRTUAL_ALLOCATION_TYPE) -> std::io::Result<Region> {
        let mut requirements = MEM_ADDRESS_REQUIREMENTS {
            LowestStartingAddress: std::ptr::null_mut(),
            HighestEndingAddress: highest as *mut c_void,
            Alignment: 0,
        };
        let mut parameter = MEM_EXTENDED_PARAMETER::default();
        parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements.0 as u64;
        parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
        // SAFETY: a plain reservation in this process, with requirements that outlive the call.
        let base = unsafe { VirtualAlloc2(None, None, len.next_multiple_of(PAGE), kind, PAGE_NOACCESS.0, Some(&mut [parameter])) };
        if base.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Region { base, len, committed: charge(owner, Domain::Ram, 0), _span: span(base as u64, len as u64) })
    }

    fn reserve_as(at: Option<u64>, len: usize, owner: Owner, kind: VIRTUAL_ALLOCATION_TYPE) -> std::io::Result<Region> {
        let Some(at) = at else { return Self::reserve_picked(ADDRESS_END - 1, len, owner, kind) };
        // SAFETY: a plain reservation; nothing is accessed until committed.
        let base = unsafe { VirtualAlloc(Some(at as *const c_void), len, kind, PAGE_NOACCESS) };
        if base.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Region { base, len, committed: charge(owner, Domain::Ram, 0), _span: span(base as u64, len as u64) })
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
        if s.end > self.len.next_multiple_of(PAGE) {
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

    /// Appends to `out` the address of every page written since the last call (or since the region
    /// was reserved), and resets the record: one OS call for the whole region. Only for a region
    /// from [`Region::reserve_watched`].
    pub fn take_written(&self, out: &mut Vec<u64>) -> std::io::Result<()> {
        let mut pages = vec![std::ptr::null_mut::<c_void>(); self.len.div_ceil(PAGE)];
        let mut count = pages.len();
        let mut granularity = 0u32;
        // SAFETY: `pages` holds `count` entries for the OS to fill; the range is this reservation.
        let failed = unsafe {
            GetWriteWatch(WRITE_WATCH_FLAG_RESET, self.base, self.len, Some(pages.as_mut_ptr()), Some(&mut count), Some(&mut granularity))
        };
        if failed != 0 {
            return Err(std::io::Error::last_os_error());
        }
        out.extend(pages[..count].iter().map(|&p| p as u64));
        Ok(())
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

        drop(r);
        assert_eq!(LEDGER.bytes(Owner::TitleImage, Domain::Ram), before);
        // An exact address far above where the host places what other tests reserve, so none of
        // them takes it between the two reservations below.
        let free = (0..64u64)
            .map(|i| 0x6000_0000_0000 + i * 0x1_0000_0000)
            .find(|&at| Region::reserve(Some(at), 0x10000, Owner::TitleImage).is_ok());
        let at = free.expect("a free high address");
        let again = Region::reserve(Some(at), 0x10000, Owner::TitleImage).unwrap();
        assert_eq!(again.base(), at, "a released region's address can be reserved exactly");
        assert!(Region::reserve(Some(at), 0x10000, Owner::TitleImage).is_err(), "taken addresses are refused");
    }

    #[test]
    fn a_region_of_part_of_a_page_covers_its_last_page() {
        let len = 0x22_6e00;
        let mut r = Region::reserve(None, len, Owner::Audio).unwrap();
        r.commit(0, len, Protect::ReadWrite).unwrap();
        r.protect(len - 1, 1, Protect::Read).unwrap();
        assert!(r.commit(len, PAGE, Protect::ReadWrite).is_err(), "nothing past the last page");
    }

    #[test]
    fn a_region_reserved_below_an_address_ends_below_it() {
        let mut r = Region::reserve_below(0xffff_ffff, 0x2_0000, Owner::TitleGraphics, true).unwrap();
        assert!(r.base() + r.len() as u64 <= 1 << 32, "{:#x}", r.base());
        r.commit(0, 0x2_0000, Protect::ReadWrite).unwrap();
        let mut pages = Vec::new();
        r.take_written(&mut pages).unwrap();
        assert!(pages.is_empty());
    }

    #[test]
    fn a_region_the_host_places_is_in_the_consoles_address_space() {
        let regions: Vec<Region> = (0..4)
            .flat_map(|_| {
                [Region::reserve(None, 1 << 30, Owner::TitleGraphics), Region::reserve_watched(None, 0x10000, Owner::TitleGraphics)]
            })
            .map(Result::unwrap)
            .collect();
        for r in &regions {
            assert!(r.base() + r.len() as u64 <= ADDRESS_END, "{:#x}", r.base());
        }
    }

    #[test]
    fn a_watched_region_reports_each_written_page_once() {
        let mut r = Region::reserve_watched(None, 0x10000, Owner::TitleGraphics).unwrap();
        r.commit(0, 0x10000, Protect::ReadWrite).unwrap();
        let mut seen = Vec::new();
        r.take_written(&mut seen).unwrap();
        seen.clear();
        // SAFETY: the whole region is committed read-write and only this test touches it.
        let bytes = unsafe { r.bytes_mut() };
        bytes[0x10] = 1;
        bytes[0x2ff0] = 2;
        bytes[0x2ff8] = 3;
        r.take_written(&mut seen).unwrap();
        assert_eq!(seen, [r.base(), r.base() + 0x2000]);
        seen.clear();
        r.take_written(&mut seen).unwrap();
        assert!(seen.is_empty(), "taking the record resets it");
    }
}
