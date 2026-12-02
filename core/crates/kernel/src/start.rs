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
//! The array is laid out the way the host's loader lays out its own (on Windows a counted header in
//! front, see [`Layout`]), so the loader frees it when the thread ends and, since its count already
//! covers the title's indices, only fills a slot in when a host DLL with TLS loads later. It has
//! room for [`TITLE_SLOTS`] title images, so a title DLL loaded late gets a block on every thread
//! already running. The title's blocks are charged to `title.heap` and freed as the thread ends.
//!
//! Windows calls every DLL it loaded on each thread that starts and ends, whoever created the
//! thread. The title's images get the same from the Core's own TLS callback, which the host's
//! loader calls for every thread of the process: once a title runs, a new thread is prepared, then
//! each started image gets its TLS callbacks and `DllMain` with `DLL_THREAD_ATTACH`, in start
//! order; as it ends, `DLL_THREAD_DETACH` in reverse order, then its title TLS is freed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use std::ffi::c_void;

use windows::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{
    GetProcessHeap, HEAP_ZERO_MEMORY, HeapAlloc, HeapFree, HeapSize, MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualAlloc, VirtualProtect,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThreadId};
use windows::core::{s, w};
use xsemu_loader::{ArrayLoad, Loaded, Tls};
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use crate::exe_tls;

/// The first TLS index the kernel gives a title image.
pub const FIRST_INDEX: u32 = 128;
const DLL_PROCESS_ATTACH: u32 = 1;
const DLL_THREAD_ATTACH: u32 = 2;
const DLL_THREAD_DETACH: u32 = 3;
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
    /// The file names of the modules it imports from.
    pub imports: Vec<String>,
}

impl Image {
    /// The image `loaded` describes, under the file name `name`.
    pub fn of(name: String, loaded: &Loaded, dll: bool) -> Image {
        let mut imports: Vec<String> = loaded.imports.iter().filter(|i| !i.delay).map(|i| crate::file_name(&i.module)).collect();
        imports.dedup();
        Image { name, base: loaded.base, entry: loaded.entry, tls: loaded.tls.clone(), dll, imports }
    }
}

/// A title image's TLS: its index and its template, by address.
struct Block {
    index: u32,
    template: u64,
    len: usize,
    zero_fill: usize,
}

/// Title images with TLS a process can have: each prepared thread's array has room for them all, so
/// an image loaded late only fills a slot in.
pub const TITLE_SLOTS: u32 = 64;

static BLOCKS: Mutex<Vec<Block>> = Mutex::new(Vec::new());
/// Every prepared thread's TLS, so an image loaded later reaches threads that already run.
static THREADS: Mutex<Vec<Arc<ThreadTls>>> = Mutex::new(Vec::new());
/// Set once a title's images get TLS: from then on every new thread is prepared.
static LIVE: AtomicBool = AtomicBool::new(false);
/// The started images, in start order, that get the calls for threads starting and ending.
static RUNNING: Mutex<Vec<Running>> = Mutex::new(Vec::new());

/// A started image as thread start and end need it.
#[derive(Clone)]
struct Running {
    base: u64,
    callbacks: Vec<u64>,
    /// `DllMain`, for a DLL.
    dll_main: Option<u64>,
}

/// The images whose start is running: a thread that starts meanwhile gets their thread calls
/// later, from [`catch_up`]. Taken before [`RUNNING`].
static STARTING: Mutex<Vec<u64>> = Mutex::new(Vec::new());
/// The threads that started while images were starting, with those images' bases.
static MISSED: Mutex<Vec<(u32, Vec<u64>)>> = Mutex::new(Vec::new());

/// The title DLLs that turned their thread calls off (`DisableThreadLibraryCalls`), by base; a DLL
/// usually does it from its own `DllMain`, before it counts as started.
static QUIET: Mutex<Vec<u64>> = Mutex::new(Vec::new());

fn running_images() -> std::sync::MutexGuard<'static, Vec<Running>> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

fn blocks() -> std::sync::MutexGuard<'static, Vec<Block>> {
    BLOCKS.lock().unwrap_or_else(|e| e.into_inner())
}

fn threads() -> std::sync::MutexGuard<'static, Vec<Arc<ThreadTls>>> {
    THREADS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Gives each image with a TLS directory its index, written where the image asks for it, keeps its
