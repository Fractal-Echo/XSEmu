//! Starting a title's images: implicit thread-local storage, then the start-up calls Windows would
//! make for an image it loaded itself.
//!
//! A title's code reads its `thread_local` data through the thread's TLS array
//! (`gs:[0x58]`, the TEB's `ThreadLocalStoragePointer`), at the index the loader wrote into the
//! image. The host's loader never saw the title's images, so the kernel hands them indices of its
//! own, from [`FIRST_INDEX`] up, far past the few the host gives its own DLLs, and gives every
//! thread that runs title code a longer array: the host's entries first, unchanged, then a block
//! per title image, filled from that image's template.
//!
//! Not yet: a host DLL with TLS of its own loaded later makes the host's loader rebuild every
//! thread's array without the title's entries; they have to be put back after each host load.
//! Blocks of a title thread that ends aren't freed yet either.

use std::sync::Mutex;

use windows::Win32::System::Memory::{
    GetProcessHeap, HEAP_ZERO_MEMORY, HeapAlloc, HeapSize, PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect,
};
use xsemu_loader::Tls;

/// The first TLS index the kernel gives a title image.
pub const FIRST_INDEX: u32 = 128;
const DLL_PROCESS_ATTACH: u32 = 1;
/// The offset of `ThreadLocalStoragePointer` in the x64 TEB.
const TEB_TLS_ARRAY: usize = 0x58;

/// One mapped title image, as start-up needs it.
#[derive(Clone, Debug)]
pub struct Image {
    pub name: String,
    pub base: u64,
    pub entry: Option<u64>,
    pub tls: Option<Tls>,
    pub dll: bool,
}

/// A title image's TLS: its index and its template, by address.
struct Block {
    index: u32,
    template: u64,
    len: usize,
    zero_fill: usize,
}

static BLOCKS: Mutex<Vec<Block>> = Mutex::new(Vec::new());

fn blocks() -> std::sync::MutexGuard<'static, Vec<Block>> {
    BLOCKS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Gives each image with a TLS directory its index, written where the image asks for it, and
/// keeps its template for the threads to come.
pub fn assign_tls(images: &[Image]) -> std::io::Result<()> {
    let mut blocks = blocks();
    for tls in images.iter().filter_map(|i| i.tls.as_ref().map(|t| (i.base, t))) {
        let (base, tls) = tls;
        let index = FIRST_INDEX + blocks.len() as u32;
        write_u32(base + u64::from(tls.index_rva), index)?;
        blocks.push(Block {
            index,
            template: base + u64::from(tls.raw_data.start),
            len: (tls.raw_data.end - tls.raw_data.start) as usize,
            zero_fill: tls.zero_fill as usize,
        });
    }
    Ok(())
}

/// Writes `value` into a mapped image, whatever the page's protection.
fn write_u32(at: u64, value: u32) -> std::io::Result<()> {
    let p = at as *mut u32;
    let mut old = PAGE_PROTECTION_FLAGS(0);
    // SAFETY: `at` is inside a mapped title image (the loader checked the RVA); the page is made
    // writable for the write and its protection put back.
    unsafe {
        VirtualProtect(p.cast(), 4, PAGE_READWRITE, &mut old)?;
        p.write_unaligned(value);
        VirtualProtect(p.cast(), 4, old, &mut old)?;
    }
    Ok(())
}

fn teb() -> *mut u8 {
    let teb: *mut u8;
    // SAFETY: reads the TEB's self pointer from gs:[0x30], as NtCurrentTeb does on x64.
    unsafe { std::arch::asm!("mov {}, gs:[0x30]", out(reg) teb, options(nostack, readonly, preserves_flags)) };
    teb
}

