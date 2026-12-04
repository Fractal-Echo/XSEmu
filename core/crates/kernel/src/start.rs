//! Starting a title's images: implicit thread-local storage, then the start-up calls Windows would
//! make for an image it loaded itself.
//!
//! A title's code reads its `thread_local` data through the thread's TLS array: `mov r64,
//! gs:[0x58]` (the TEB's `ThreadLocalStoragePointer`), then the entry at the image's index, which
//! an executable's compiler may take as 0 without reading it. That array is the host loader's: it
//! has the Core's own entry at 0, and when a host DLL with TLS loads and the array is full the
//! loader gives every thread a new one holding only the entries it knows. So the title's TLS lives
//! in an array of its own per thread, [`TITLE_SLOTS`] entries, the executable's block at 0 and its
//! DLLs' from 1, reached through one dynamic TLS slot of the Core's (inline in the TEB, at
//! `0x1480 + slot * 8`). Each image's array loads read that slot instead (same instruction, another
//! address; [`crate::tls_loads`]), and each image's index variable holds its entry in the title's
//! array. A title DLL loaded late gets a block on every thread already running. The title's arrays
//! and blocks are charged to `title.heap` and freed as the thread ends.
//!
//! Windows calls every DLL it loaded on each thread that starts and ends, whoever created the
//! thread. The title's images get the same from the Core's own TLS callback, which the host's
//! loader calls for every thread of the process: once a title runs, a new thread is prepared, then
//! each started image gets its TLS callbacks and `DllMain` with `DLL_THREAD_ATTACH`, in start
//! order; as it ends, `DLL_THREAD_DETACH` in reverse order, then its title TLS is freed. Threads
//! already running when the title gets its TLS (the PC runtime's thread pool workers, which complete
//! the title's asynchronous calls on the title's callbacks) get their title array and blocks then,
//! with no start-up calls: those came before the title ran.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{
    GetProcessHeap, HEAP_ZERO_MEMORY, HeapAlloc, HeapFree, PAGE_EXECUTE_READWRITE, PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThreadId, TLS_OUT_OF_INDEXES, TlsAlloc};
use windows::core::{s, w};
use xsemu_loader::{ArrayLoad, Loaded, Tls};
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use crate::tls_loads;

const DLL_PROCESS_ATTACH: u32 = 1;
const DLL_THREAD_ATTACH: u32 = 2;
const DLL_THREAD_DETACH: u32 = 3;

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

/// Title images with TLS a process can have, the executable's at 0: each prepared thread's array has
/// room for them all, so an image loaded late only fills its entry in.
pub const TITLE_SLOTS: u32 = 64;

/// The Core's dynamic TLS slot that holds each thread's title array, once taken.
static SLOT: Mutex<Option<u32>> = Mutex::new(None);

/// The slot holding the title's array: one of the 64 the TEB holds inline, so a single `mov` reads it.
fn slot() -> std::io::Result<u32> {
    let mut slot = SLOT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = *slot {
        return Ok(s);
    }
    // SAFETY: takes a dynamic TLS slot for the life of the process.
    let s = unsafe { TlsAlloc() };
    if s == TLS_OUT_OF_INDEXES || s >= tls_loads::INLINE_SLOTS {
        return Err(std::io::Error::other(format!("no inline TLS slot for the title's array (got {s:#x})")));
    }
    *slot = Some(s);
    Ok(s)
}

/// The calling thread's value in the TLS slot `slot`, read from its TEB (`TlsGetValue` would clear
/// the thread's last error, which may be the title's).
fn slot_value(slot: u32) -> usize {
    // SAFETY: the TEB's inline slots, of the calling thread; `slot` is below 64.
    unsafe { *teb().add(tls_loads::TEB_TLS_SLOTS as usize + slot as usize * 8).cast::<usize>() }
}

fn set_slot_value(slot: u32, value: usize) {
    // SAFETY: as in `slot_value`; only this thread writes its own slots.
    unsafe { *teb().add(tls_loads::TEB_TLS_SLOTS as usize + slot as usize * 8).cast::<usize>() = value };
}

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