/// template for the threads to come, and gives every thread already prepared its block.
pub fn assign_tls(images: &[Image]) -> std::io::Result<()> {
    hook();
    // The loader lock comes before the lists, always: a thread starting takes them under it.
    let _loader = LoaderLock.enter();
    LIVE.store(true, Ordering::Release);
    let mut blocks = blocks();
    let threads = threads();
    for (image, tls) in images.iter().filter_map(|i| i.tls.as_ref().map(|t| (i, t))) {
        if blocks.len() as u32 == TITLE_SLOTS {
            return Err(std::io::Error::other(format!("more than {TITLE_SLOTS} title images with TLS")));
        }
        let base = image.base;
        let index = FIRST_INDEX + blocks.len() as u32;
        // An executable's array loads now lead to its entry, so its own index variable is 0.
        let written = if !image.dll && !tls.array_loads.is_empty() {
            redirect(base, &tls.array_loads, index)?;
            0
        } else {
            index
        };
        write_u32(base + u64::from(tls.index_rva), written)?;
        let block = Block {
            index,
            template: base + u64::from(tls.raw_data.start),
            len: (tls.raw_data.end - tls.raw_data.start) as usize,
            zero_fill: tls.zero_fill as usize,
        };
        for t in threads.iter() {
            t.fill(&block)?;
        }
        blocks.push(block);
    }
    Ok(())
}

/// Points an executable's TLS array loads at the entry for `index` ([`crate::exe_tls`]): its
/// thunks go on a page of their own within a call's reach of every load, then each load becomes a
/// call to its register's thunk. Runs before any of the image's code does.
fn redirect(base: u64, loads: &[ArrayLoad], index: u32) -> std::io::Result<()> {
    let code = exe_tls::thunks(index);
    let last = base + u64::from(loads.iter().map(|l| l.rva).max().unwrap_or(0));
    let thunks = thunk_page(base, last, &code)?;
    let mut pages: Vec<u64> =
        loads.iter().flat_map(|l| [base + u64::from(l.rva), base + u64::from(l.rva) + 8]).map(|a| a & !0xfff).collect();
    pages.sort_unstable();
    pages.dedup();
    let mut old = Vec::with_capacity(pages.len());
    // SAFETY: every page holds a load the loader found in the image's code, which nothing runs yet;
    // each is made writable for the patch, and its protection put back.
    unsafe {
        for &page in &pages {
            let mut was = PAGE_PROTECTION_FLAGS(0);
            VirtualProtect(page as *const c_void, 0x1000, PAGE_EXECUTE_READWRITE, &mut was)?;
            old.push(was);
        }
        for load in loads {
            let site = (base + u64::from(load.rva)) as *mut u8;
            let found = std::slice::from_raw_parts(site, ArrayLoad::LEN);
            if found[0] != 0x65 || found[2] != 0x8b {
                return Err(std::io::Error::other(format!("no TLS array load at +{:#x}", load.rva)));
            }
            let thunk = thunks + load.reg as u64 * exe_tls::THUNK_SIZE as u64;
            let call = exe_tls::call(site as u64, thunk).ok_or_else(|| std::io::Error::other("TLS thunks out of a call's reach"))?;
            std::ptr::copy_nonoverlapping(call.as_ptr(), site, call.len());
        }
        for (&page, &was) in pages.iter().zip(&old) {
            let mut unused = PAGE_PROTECTION_FLAGS(0);
            VirtualProtect(page as *const c_void, 0x1000, was, &mut unused)?;
        }
        FlushInstructionCache(GetCurrentProcess(), Some(base as *const c_void), (last + 0x1000 - base) as usize)?;
    }
    Ok(())
}

