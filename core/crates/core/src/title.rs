//! The title, from its address space to its entry point. `run` reserves the image range of the
//! executable the game folder's package starts as soon as the process starts, before the window,
//! the pipe and the GPU driver exist, so nothing else can sit where the title expects its image.
//! Once the launcher's pipe and the crash handler are up, [`start`] maps the executable into that
//! range, binds its imports through the kernel (loading the DLLs it ships), starts its DLLs and its
//! own TLS as Windows starts a process, and runs its entry point on the title's main thread.

use std::ffi::c_void;
use std::io::Read;
use std::path::Path;
use std::thread::JoinHandle;

use xsemu_gpu::xs::abi::Edition;
use xsemu_kernel::files;
use xsemu_kernel::start::{Image, prepare_thread};
use xsemu_kernel::title::{self, Exe};
use xsemu_kernel::{Binder, TitleDlls};
use xsemu_loader::map::{Reserved, reserve, stage};
use xsemu_loader::{Package, PackageError, Pe};
use xsemu_telemetry::thread::{Role, spawn_with_stack};

const HEADER_BYTES: u64 = 64 * 1024;

/// The executable's headers: the first 64 KiB, or the whole file when its headers are larger.
fn headers(exe: &Path) -> Result<Pe, String> {
    let mut first = Vec::new();
    let mut f = std::fs::File::open(exe).map_err(|e| e.to_string())?;
    f.by_ref().take(HEADER_BYTES).read_to_end(&mut first).map_err(|e| e.to_string())?;
    match Pe::parse(&first) {
        Err(xsemu_loader::Error::Truncated(_)) => Pe::parse(&std::fs::read(exe).map_err(|e| e.to_string())?).map_err(|e| e.to_string()),
        other => other.map_err(|e| e.to_string()),
    }
}

/// Reserves the title's image range and says where on stderr. `None` for a folder without a
/// package, where `run` runs the harness instead; an error when the package is there but its
/// executable can't be read or placed, which fails the run.
pub fn reserve_early(game: &Path) -> Result<Option<Reserved>, String> {
    let package = match Package::open(game) {
        Ok(p) => p,
        Err(PackageError::NoConfig(_)) => {
            eprintln!("xsemu-core: {} has no package: running the harness", game.display());
            return Ok(None);
        }
        Err(e) => return Err(e.to_string()),
    };
    let pe = headers(&package.exe).map_err(|e| format!("{}: {e}", package.exe.display()))?;
    let r = reserve(&pe).map_err(|e| format!("{}: {e}", package.exe.display()))?;
    let place = if r.at_preferred_base { "its preferred base" } else { "a new base: the preferred one is taken" };
    eprintln!("xsemu-core: title image reserved at 0x{:x} (0x{:x} bytes), {place}", r.base(), r.len());
    Ok(Some(r))
}

/// The title's main thread, running its entry point.
pub struct Running {
    main: Option<JoinHandle<u32>>,
}

impl Running {
    /// The entry point's return value, once it has returned.
    pub fn exited(&mut self) -> Option<u32> {
        if !self.main.as_ref().is_some_and(JoinHandle::is_finished) {
            return None;
        }
        self.main.take()?.join().ok()
    }
}