/// Gives the calling thread a TLS block for every title image, keeping the host's own entries.
pub fn prepare_thread() -> std::io::Result<()> {
    let blocks = blocks();
    // SAFETY: the process heap is this process's; every pointer below comes from it or from the
    // TEB of the calling thread, which only this thread changes.
    unsafe {
        let heap = GetProcessHeap()?;
        let slot = teb().add(TEB_TLS_ARRAY).cast::<*mut u64>();
        let host = *slot;
        let host_len = if host.is_null() {
            0
        } else {
            match HeapSize(heap, Default::default(), host.cast()) {
                usize::MAX => return Err(std::io::Error::other("the host's TLS array isn't on the process heap")),
                bytes => bytes / 8,
            }
        };
        if host_len > FIRST_INDEX as usize {
            return Err(std::io::Error::other(format!("the host has {host_len} TLS entries, past the title's first index")));
        }
        let len = FIRST_INDEX as usize + blocks.len();
        let array = HeapAlloc(heap, HEAP_ZERO_MEMORY, len * 8).cast::<u64>();
        if array.is_null() {
            return Err(std::io::Error::other("allocating a TLS array"));
        }
        if host_len > 0 {
            std::ptr::copy_nonoverlapping(host, array, host_len);
        }
        for b in blocks.iter() {
            let block = HeapAlloc(heap, HEAP_ZERO_MEMORY, (b.len + b.zero_fill).max(1)).cast::<u8>();
            if block.is_null() {
                return Err(std::io::Error::other("allocating a TLS block"));
            }
            std::ptr::copy_nonoverlapping(b.template as *const u8, block, b.len);
            *array.add(b.index as usize) = block as u64;
        }
        // The host's array stays allocated: its loader may still free it, and it costs a few bytes.
        *slot = array;
    }
    Ok(())
}

type Callback = unsafe extern "system" fn(base: u64, reason: u32, reserved: usize) -> i32;

/// Runs what Windows runs when a process starts, in `images` order (each DLL after the DLLs it
/// imports from): a DLL's TLS callbacks then its `DllMain`, and the executable's TLS callbacks.
/// The executable's entry point isn't called here.
pub fn attach(images: &[Image]) -> Result<(), String> {
    for image in images {
        let callbacks = image.tls.iter().flat_map(|t| &t.callbacks);
        for &rva in callbacks {
            // SAFETY: the address is a TLS callback of a mapped, bound title image.
            unsafe { call(image.base + u64::from(rva), image.base) };
        }
        if let (true, Some(entry)) = (image.dll, image.entry) {
            // SAFETY: the entry point of a mapped, bound title DLL, called as DllMain.
            if unsafe { call(entry, image.base) } == 0 {
                return Err(format!("{}: DllMain refused to start (returned FALSE)", image.name));
            }
        }
    }
    Ok(())
}

unsafe fn call(address: u64, base: u64) -> i32 {
    // SAFETY: the caller passes the address of a function with the TLS callback / DllMain shape.
    let f: Callback = unsafe { std::mem::transmute(address as usize) };
    // SAFETY: as above.
    unsafe { f(base, DLL_PROCESS_ATTACH, 0) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Binder, Exports, Name, Route, TitleDlls};

    #[test]
    fn a_shipped_dll_gets_its_tls_and_its_start_up_calls() {
        let dir = std::env::temp_dir().join(format!("xsemu-start-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("first.dll"), xsemu_loader::testpe::Builder::sample().build()).unwrap();
        let b = Binder::new(Exports::default(), TitleDlls::mapped(&dir).unwrap(), crate::host::lookup, Box::new(|_| 0xdead));
        let Route::Title(entry) = b.route("first.dll", Name::Name("Entry")) else { panic!("{:?}", b.title().loaded()) };
        std::fs::remove_dir_all(&dir).unwrap();
        let images = b.title().images();
        assert_eq!(images.len(), 1);
        let base = images[0].base;
        assert_eq!((images[0].entry, images[0].dll), (Some(entry), true));

        assign_tls(&images).unwrap();
        let index = FIRST_INDEX + (blocks().len() as u32 - 1);
        // SAFETY: the sample's TLS index slot, in its writable .data.
        assert_eq!(unsafe { *((base + 0x2100) as *const u32) }, index);

        let read = std::thread::spawn(move || {
            prepare_thread().unwrap();
            // SAFETY: the sample's TLS reader, on a thread prepared for it.
            let f: unsafe extern "system" fn() -> u32 = unsafe { std::mem::transmute((base + 0x1040) as usize) };
            // SAFETY: as above.
            unsafe { f() }
        });
        assert_eq!(read.join().unwrap(), 0x0707_0707, "the block holds the image's template");

        attach(&images).unwrap();
        let counter = |rva: u64| unsafe { *((base + rva) as *const u32) };
        assert_eq!((counter(0x2108), counter(0x210c)), (1, 1), "one TLS callback and one DllMain call");
    }
}