/// A page with `code` on it, executable, within a call's reach of `first` and `last`: below the
/// image first, then above it. It stays for the life of the process.
fn thunk_page(first: u64, last: u64, code: &[u8]) -> std::io::Result<u64> {
    const STEP: u64 = 0x1_0000;
    let below = (1..=0x4000u64).filter_map(|k| (first & !(STEP - 1)).checked_sub(k * STEP));
    let above = (1..=0x4000u64).map(|k| ((last + ArrayLoad::LEN as u64) & !(STEP - 1)) + k * STEP);
    for at in below.chain(above) {
        if exe_tls::call(first, at).is_none() || exe_tls::call(last, at + code.len() as u64).is_none() {
            continue;
        }
        // SAFETY: asks for fresh memory at `at`, which fails if anything is there.
        let page = unsafe { VirtualAlloc(Some(at as *const c_void), code.len(), MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        if page.is_null() {
            continue;
        }
        // SAFETY: the page was just committed with room for `code`; it is made executable once written.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), page.cast::<u8>(), code.len());
            let mut was = PAGE_PROTECTION_FLAGS(0);
            VirtualProtect(page, code.len(), PAGE_EXECUTE_READ, &mut was)?;
        }
        std::mem::forget(charge(Owner::TitleImage, Domain::Ram, 0x1000));
        return Ok(page as u64);
    }
    Err(std::io::Error::other("no free page within a call's reach of the executable"))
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

/// How the host lays out a thread's TLS array. Windows puts a 16-byte header in front of it whose
/// first u32 is the entry count (the rest isn't ours to rely on). When the thread ends, its loader
/// frees every non-null slot below that count, then the allocation at `array - 16`; measured on the
/// PC, Windows 10 IoT Enterprise build 26300. Wine allocates the bare array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Headed,
    Bare,
}

const HEADER: usize = 16;

fn layout() -> Layout {
    // SAFETY: looks up an export of ntdll, which every process has loaded.
    let wine = unsafe { GetModuleHandleW(w!("ntdll.dll")).ok().and_then(|m| GetProcAddress(m, s!("wine_get_version"))) };
    if wine.is_some() { Layout::Bare } else { Layout::Headed }
}

/// One prepared thread's title TLS: its thread, its array and the title's blocks in it, each with
/// its charge.
struct ThreadTls {
    thread: u32,
    array: usize,
    blocks: Mutex<Vec<(u32, usize, Charge)>>,
    _array: Charge,
}

impl ThreadTls {
    /// Allocates the thread's block for `b`, filled from its template, and puts it in its slot.
    fn fill(&self, b: &Block) -> std::io::Result<()> {
        let size = (b.len + b.zero_fill).max(1);
        // SAFETY: a fresh block from the process heap, filled from the image's template and stored
        // in a slot of this thread's array, which has room for every title index.
        unsafe {
            let block = HeapAlloc(GetProcessHeap()?, HEAP_ZERO_MEMORY, size);
            if block.is_null() {
                return Err(std::io::Error::other("allocating a TLS block"));
            }
            std::ptr::copy_nonoverlapping(b.template as *const u8, block.cast::<u8>(), b.len);
            *(self.array as *mut u64).add(b.index as usize) = block as u64;
            let charge = charge(Owner::TitleHeap, Domain::Ram, size as u64);
            self.blocks.lock().unwrap_or_else(|e| e.into_inner()).push((b.index, block as usize, charge));
        }
        Ok(())
    }

    /// Frees the title's blocks and, while the array is still the thread's, clears their slots,
    /// since the host's loader frees what is left in the array when the thread ends.
    fn release(&self, clear: bool) {
        // SAFETY: the process heap's handle, always valid.
        let Ok(heap) = (unsafe { GetProcessHeap() }) else { return };
        for (index, block, _charge) in self.blocks.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
            // SAFETY: each block came from this heap in `fill` and is freed once, as the thread ends
            // and no title code runs on it any more; its slot is cleared after, if the array lives.
            unsafe {
                let _ = HeapFree(heap, Default::default(), Some(block as *const _));
                if clear {
                    *(self.array as *mut u64).add(index as usize) = 0;
                }
            }
        }
    }
}

