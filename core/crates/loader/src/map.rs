//! Mapping a title into this process on Windows: the image at its own base (anywhere else only if it
//! can be relocated), laid out and bound by [`crate::load`], each section given its protection, and
//! its unwind table registered so exceptions and stack walks work through title code. Nothing runs.
//! The unwind table is registered last, so a mapping that fails never leaves it pointing at freed
//! memory.

use std::sync::RwLock;

use xsemu_memory::{Protect, Region};
use xsemu_telemetry::Owner;

use windows::Win32::System::Diagnostics::Debug::{
    FlushInstructionCache, IMAGE_RUNTIME_FUNCTION_ENTRY, RtlAddFunctionTable, RtlDeleteFunctionTable,
};
use windows::Win32::System::Threading::GetCurrentProcess;

use crate::pe::{Dir, Error, Pe, Section};
use crate::{ExportTable, Laid, Loaded, Resolver};

const RUNTIME_FUNCTION_SIZE: u32 = 12;

/// The title images mapped now, as base and size: the host's loader never saw them, so the kernel asks here which
/// image holds an address (`RtlPcToFileHeader`).
static IMAGES: RwLock<Vec<(u64, u64)>> = RwLock::new(Vec::new());

/// The base of the mapped title image that holds `address`, if one does.
pub fn image_holding(address: u64) -> Option<u64> {
    let images = IMAGES.read().unwrap_or_else(|e| e.into_inner());
    images.iter().find(|&&(base, len)| address >= base && address - base < len).map(|&(base, _)| base)
}

/// A title image mapped in this process. Dropping it removes the unwind table and releases the
/// address space.
pub struct Mapped {
    pub loaded: Loaded,
    /// Whether the image sits at its preferred base.
    pub at_preferred_base: bool,
    /// Entries in the unwind table registered for the image.
    pub unwind_entries: u32,
    table: Option<*mut IMAGE_RUNTIME_FUNCTION_ENTRY>,
    region: Region,
}

// SAFETY: the unwind table pointer is only handed to `RtlDeleteFunctionTable` on drop, which any
// thread may call; nothing else reads through it.
unsafe impl Send for Mapped {}
// SAFETY: as above; shared access never touches the pointer.
unsafe impl Sync for Mapped {}

impl Mapped {
    pub fn region(&self) -> &Region {
        &self.region
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        let base = self.region.base();
        IMAGES.write().unwrap_or_else(|e| e.into_inner()).retain(|&(b, _)| b != base);
        if let Some(table) = self.table {
            // SAFETY: the table was registered by `map` and is removed once, before the region goes.
            unsafe {
                let _ = RtlDeleteFunctionTable(table);
            }
        }
    }
}

fn os(what: &'static str) -> impl Fn(std::io::Error) -> Error {
    move |e| Error::Os(format!("{what}: {e}"))
}

/// The protection a section asks for.
pub fn section_protect(s: &Section) -> Protect {
    let c = s.characteristics;
    Protect::from_flags(c & Section::READ != 0, c & Section::WRITE != 0, c & Section::EXECUTE != 0)
}

/// Address space held for a title's image: at its preferred base, or anywhere else only when the
/// image has relocations. The Core takes it when the process starts, before the GPU driver and other
/// DLLs can claim the title's addresses, and maps into it later.
pub struct Reserved {
    region: Region,
    pub at_preferred_base: bool,
}

impl Reserved {
    pub fn base(&self) -> u64 {
        self.region.base()
    }

    pub fn len(&self) -> usize {
        self.region.len()
    }

    pub fn is_empty(&self) -> bool {
        self.region.is_empty()
    }
}

/// Reserves the image's address space. Needs only the headers: `Pe::parse` of the file's first
/// bytes is enough.
pub fn reserve(pe: &Pe) -> Result<Reserved, Error> {
    let size = pe.size_of_image as usize;
    match Region::reserve(Some(pe.image_base), size, Owner::TitleImage) {
        Ok(region) => Ok(Reserved { region, at_preferred_base: true }),
        Err(_) if pe.relocatable() => {
            let region = Region::reserve(None, size, Owner::TitleImage).map_err(os("reserving the image"))?;
            Ok(Reserved { region, at_preferred_base: false })
        }
        Err(e) => Err(os("reserving the image at its base")(e)),
    }
}