/// Maps the game folder's executable into `reserved`, binds and starts it, and starts its main
/// thread at its entry point. Before any of the title's code runs, its file paths are mapped into
/// `sandbox` (the package read-only), and `confine` confines the process to it: `run` passes
/// [`files::confine`]; tests, which share their process, pass nothing that changes it.
/// Fails before any title code runs when the image can't be mapped or bound, and afterwards when a
/// DLL it imports from refuses to start, as Windows fails a process start. The process runs one
/// title, so this succeeds at most once.
pub fn start(game: &Path, reserved: Reserved, sandbox: &Path, confine: fn(&Path) -> Result<(), String>) -> Result<Running, String> {
    // Absolute first: the title starts in its package folder, which changes the current folder.
    let game = std::path::absolute(game).map_err(|e| format!("{}: {e}", game.display()))?;
    let package = Package::open(&game).map_err(|e| e.to_string())?;
    let mode = |advanced| if advanced { xsemu_memory::profile::Mode::Advanced } else { xsemu_memory::profile::Mode::Standard };
    xsemu_memory::profile::set_modes(mode(package.advanced_memory[0]), mode(package.advanced_memory[1]));
    let folder = package.folder.clone();
    let sandbox = std::path::absolute(sandbox).map_err(|e| format!("{}: {e}", sandbox.display()))?;
    files::set_sandbox(&folder, &sandbox)?;
    // The title's saves, per title id: without one, the save classes fail.
    if let Some(id) = package.folder_id() {
        // One title per process: a second start keeps the first title's folder.
        let _ = xsemu_kernel::gameruntime::set_folder(sandbox.clone(), sandbox.join("saves").join(id));
        // The pipeline record goes with the caches it lets a warm-up fill.
        if xsemu_gpu::xs::pipeline_cache::enabled()
            && let Err(e) = xsemu_gpu::xs::record::open(Some(xsemu_gpu::xs::record::path(&sandbox, id)))
        {
            eprintln!("xsemu-core: the pipeline record: {e}");
        }
    }
    std::env::set_current_dir(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    confine(&sandbox)?;
    let name = package.exe.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let at = |e: &dyn std::fmt::Display| format!("{name}: {e}");
    let file = std::fs::read(&package.exe).map_err(|e| at(&e))?;
    let pe = Pe::parse(&file).map_err(|e| at(&e))?;
    match gdk_edition(&pe, &file) {
        Some(gdk) => {
            xsemu_gpu::xs::set_title_gdk(gdk);
            eprintln!("xsemu-core: {name} was built with GXDK {gdk}: the {:?} queue and list tables", Edition::of_gdk(gdk));
        }
        None => eprintln!("xsemu-core: {name} names no GXDK edition in .xbld: the Marked queue and list tables"),
    }
    let folder = package.exe.parent().unwrap_or(&package.folder);
    let dlls = TitleDlls::mapped(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    xsemu_memory::gpu_visible::enforce();
    xsemu_gpu::xs::set_place(title::place);
    let title = title::install(Binder::live(crate::title_exports(), dlls))?;

    let staged = stage(reserved, &pe, &file).map_err(|e| at(&e))?;
    title.set_exe(Exe {
        path: package.exe.clone(),
        base: staged.base(),
        len: u64::from(pe.size_of_image),
        exports: staged.exports().clone(),
    });

    // The process starts on its main thread, as on Windows: that thread gets its title TLS first,
    // so the DLLs' `DllMain`s and every TLS callback run with the TLS they read.
    let stack = usize::try_from(pe.stack_reserve).ok().filter(|&s| s > 0);
    let (started, start_result) = std::sync::mpsc::channel();
    let exe_name = name.clone();
    let main = spawn_with_stack("title main", Role::Title, stack, move || {
        let at = |e: &dyn std::fmt::Display| format!("{exe_name}: {e}");
        let start = || -> Result<u64, String> {
            prepare_thread().map_err(|e| at(&e))?;
            let mapped = title.locked(|| staged.finish(&pe, &title.binder)).map_err(|held| {
                let why = at(&held.error);
                // Its exports may already be bound into the title's DLLs: the memory stays as it is.
                std::mem::forget(held);
                why
            })?;
            let exe = Image::of(exe_name.clone(), &mapped.loaded, false);
            // The executable stays mapped until the process ends, as a process's image does.
            std::mem::forget(mapped);
            let entry = exe.entry.ok_or_else(|| at(&"the executable has no entry point"))?;
            title.start_exe(exe)?;
            Ok(entry)
        };
        match start() {
            Ok(entry) => {
                let _ = started.send(Ok(()));
                // SAFETY: `entry` is the mapped, bound and started executable's entry point, called
                // as Windows calls a process's, with the process environment block.
                unsafe { std::mem::transmute::<u64, extern "system" fn(*mut c_void) -> u32>(entry)(peb()) }
            }
            Err(why) => {
                let _ = started.send(Err(why));
                0
            }
        }
    })
    .map_err(|e| at(&e))?;
    match start_result.recv() {
        Ok(Ok(())) => Ok(Running { main: Some(main) }),
        Ok(Err(why)) => Err(why),
        Err(_) => Err(at(&"the main thread ended before the title started")),
    }
}

/// The GXDK edition the executable was built with, from its `.xbld` section: it picks the
/// generation of the console's queue and list tables.
fn gdk_edition(pe: &Pe, file: &[u8]) -> Option<u32> {
    let s = pe.sections.iter().find(|s| s.name == ".xbld")?;
    let raw = file.get(s.raw_offset as usize..)?;
    Edition::gdk_of_xbld(&raw[..raw.len().min(s.raw_size as usize)])
}

/// This process's environment block.
fn peb() -> *mut c_void {
    let peb: *mut c_void;
    // SAFETY: on x64 Windows, GS holds the thread's TEB, whose `ProcessEnvironmentBlock` is at 0x60.
    unsafe { std::arch::asm!("mov {}, gs:[0x60]", out(reg) peb, options(nostack, readonly, preserves_flags)) };
    peb
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_gdk_edition_comes_from_the_xbld_section() {
        use xsemu_loader::{Pe, Section};
        let mut file = xsemu_loader::testpe::Builder::sample().build();
        let mut pe = Pe::parse(&file).unwrap();
        assert_eq!(super::gdk_edition(&pe, &file), None);
        let xbld = b"_xbld_edition_sdktype=GXDK,241000\0_xbld_other=1";
        let at = file.len() as u32;
        file.extend_from_slice(xbld);
        pe.sections.push(Section {
            name: ".xbld".into(),
            virtual_address: 0,
            virtual_size: 0,
            raw_offset: at,
            raw_size: xbld.len() as u32,
            characteristics: Section::READ,
        });
        assert_eq!(super::gdk_edition(&pe, &file), Some(241000));
    }

    #[test]
    fn a_title_folder_reserves_its_image_range() {
        let dir = std::env::temp_dir().join(format!("xsemu-title-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(std::env::current_exe().unwrap(), dir.join("Game.exe")).unwrap();
        std::fs::write(dir.join("MicrosoftGame.config"), r#"<Executable Name="Game.exe"/>"#).unwrap();
        let reserved = super::reserve_early(&dir);
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        let nothing = super::reserve_early(&dir.join("empty"));
        let missing = super::reserve_early(&dir.join("missing"));
        std::fs::write(dir.join("Game.exe"), b"MZ").unwrap();
        let broken = super::reserve_early(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        let reserved = reserved.unwrap().unwrap();
        assert!(!reserved.is_empty() && reserved.base().is_multiple_of(0x10000));
        assert!(matches!(nothing, Ok(None)), "no package: the harness");
        assert!(missing.is_err(), "a game folder that isn't there fails the run");
        assert!(broken.is_err(), "a package whose executable can't be placed fails the run");
    }

    #[test]
    fn a_title_runs_its_entry_point_on_a_main_thread_with_its_tls() {
        use xsemu_loader::testpe::{Builder, TLS_CALLBACK_CALLS, TLS_CALLBACK_SAW};
        let dir = std::env::temp_dir().join(format!("xsemu-run-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut exe = Builder::sample().callback_reads_tls().build();
        // The entry point becomes the sample's function returning the first u32 of the calling
        // thread's TLS block, whose template is all 7s.
        exe[0xa8..0xac].copy_from_slice(&0x1040u32.to_le_bytes());
        std::fs::write(dir.join("Game.exe"), exe).unwrap();
        std::fs::write(dir.join("MicrosoftGame.config"), r#"<Executable Name="Game.exe"/>"#).unwrap();

        let reserved = super::reserve_early(&dir).unwrap().unwrap();
        let cwd = std::env::current_dir().unwrap();
        // Named relative to the current folder, which the start changes to the package's.
        std::env::set_current_dir(std::env::temp_dir()).unwrap();
        let relative = std::path::Path::new(dir.file_name().unwrap());
        let mut running = super::start(relative, reserved, &relative.join("sandbox"), |_| Ok(())).unwrap();
        let code = loop {
            match running.exited() {
                Some(code) => break code,
                None => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        };
        let base = xsemu_kernel::title::get().unwrap().exe().unwrap().base;
        assert_eq!(std::env::current_dir().unwrap(), dir, "the title starts in its package folder");
        std::env::set_current_dir(cwd).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(code, 0x0707_0707, "the main thread has the executable's TLS");
        // SAFETY: the executable stays mapped; its callback's counts are u32s by reason.
        let calls = |reason: u64| unsafe { ((base + TLS_CALLBACK_CALLS + 4 * reason) as *const u32).read_volatile() };
        assert_eq!(calls(1), 1, "the TLS callback saw the process start once");
        // SAFETY: as above; the callback stores what it read from its thread's TLS block.
        let saw = unsafe { ((base + TLS_CALLBACK_SAW) as *const u32).read_volatile() };
        assert_eq!(saw, 0x0707_0707, "the process-start callback ran with the main thread's TLS");
    }
}