/// Gives the calling thread a TLS block for every title image, keeping the host's own entries. The
/// new array is laid out the way the host's loader expects, which frees it when the thread ends,
/// with room for every title index. Preparing a thread twice changes nothing.
pub fn prepare_thread() -> std::io::Result<()> {
    hook();
    let _loader = LoaderLock.enter();
    let blocks = blocks();
    let mut threads = threads();
    // SAFETY: reads the calling thread's own id and TEB.
    let (thread, current) = unsafe { (GetCurrentThreadId(), *teb().add(TEB_TLS_ARRAY).cast::<usize>()) };
    if let Some(n) = threads.iter().position(|t| t.thread == thread) {
        if threads[n].array == current {
            return Ok(());
        }
        // A thread that ended without its detach (terminated) and whose id came back: the host
        // freed its array, its blocks are still ours.
        threads.swap_remove(n).release(false);
    }
    let layout = layout();
    // SAFETY: the process heap is this process's; every pointer below comes from it or from the
    // TEB of the calling thread, which only this thread changes.
    unsafe {
        let heap = GetProcessHeap()?;
        let slot = teb().add(TEB_TLS_ARRAY).cast::<*mut u64>();
        let host = *slot;
        let host_len = match (host.is_null(), layout) {
            (true, _) => 0,
            (false, Layout::Headed) => *host.cast::<u8>().sub(HEADER).cast::<u32>() as usize,
            (false, Layout::Bare) => match HeapSize(heap, Default::default(), host.cast()) {
                usize::MAX => return Err(std::io::Error::other("the host's TLS array isn't on the process heap")),
                bytes => bytes / 8,
            },
        };
        if host_len > FIRST_INDEX as usize {
            return Err(std::io::Error::other(format!("the host has {host_len} TLS entries, past the title's first index")));
        }
        let len = (FIRST_INDEX + TITLE_SLOTS) as usize;
        let header = if layout == Layout::Headed { HEADER } else { 0 };
        let allocation = HeapAlloc(heap, HEAP_ZERO_MEMORY, header + len * 8).cast::<u8>();
        if allocation.is_null() {
            return Err(std::io::Error::other("allocating a TLS array"));
        }
        if layout == Layout::Headed {
            allocation.cast::<u32>().write(len as u32);
        }
        let array = allocation.add(header).cast::<u64>();
        if host_len > 0 {
            std::ptr::copy_nonoverlapping(host, array, host_len);
        }
        let tls = Arc::new(ThreadTls {
            thread,
            array: array as usize,
            blocks: Mutex::default(),
            _array: charge(Owner::TitleHeap, Domain::Ram, (header + len * 8) as u64),
        });
        for b in blocks.iter() {
            if let Err(e) = tls.fill(b) {
                tls.release(true);
                let _ = HeapFree(heap, Default::default(), Some(allocation.cast()));
                return Err(e);
            }
        }
        // The host's array stays allocated: its loader may still hold it, and it costs a few bytes.
        *slot = array;
        threads.push(tls);
    }
    Ok(())
}

/// The calling thread has its title TLS.
fn prepared() -> bool {
    // SAFETY: reads the calling thread's own id and TEB.
    let (thread, current) = unsafe { (GetCurrentThreadId(), *teb().add(TEB_TLS_ARRAY).cast::<usize>()) };
    threads().iter().any(|t| t.thread == thread && t.array == current)
}

/// Frees the calling thread's title TLS, as it ends.
fn end_thread() {
    // SAFETY: reads the calling thread's own id.
    let thread = unsafe { GetCurrentThreadId() };
    let mut threads = threads();
    if let Some(n) = threads.iter().position(|t| t.thread == thread) {
        threads.swap_remove(n).release(true);
    }
}

/// The host's loader lock, which one thread may take again while it holds it.
pub struct LoaderLock;

type Lock = unsafe extern "system" fn(flags: u32, disposition: *mut u32, cookie: *mut usize) -> i32;
type Unlock = unsafe extern "system" fn(flags: u32, cookie: usize) -> i32;

/// ntdll's `LdrLockLoaderLock` and `LdrUnlockLoaderLock`.
fn ldr() -> (Lock, Unlock) {
    static LDR: OnceLock<(Lock, Unlock)> = OnceLock::new();
    *LDR.get_or_init(|| {
        // SAFETY: looks up two exports of ntdll, which every process has loaded, and gives them
        // the signatures they have had since Windows XP (and in Wine).
        unsafe {
            let ntdll = GetModuleHandleW(w!("ntdll.dll")).expect("ntdll is loaded");
            let lock = GetProcAddress(ntdll, s!("LdrLockLoaderLock")).expect("ntdll exports LdrLockLoaderLock");
            let unlock = GetProcAddress(ntdll, s!("LdrUnlockLoaderLock")).expect("ntdll exports LdrUnlockLoaderLock");
            (
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Lock>(lock),
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Unlock>(unlock),
            )
        }
    })
}

/// The loader lock, held by this thread until dropped.
pub struct Held {
    cookie: usize,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl LoaderLock {
    pub fn enter(&self) -> Held {
        let (mut disposition, mut cookie) = (0u32, 0usize);
        // SAFETY: waits for the loader lock (flags 0), with valid out-parameters.
        unsafe { (ldr().0)(0, &mut disposition, &mut cookie) };
        Held { cookie, _not_send: std::marker::PhantomData }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // SAFETY: releases the loader lock this thread took, with its cookie.
        unsafe { (ldr().1)(0, self.cookie) };
    }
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
            unsafe { call(image.base + u64::from(rva), image.base, DLL_PROCESS_ATTACH) };
        }
        if let (true, Some(entry)) = (image.dll, image.entry) {
            // SAFETY: the entry point of a mapped, bound title DLL, called as DllMain.
            if unsafe { call(entry, image.base, DLL_PROCESS_ATTACH) } == 0 {
                return Err(format!("{}: DllMain refused to start (returned FALSE)", image.name));
            }
        }
    }
    Ok(())
}