pub fn map(pe: &Pe, file: &[u8], resolver: &dyn Resolver) -> Result<Mapped, Error> {
    map_in(reserve(pe)?, pe, file, resolver)
}

/// Maps the image into address space reserved for it by [`reserve`].
pub fn map_in(reserved: Reserved, pe: &Pe, file: &[u8], resolver: &dyn Resolver) -> Result<Mapped, Error> {
    stage(reserved, pe, file)?.finish(pe, resolver).map_err(|held| held.error)
}

/// An image laid out and relocated in its reservation, still read-write and unbound: its exports
/// can answer other images' imports before its own are bound. Everything the image itself could
/// get wrong has been checked by now, so only the OS can still fail [`Staged::finish`].
pub struct Staged {
    region: Region,
    laid: Laid,
    at_preferred_base: bool,
    unwind: Option<(u32, u32)>,
}

/// An image whose mapping failed after it was staged. Its memory stays reserved and committed while
/// this value lives, so addresses already given out from its exports never point at memory that
/// was freed and reused.
pub struct Held {
    pub error: Error,
    _region: Region,
}

impl Staged {
    pub fn base(&self) -> u64 {
        self.region.base()
    }

    pub fn exports(&self) -> &ExportTable {
        &self.laid.exports
    }

    /// Binds the imports, protects the sections and registers the unwind table.
    pub fn finish(self, pe: &Pe, resolver: &dyn Resolver) -> Result<Mapped, Held> {
        let Staged { mut region, laid, at_preferred_base, unwind } = self;
        // SAFETY: `stage` committed the whole region read-write and only this value refers to it.
        let loaded = match laid.bind(unsafe { region.bytes_mut() }, resolver) {
            Ok(l) => l,
            Err(error) => return Err(Held { error, _region: region }),
        };
        match protect_and_register(pe, &region, unwind) {
            Ok(table) => {
                IMAGES.write().unwrap_or_else(|e| e.into_inner()).push((region.base(), region.len() as u64));
                Ok(Mapped { loaded, at_preferred_base, unwind_entries: unwind.map_or(0, |u| u.1), table, region })
            }
            Err(error) => Err(Held { error, _region: region }),
        }
    }
}

/// Commits the reservation, lays the image out in it and checks its unwind table.
pub fn stage(reserved: Reserved, pe: &Pe, file: &[u8]) -> Result<Staged, Error> {
    let size = pe.size_of_image as usize;
    let Reserved { mut region, at_preferred_base } = reserved;
    if region.len() != size {
        return Err(Error::Malformed("the reservation was made for another image"));
    }
    let unwind = unwind_table(pe)?;
    region.commit(0, size, Protect::ReadWrite).map_err(os("committing the image"))?;
    let base = region.base();
    // SAFETY: the whole region was just committed read-write and nothing else refers to it.
    let laid = crate::lay_out(pe, file, unsafe { region.bytes_mut() }, base)?;
    Ok(Staged { region, laid, at_preferred_base, unwind })
}

/// The unwind table's RVA and entry count, inside the image and aligned for its entries.
fn unwind_table(pe: &Pe) -> Result<Option<(u32, u32)>, Error> {
    let Some((rva, len)) = pe.dir(Dir::Exception) else { return Ok(None) };
    let end = rva.checked_add(len).filter(|&e| e <= pe.size_of_image).ok_or(Error::Malformed("exception directory"))?;
    if rva % 4 != 0 {
        return Err(Error::Malformed("exception directory alignment"));
    }
    Ok(Some((rva, (end - rva) / RUNTIME_FUNCTION_SIZE)))
}

