//! Bytes per owner and domain, in relaxed atomics. The ledger never allocates, because the
//! tagged global allocator charges it from inside `alloc`.

use std::sync::atomic::{AtomicI64, Ordering};

use crate::owner::{Domain, Owner};

pub struct Ledger {
    bytes: [[AtomicI64; 2]; Owner::COUNT],
}

impl Ledger {
    pub const fn new() -> Ledger {
        Ledger { bytes: [const { [const { AtomicI64::new(0) }; 2] }; Owner::COUNT] }
    }

    pub fn add(&self, owner: Owner, domain: Domain, bytes: i64) {
        self.cell(owner, domain).fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn bytes(&self, owner: Owner, domain: Domain) -> i64 {
        self.cell(owner, domain).load(Ordering::Relaxed)
    }

    pub fn total(&self, domain: Domain) -> i64 {
        Owner::ALL.iter().map(|o| self.bytes(*o, domain)).sum()
    }

    fn cell(&self, owner: Owner, domain: Domain) -> &AtomicI64 {
        &self.bytes[owner as usize][domain as usize]
    }
}

impl Default for Ledger {
    fn default() -> Self {
        Ledger::new()
    }
}

/// The process's ledger.
pub static LEDGER: Ledger = Ledger::new();

/// Bytes of the pagefile-backed sections charged with [`charge_section`]: committed memory the OS
/// counts as shared, so outside the process's private bytes.
static SECTIONS: AtomicI64 = AtomicI64::new(0);

pub fn section_bytes() -> u64 {
    SECTIONS.load(Ordering::Relaxed).max(0) as u64
}

/// Bytes held by an owner. Dropping it gives them back, so a charge can't be leaked or freed twice.
#[must_use = "dropping a Charge credits its bytes back at once"]
#[derive(Debug)]
pub struct Charge {
    owner: Owner,
    domain: Domain,
    bytes: u64,
    section: bool,
}

impl Charge {
    pub fn owner(&self) -> Owner {
        self.owner
    }

    pub fn domain(&self) -> Domain {
        self.domain
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Changes the size in place, for allocations that grow or shrink.
    pub fn resize(&mut self, bytes: u64) {
        let change = to_i64(bytes) - to_i64(self.bytes);
        LEDGER.add(self.owner, self.domain, change);
        if self.section {
            SECTIONS.fetch_add(change, Ordering::Relaxed);
        }
        self.bytes = bytes;
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.resize(0);
    }
}

pub fn charge(owner: Owner, domain: Domain, bytes: u64) -> Charge {
    LEDGER.add(owner, domain, to_i64(bytes));
    Charge { owner, domain, bytes, section: false }
}

/// A RAM charge for a pagefile-backed section's committed bytes, which the process's private bytes
/// leave out; the sampler adds them back to the process's total ([`section_bytes`]).
pub fn charge_section(owner: Owner, bytes: u64) -> Charge {
    SECTIONS.fetch_add(to_i64(bytes), Ordering::Relaxed);
    let mut c = charge(owner, Domain::Ram, bytes);
    c.section = true;
    c
}

fn to_i64(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_section_charge_counts_its_bytes_apart_until_dropped() {
        let (before, ram) = (section_bytes(), LEDGER.bytes(Owner::Harness, Domain::Ram));
        let mut c = charge_section(Owner::Harness, 100);
        assert_eq!((section_bytes(), LEDGER.bytes(Owner::Harness, Domain::Ram)), (before + 100, ram + 100));
        c.resize(40);
        assert_eq!(section_bytes(), before + 40);
        drop(c);
        assert_eq!((section_bytes(), LEDGER.bytes(Owner::Harness, Domain::Ram)), (before, ram));
        let plain = charge(Owner::Harness, Domain::Ram, 10);
        assert_eq!(section_bytes(), before, "a plain charge is private bytes");
        drop(plain);
    }

    #[test]
    fn a_ledger_sums_per_owner_and_domain() {
        let l = Ledger::new();
        l.add(Owner::GpuTextures, Domain::Vram, 100);
        l.add(Owner::GpuTargets, Domain::Vram, 50);
        l.add(Owner::GpuTextures, Domain::Ram, 7);
        assert_eq!(l.bytes(Owner::GpuTextures, Domain::Vram), 100);
        assert_eq!(l.total(Domain::Vram), 150);
        assert_eq!(l.total(Domain::Ram), 7);
    }

    #[test]
    fn a_charge_gives_its_bytes_back_on_drop_and_resizes() {
        let before = LEDGER.bytes(Owner::GpuRaytracing, Domain::Vram);
        let mut c = charge(Owner::GpuRaytracing, Domain::Vram, 4096);
        assert_eq!(LEDGER.bytes(Owner::GpuRaytracing, Domain::Vram) - before, 4096);
        c.resize(1024);
        assert_eq!(LEDGER.bytes(Owner::GpuRaytracing, Domain::Vram) - before, 1024);
        drop(c);
        assert_eq!(LEDGER.bytes(Owner::GpuRaytracing, Domain::Vram), before);
    }
}