/// Gives each image with a TLS directory its entry in the title's array (the executable 0, DLLs from
/// 1), points its array loads at the title's array and writes its entry into its index variable,
/// keeps its template for the threads to come, and gives every thread already prepared its block.
pub fn assign_tls(images: &[Image]) -> std::io::Result<()> {
    hook();
    let slot = slot()?;
    // The loader lock comes before the lists, always: a thread starting takes them under it.
    let _loader = LoaderLock.enter();
    LIVE.store(true, Ordering::Release);
    let mut blocks = blocks();
    let mut threads = threads();
    adopt_running_threads(slot, &blocks, &mut threads)?;
    for (image, tls) in images.iter().filter_map(|i| i.tls.as_ref().map(|t| (i, t))) {
        let index = if image.dll { 1 + blocks.iter().filter(|b| b.index != 0).count() as u32 } else { 0 };
        if index >= TITLE_SLOTS || (index == 0 && blocks.iter().any(|b| b.index == 0)) {
            return Err(std::io::Error::other(format!("no TLS entry left for {} (room for {TITLE_SLOTS})", image.name)));
        }
        let base = image.base;
        point_loads(base, &tls.array_loads, slot)?;
        write_u32(base + u64::from(tls.index_rva), index)?;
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

/// Gives every thread already running its title array, with a block for every image so far. Title
/// code runs on threads the Core never started: the PC runtime completes the title's asynchronous
/// calls on the process's thread pool, whose workers may have started before the title (for the
/// GPU driver, the PC runtime, the audio output), and a thread that started before the title got no
/// start call. Each one's slot is written in its TEB under the loader lock, which a thread holds to
/// start or end, through `WriteProcessMemory` so a thread past its end is skipped, not faulted on.
fn adopt_running_threads(slot: u32, blocks: &[Block], threads: &mut Vec<Arc<ThreadTls>>) -> std::io::Result<()> {
    use windows::Win32::System::Diagnostics::Debug::WriteProcessMemory;
    for (thread, teb) in running_threads() {
        if threads.iter().any(|t| t.thread == thread) {
            continue;
        }
        let tls = ThreadTls::new(thread)?;
        for b in blocks {
            if let Err(e) = tls.fill(b) {
                tls.release();
                return Err(e);
            }
        }
        let at = teb + tls_loads::TEB_TLS_SLOTS as usize + slot as usize * 8;
        // SAFETY: the inline TLS slot of a thread of this process, in its TEB; a TEB already freed
        // fails the write instead of faulting.
        let written = unsafe {
            WriteProcessMemory(GetCurrentProcess(), at as *const c_void, (&raw const tls.array).cast(), size_of::<usize>(), None)
        };
        if written.is_ok() {
            threads.push(tls);
        } else {
            tls.release();
        }
    }
    Ok(())
}

/// The id and TEB of every thread of this process but the calling one.
fn running_threads() -> Vec<(u32, usize)> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows::Win32::System::Threading::{GetCurrentProcessId, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
    #[repr(C)]
    #[derive(Default)]
    struct BasicInformation {
        exit_status: i32,
        teb: usize,
        client_id: [usize; 2],
        affinity: usize,
        priority: i32,
        base_priority: i32,
    }
    type Query = unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32, *mut u32) -> i32;
    // SAFETY: ntdll's NtQueryInformationThread, which every process has, with its signature.
    let Some(query) = (unsafe { GetModuleHandleW(w!("ntdll.dll")).ok().and_then(|m| GetProcAddress(m, s!("NtQueryInformationThread"))) })
    else {
        return Vec::new();
    };
    // SAFETY: as above.
    let query = unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, Query>(query) };
    // SAFETY: plain queries of this process's own threads; every handle is closed.
    unsafe {
        let (me, process) = (GetCurrentThreadId(), GetCurrentProcessId());
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) else { return Vec::new() };
        let mut entry = THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..Default::default() };
        let mut found = Vec::new();
        let mut more = Thread32First(snapshot, &mut entry).is_ok();
        while more {
            if entry.th32OwnerProcessID == process
                && entry.th32ThreadID != me
                && let Ok(handle) = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, entry.th32ThreadID)
            {
                let mut info = BasicInformation::default();
                let status = query(handle.0, 0, (&raw mut info).cast(), size_of::<BasicInformation>() as u32, std::ptr::null_mut());
                const STILL_ACTIVE: i32 = 0x103;
                if status >= 0 && info.teb != 0 && info.exit_status == STILL_ACTIVE {
                    found.push((entry.th32ThreadID, info.teb));
                }
                let _ = CloseHandle(handle);
            }
            more = Thread32Next(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
        found
    }
}