/// Gives each section its protection, flushes the instruction cache and registers the unwind table.
fn protect_and_register(pe: &Pe, region: &Region, unwind: Option<(u32, u32)>) -> Result<Option<*mut IMAGE_RUNTIME_FUNCTION_ENTRY>, Error> {
    let (base, size) = (region.base(), region.len());
    let protect = |offset: u32, len: u32, p: Protect| region.protect(offset as usize, len as usize, p).map_err(os("protecting the image"));
    protect(0, pe.size_of_headers.max(1), Protect::Read)?;
    for s in &pe.sections {
        if s.span() != 0 {
            protect(s.virtual_address, s.span(), section_protect(s))?;
        }
    }
    // SAFETY: flushes this process's instruction cache over the image just written.
    unsafe { FlushInstructionCache(GetCurrentProcess(), Some(base as *const _), size) }.map_err(|e| Error::Os(e.to_string()))?;
    let Some((rva, count)) = unwind else { return Ok(None) };
    let entries = (base + u64::from(rva)) as *mut IMAGE_RUNTIME_FUNCTION_ENTRY;
    // SAFETY: `unwind_table` checked the entries lie inside the committed image, aligned, and the
    // image outlives the registration (see Drop).
    if unsafe { RtlAddFunctionTable(std::slice::from_raw_parts(entries, count as usize), base) } {
        Ok(Some(entries))
    } else {
        Err(Error::Os("registering the unwind table failed".into()))
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::Diagnostics::Debug::RtlLookupFunctionEntry;
    use windows::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_READONLY, VirtualQuery};

    use super::*;
    use crate::{Binding, Import};

    struct Traps;

    impl Resolver for Traps {
        fn resolve(&self, _: &Import, id: usize) -> Binding {
            Binding::Trap(0x7fff_0000 + id as u64)
        }
    }

    fn query(addr: u64) -> MEMORY_BASIC_INFORMATION {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: queries this process's own address space.
        let n = unsafe { VirtualQuery(Some(addr as *const _), &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        assert_ne!(n, 0);
        info
    }

    #[test]
    fn a_system_image_maps_with_its_protections_and_unwind_table_and_twice_moves() {
        let path = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join("dxgi.dll");
        let file = std::fs::read(path).unwrap();
        let pe = Pe::parse(&file).unwrap();
        let a = map(&pe, &file, &Traps).unwrap();
        let base = a.loaded.base;

        let text = pe.sections.iter().find(|s| s.name == ".text").unwrap();
        assert_eq!(query(base + u64::from(text.virtual_address)).Protect, PAGE_EXECUTE_READ);
        assert_eq!(query(base).Protect, PAGE_READONLY);
        assert!(a.loaded.census.trapped() > 0);
        assert!(a.unwind_entries > 0);

        let (rva, _) = pe.dir(Dir::Exception).unwrap();
        // SAFETY: reads the first unwind entry of the mapped image.
        let first = unsafe { std::ptr::read_unaligned((base + u64::from(rva)) as *const u32) };
        let mut image_base = 0u64;
        // SAFETY: a lookup in the registered tables.
        let found = unsafe { RtlLookupFunctionEntry(base + u64::from(first), &mut image_base, None) };
        assert!(!found.is_null(), "the unwind table is registered");
        assert_eq!(image_base, base);
        let last = base + u64::from(pe.size_of_image) - 1;
        assert_eq!((image_holding(base), image_holding(last), image_holding(last + 1)), (Some(base), Some(base), None));

        let early = reserve(&pe).unwrap();
        assert!(!early.at_preferred_base, "the first copy holds the preferred base");
        let early_base = early.base();
        let b = map_in(early, &pe, &file, &Traps).unwrap();
        let other = Region::reserve(None, pe.size_of_image as usize + 0x10000, Owner::TitleImage).unwrap();
        let other = Reserved { region: other, at_preferred_base: false };
        assert_eq!(map_in(other, &pe, &file, &Traps).err(), Some(Error::Malformed("the reservation was made for another image")));
        assert_eq!(b.loaded.base, early_base, "a reservation taken early is where the image maps");
        assert_ne!(b.loaded.base, base, "a second copy moves");
        assert!(!b.at_preferred_base);
        drop(b);
        drop(a);
        // SAFETY: a lookup in the registered tables.
        let gone = unsafe { RtlLookupFunctionEntry(base + u64::from(first), &mut image_base, None) };
        assert!(gone.is_null(), "dropping the mapping removes its unwind table");
        assert_eq!(image_holding(base), None, "and its place among the mapped images");
    }
}