unsafe fn call(address: u64, base: u64, reason: u32) -> i32 {
    // SAFETY: the caller passes the address of a function with the TLS callback / DllMain shape.
    let f: Callback = unsafe { std::mem::transmute(address as usize) };
    // SAFETY: as above.
    unsafe { f(base, reason, 0) }
}

/// Records that the image at `base` is starting, until [`started`].
pub fn starting(base: u64) {
    STARTING.lock().unwrap_or_else(|e| e.into_inner()).push(base);
}

/// Records that the image's start ended, and if it succeeded, that it runs, so threads that start
/// from now on get its calls. An image stays mapped once started, as a title can't unload one.
pub fn started(image: &Image, ok: bool) {
    hook();
    let mut starting = STARTING.lock().unwrap_or_else(|e| e.into_inner());
    starting.retain(|&b| b != image.base);
    if ok {
        let callbacks = image.tls.iter().flat_map(|t| &t.callbacks).map(|&rva| image.base + u64::from(rva)).collect();
        let dll_main = image.entry.filter(|_| image.dll);
        running_images().push(Running { base: image.base, callbacks, dll_main });
    }
}

/// Whether the calling thread started while an image was starting, and so is owed its calls.
pub fn missed() -> bool {
    // SAFETY: reads the calling thread's own id.
    let thread = unsafe { GetCurrentThreadId() };
    MISSED.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|m| m.0 == thread)
}

/// Makes the thread calls the calling thread missed because the images were starting as it
/// started, for those that started. On Windows the thread would have waited for them; here it
/// gets them before its own code runs. Called under the title's loader lock, so they've ended.
pub fn catch_up() {
    // SAFETY: reads the calling thread's own id.
    let thread = unsafe { GetCurrentThreadId() };
    let bases = {
        let mut missed = MISSED.lock().unwrap_or_else(|e| e.into_inner());
        let Some(n) = missed.iter().position(|m| m.0 == thread) else { return };
        missed.swap_remove(n).1
    };
    let images: Vec<_> = running_images().iter().filter(|r| bases.contains(&r.base)).cloned().collect();
    let quiet = QUIET.lock().unwrap_or_else(|e| e.into_inner()).clone();
    thread_calls(&images, &quiet, DLL_THREAD_ATTACH);
}

/// `DisableThreadLibraryCalls` for the title image at `base`: its `DllMain` gets no thread calls
/// from now on.
pub fn disable_thread_calls(base: u64) {
    QUIET.lock().unwrap_or_else(|e| e.into_inner()).push(base);
}

/// The calls for a thread starting or ending, made by the host's loader through [`ON_THREAD`].
fn on_thread(reason: u32) {
    match reason {
        DLL_THREAD_ATTACH if LIVE.load(Ordering::Acquire) => {
            if prepare_thread().is_err() {
                return;
            }
        }
        // Only a thread that got its title TLS gets the detach calls: one that started before the
        // title ran has neither, and its title code never ran.
        DLL_THREAD_DETACH if prepared() => {}
        _ => return,
    }
    let mut images = {
        let starting = STARTING.lock().unwrap_or_else(|e| e.into_inner());
        if reason == DLL_THREAD_ATTACH && !starting.is_empty() {
            // SAFETY: reads the calling thread's own id.
            let thread = unsafe { GetCurrentThreadId() };
            MISSED.lock().unwrap_or_else(|e| e.into_inner()).push((thread, starting.clone()));
        }
        running_images().clone()
    };
    let quiet = QUIET.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if reason == DLL_THREAD_DETACH {
        images.reverse();
        // SAFETY: reads the calling thread's own id.
        let thread = unsafe { GetCurrentThreadId() };
        MISSED.lock().unwrap_or_else(|e| e.into_inner()).retain(|m| m.0 != thread);
    }
    thread_calls(&images, &quiet, reason);
    if reason == DLL_THREAD_DETACH {
        end_thread();
    }
}