/// Turns each TLS array load of the image at `base` into a load of the title's array from `slot`.
/// Runs before any of the image's code does.
fn point_loads(base: u64, loads: &[ArrayLoad], slot: u32) -> std::io::Result<()> {
    let Some(last) = loads.iter().map(|l| l.rva).max() else { return Ok(()) };
    let mut pages: Vec<u64> =
        loads.iter().flat_map(|l| [base + u64::from(l.rva), base + u64::from(l.rva) + 8]).map(|a| a & !0xfff).collect();
    pages.sort_unstable();
    pages.dedup();
    let mut old = Vec::with_capacity(pages.len());
    // SAFETY: every page holds a load the loader decoded in the image's code, which nothing runs
    // yet; each is made writable for the change and its protection put back.
    unsafe {
        for &page in &pages {
            let mut was = PAGE_PROTECTION_FLAGS(0);
            VirtualProtect(page as *const c_void, 0x1000, PAGE_EXECUTE_READWRITE, &mut was)?;
            old.push(was);
        }
        for load in loads {
            let site = (base + u64::from(load.rva)) as *mut u8;
            let found = std::slice::from_raw_parts(site, ArrayLoad::LEN);
            if xsemu_loader::array_loads(found, 0) != [ArrayLoad { rva: 0, reg: load.reg }] {
                return Err(std::io::Error::other(format!("no TLS array load at +{:#x}", load.rva)));
            }
            let to = tls_loads::slot_load(load.reg, slot);
            std::ptr::copy_nonoverlapping(to.as_ptr(), site, to.len());
        }
        for (&page, &was) in pages.iter().zip(&old) {
            let mut unused = PAGE_PROTECTION_FLAGS(0);
            VirtualProtect(page as *const c_void, 0x1000, was, &mut unused)?;
        }
        FlushInstructionCache(GetCurrentProcess(), Some(base as *const c_void), u64::from(last) as usize + ArrayLoad::LEN)?;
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

/// One prepared thread's title TLS: its thread, its array and the title's blocks in it, each with
/// its charge.
struct ThreadTls {
    thread: u32,
    array: usize,
    blocks: Mutex<Vec<(u32, usize, Charge)>>,
    _array: Charge,
}

impl ThreadTls {
    /// The title array for `thread`, with no blocks yet.
    fn new(thread: u32) -> std::io::Result<Arc<ThreadTls>> {
        let len = TITLE_SLOTS as usize * 8;
        // SAFETY: a fresh zeroed array from the process heap, owned by the thread's `ThreadTls`.
        let array = unsafe { HeapAlloc(GetProcessHeap()?, HEAP_ZERO_MEMORY, len) };
        if array.is_null() {
            return Err(std::io::Error::other("allocating a title TLS array"));
        }
        Ok(Arc::new(ThreadTls {
            thread,
            array: array as usize,
            blocks: Mutex::default(),
            _array: charge(Owner::TitleHeap, Domain::Ram, len as u64),
        }))
    }

    /// Allocates the thread's block for `b`, filled from its template, and puts it in its slot.
    fn fill(&self, b: &Block) -> std::io::Result<()> {
        let size = (b.len + b.zero_fill).max(1);
        // SAFETY: a fresh block from the process heap, filled from the image's template and stored
        // in this thread's title array, which has room for every title entry.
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

    /// Frees the title's blocks and the array, once no title code runs on the thread any more.
    fn release(&self) {
        // SAFETY: the process heap's handle, always valid.
        let Ok(heap) = (unsafe { GetProcessHeap() }) else { return };
        for (_index, block, _charge) in self.blocks.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
            // SAFETY: each block came from this heap in `fill` and is freed once.
            unsafe {
                let _ = HeapFree(heap, Default::default(), Some(block as *const _));
            }
        }
        // SAFETY: the array came from this heap in `prepare_thread` and is freed once, here.
        unsafe {
            let _ = HeapFree(heap, Default::default(), Some(self.array as *const _));
        }
    }
}

/// Gives the calling thread its title array, with a block for every title image, in the Core's TLS
/// slot. Preparing a thread twice changes nothing.
pub fn prepare_thread() -> std::io::Result<()> {
    hook();
    let slot = slot()?;
    let _loader = LoaderLock.enter();
    let blocks = blocks();
    let mut threads = threads();
    // SAFETY: reads the calling thread's own id.
    let thread = unsafe { GetCurrentThreadId() };
    let current = slot_value(slot);
    if let Some(n) = threads.iter().position(|t| t.thread == thread) {
        if threads[n].array == current {
            return Ok(());
        }
        // A thread that ended without its detach (terminated) and whose id came back.
        threads.swap_remove(n).release();
    }
    let tls = ThreadTls::new(thread)?;
    for b in blocks.iter() {
        if let Err(e) = tls.fill(b) {
            tls.release();
            return Err(e);
        }
    }
    set_slot_value(slot, tls.array);
    threads.push(tls);
    Ok(())
}

/// Readies the calling thread for title code when it isn't yet: a thread that started before the
/// title ran, which a module calls title code on (a callback). It gets what a thread starting now
/// gets: its title TLS, then each started image's thread attach calls.
pub fn ready_thread() {
    if !prepared() {
        on_thread(DLL_THREAD_ATTACH);
    }
}

/// The calling thread has its title TLS.
fn prepared() -> bool {
    let Some(slot) = *SLOT.lock().unwrap_or_else(|e| e.into_inner()) else { return false };
    // SAFETY: reads the calling thread's own id.
    let thread = unsafe { GetCurrentThreadId() };
    let current = slot_value(slot);
    threads().iter().any(|t| t.thread == thread && t.array == current)
}

/// Frees the calling thread's title TLS, as it ends.
fn end_thread() {
    // SAFETY: reads the calling thread's own id.
    let thread = unsafe { GetCurrentThreadId() };
    let mut threads = threads();
    if let Some(n) = threads.iter().position(|t| t.thread == thread) {
        if let Some(slot) = *SLOT.lock().unwrap_or_else(|e| e.into_inner()) {
            set_slot_value(slot, 0);
        }
        threads.swap_remove(n).release();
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

    fn on_wine() -> bool {
        // SAFETY: looks up an export of ntdll, which every process has loaded.
        unsafe { GetModuleHandleW(w!("ntdll.dll")).ok().and_then(|m| GetProcAddress(m, s!("wine_get_version"))).is_some() }
    }

    #[test]
    fn an_array_load_reads_the_title_array_from_the_cores_slot() {
        // A function as a compiler writes it: the TLS array, then return it.
        let mut code = vec![0x65, 0x48, 0x8b, 0x04, 0x25, 0x58, 0, 0, 0, 0xc3];
        code.resize(0x1000, 0xcc);
        // SAFETY: fresh memory for the function, written and then pointed at the slot before it runs.
        let at = unsafe {
            windows::Win32::System::Memory::VirtualAlloc(
                None,
                0x1000,
                windows::Win32::System::Memory::MEM_RESERVE | windows::Win32::System::Memory::MEM_COMMIT,
                PAGE_EXECUTE_READWRITE,
            )
        } as u64;
        assert_ne!(at, 0);
        // SAFETY: the page was just committed with room for `code`.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, code.len()) };
        let loads = xsemu_loader::array_loads(&code, 0);
        assert_eq!(loads, [ArrayLoad { rva: 0, reg: 0 }]);
        let slot = slot().unwrap();
        point_loads(at, &loads, slot).unwrap();
        // SAFETY: the patched function: no arguments, the slot's value in rax.
        let f: extern "system" fn() -> u64 = unsafe { std::mem::transmute(at as usize) };
        set_slot_value(slot, 0x1234_5678);
        assert_eq!(f(), 0x1234_5678, "the load reads the Core's slot");
        set_slot_value(slot, 0);
    }

    #[test]
    fn a_shipped_dll_gets_its_tls_and_its_start_up_calls() {
        let _serial = crate::physical::tests::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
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

        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (running, started) = std::sync::mpsc::channel::<()>();
        let early = xsemu_telemetry::thread::spawn("test-early", xsemu_telemetry::thread::Role::Title, move || {
            running.send(()).unwrap();
            wait.recv().unwrap();
            // SAFETY: the sample's TLS reader, on a thread that started before the title had TLS.
            let f: unsafe extern "system" fn() -> u32 = unsafe { std::mem::transmute((base + 0x1040) as usize) };
            // SAFETY: as above.
            unsafe { f() }
        })
        .unwrap();
        started.recv().unwrap();
        assign_tls(&images).unwrap();
        go.send(()).unwrap();
        assert_eq!(early.join().unwrap(), 0x0707_0707, "a thread running before the title gets its TLS too");
        // SAFETY: the sample's TLS index slot, in its writable .data.
        let index = unsafe { *((base + 0x2100) as *const u32) };
        assert!((1..TITLE_SLOTS).contains(&index), "a DLL's entry in the title's array: {index}");

        let read = xsemu_telemetry::thread::spawn("test-title", xsemu_telemetry::thread::Role::Title, move || {
            prepare_thread().unwrap();
            // SAFETY: the sample's TLS reader, on a thread prepared for it.
            let f: unsafe extern "system" fn() -> u32 = unsafe { std::mem::transmute((base + 0x1040) as usize) };
            // SAFETY: as above.
            let before = unsafe { f() };
            // A host DLL with implicit TLS of its own (on Windows), loaded after the thread was
            // prepared: the host's loader gives it an index, and may give the thread a new array.
            assert!(crate::host::lookup("wtsapi32.dll", Name::Name("WTSFreeMemory")).is_some());
            // The host's loader replacing the thread's array, as it does when a full one grows,
            // leaves the title's blocks where they are.
            // SAFETY: the calling thread's own TEB; the host's array stays allocated and is put back.
            let host = unsafe { *teb().add(0x58).cast::<usize>() };
            let replaced = [0u64; 4];
            // SAFETY: as above.
            unsafe { *teb().add(0x58).cast::<usize>() = replaced.as_ptr() as usize };
            // SAFETY: as above.
            let during = unsafe { f() };
            // SAFETY: as above.
            unsafe { *teb().add(0x58).cast::<usize>() = host };
            assert_eq!(during, 0x0707_0707);
            if !on_wine() {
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