/// Each image's TLS callbacks then its `DllMain` (unless it turned thread calls off), for a
/// thread starting or ending.
fn thread_calls(images: &[Running], quiet: &[u64], reason: u32) {
    for image in images {
        for &callback in &image.callbacks {
            // SAFETY: a TLS callback of a started title image, which stays mapped.
            unsafe { call(callback, image.base, reason) };
        }
        if let Some(dll_main) = image.dll_main.filter(|_| !quiet.contains(&image.base)) {
            // SAFETY: the DllMain of a started title DLL, which stays mapped.
            unsafe { call(dll_main, image.base, reason) };
        }
    }
}

unsafe extern "system" fn thread_callback(_module: *mut core::ffi::c_void, reason: u32, _reserved: *mut core::ffi::c_void) {
    on_thread(reason);
}

/// The Core's TLS callback: in the executable's TLS directory, so the host's loader calls it for
/// every thread of the process as it starts and ends.
#[used]
#[unsafe(link_section = ".CRT$XLB")]
static ON_THREAD: unsafe extern "system" fn(*mut core::ffi::c_void, u32, *mut core::ffi::c_void) = thread_callback;

/// Keeps [`ON_THREAD`] in the link: the linker keeps an object file only for what is used from it.
fn hook() {
    // SAFETY: reads a static that is always initialised.
    unsafe { std::ptr::from_ref(&ON_THREAD).read_volatile() };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Binder, Exports, Name, Route, TitleDlls};

    #[test]
    fn an_executables_array_load_becomes_a_call_that_lands_on_its_index() {
        // A function as an executable's compiler writes it: the TLS array, then return it.
        let mut code = vec![0x65, 0x48, 0x8b, 0x04, 0x25, 0x58, 0, 0, 0, 0xc3];
        code.resize(0x1000, 0xcc);
        // SAFETY: fresh memory for the function, written and then patched before it runs.
        let at = unsafe { VirtualAlloc(None, 0x1000, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE) } as u64;
        assert_ne!(at, 0);
        // SAFETY: the page was just committed with room for `code`.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, code.len()) };
        let loads = xsemu_loader::array_loads(&code, 0);
        assert_eq!(loads.len(), 1);
        redirect(at, &loads, FIRST_INDEX + 5).unwrap();
        // SAFETY: the patched function: no arguments, the array entry's address in rax.
        let f: extern "system" fn() -> u64 = unsafe { std::mem::transmute(at as usize) };
        // SAFETY: the calling thread's own TEB.
        let array = unsafe { *teb().add(TEB_TLS_ARRAY).cast::<u64>() };
        assert_eq!(f(), array + u64::from(FIRST_INDEX + 5) * 8, "the executable's entry 0 is the kernel's index");
    }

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
        // SAFETY: the sample's TLS index slot, in its writable .data.
        let index = unsafe { *((base + 0x2100) as *const u32) };
        assert!((FIRST_INDEX..FIRST_INDEX + TITLE_SLOTS).contains(&index), "{index}");

        let read = xsemu_telemetry::thread::spawn("test-title", xsemu_telemetry::thread::Role::Title, move || {
            prepare_thread().unwrap();
            // SAFETY: the sample's TLS reader, on a thread prepared for it.
            let f: unsafe extern "system" fn() -> u32 = unsafe { std::mem::transmute((base + 0x1040) as usize) };
            // SAFETY: as above.
            let before = unsafe { f() };
            // A host DLL with implicit TLS of its own (on Windows), loaded after the thread was
            // prepared: the host's loader gives it an index below the title's.
            assert!(crate::host::lookup("wtsapi32.dll", Name::Name("WTSFreeMemory")).is_some());
            if layout() == Layout::Headed {
                let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
                let file = std::fs::read(system.join("wtsapi32.dll")).unwrap();
                let pe = xsemu_loader::Pe::parse(&file).unwrap();
                assert!(pe.dir(xsemu_loader::Dir::Tls).is_some(), "wtsapi32.dll has TLS of its own on Windows");
            }
            // SAFETY: as above.
            (before, unsafe { f() })
        })
        .unwrap();
        assert_eq!(read.join().unwrap(), (0x0707_0707, 0x0707_0707), "the block holds the image's template, after a host TLS load too");

        attach(&images).unwrap();
        let counter = |rva: u64| unsafe { *((base + rva) as *const u32) };
        let process_attach = |rva: u64| counter(rva + 4);
        assert_eq!(
            (process_attach(xsemu_loader::testpe::TLS_CALLBACK_CALLS), process_attach(xsemu_loader::testpe::DLL_MAIN_CALLS)),
            (1, 1),
            "one TLS callback and one DllMain call"
        );
        // Its TLS template stays in use for every thread the process starts, as a title's would.
        std::mem::forget(b);
    }
}
