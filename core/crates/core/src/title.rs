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

use xsemu_kernel::files;
use xsemu_kernel::start::Image;
use xsemu_kernel::title::{self, Exe};
use xsemu_kernel::{Binder, TitleDlls};
use xsemu_loader::map::{Reserved, reserve, stage};
use xsemu_loader::{Package, Pe};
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

/// Reserves the title's image range and says what happened on stderr. A folder without a package
/// isn't an error: `run` runs the harness in place of a title.
pub fn reserve_early(game: &Path) -> Option<Reserved> {
    let attempt = || -> Result<Reserved, String> {
        let package = Package::open(game).map_err(|e| e.to_string())?;
        let pe = headers(&package.exe).map_err(|e| format!("{}: {e}", package.exe.display()))?;
        reserve(&pe).map_err(|e| e.to_string())
    };
    match attempt() {
        Ok(r) => {
            let place = if r.at_preferred_base { "its preferred base" } else { "a new base: the preferred one is taken" };
            eprintln!("xsemu-core: title image reserved at 0x{:x} (0x{:x} bytes), {place}", r.base(), r.len());
            Some(r)
        }
        Err(e) => {
            eprintln!("xsemu-core: no title image reserved: {e}");
            None
        }
    }
}

/// The title's main thread, running its entry point.
pub struct Running {
    pub name: String,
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
    let package = Package::open(game).map_err(|e| e.to_string())?;
    let folder = std::path::absolute(&package.folder).map_err(|e| format!("{}: {e}", package.folder.display()))?;
    let sandbox = std::path::absolute(sandbox).map_err(|e| format!("{}: {e}", sandbox.display()))?;
    files::set_sandbox(&folder, &sandbox)?;
    std::env::set_current_dir(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    confine(&sandbox)?;
    let name = package.exe.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let at = |e: &dyn std::fmt::Display| format!("{name}: {e}");
    let file = std::fs::read(&package.exe).map_err(|e| at(&e))?;
    let pe = Pe::parse(&file).map_err(|e| at(&e))?;
    let folder = package.exe.parent().unwrap_or(&package.folder);
    let dlls = TitleDlls::mapped(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    let title = title::install(Binder::live(xsemu_kernel::core_exports(), dlls))?;

    let staged = stage(reserved, &pe, &file).map_err(|e| at(&e))?;
    title.set_exe(Exe { path: package.exe.clone(), base: staged.base(), exports: staged.exports().clone() });
    let mapped = title.locked(|| staged.finish(&pe, &title.binder)).map_err(|held| {
        let why = at(&held.error);
        // Its exports may already be bound into the title's DLLs: the memory stays as it is.
        std::mem::forget(held);
        why
    })?;
    let exe = Image::of(name.clone(), &mapped.loaded, false);
    // The executable stays mapped until the process ends, as a process's image does.
    std::mem::forget(mapped);
    let entry = exe.entry.ok_or_else(|| at(&"the executable has no entry point"))?;
    title.start_exe(exe)?;

    let stack = usize::try_from(pe.stack_reserve).ok().filter(|&s| s > 0);
    let main = spawn_with_stack("title main", Role::Title, stack, move || {
        // SAFETY: `entry` is the mapped, bound and started executable's entry point, called as
        // Windows calls a process's: on a thread of its own, with the process environment block.
        unsafe { std::mem::transmute::<u64, extern "system" fn(*mut c_void) -> u32>(entry)(peb()) }
    })
    .map_err(|e| at(&e))?;
    Ok(Running { name, main: Some(main) })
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
    fn a_title_folder_reserves_its_image_range() {
        let dir = std::env::temp_dir().join(format!("xsemu-title-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(std::env::current_exe().unwrap(), dir.join("Game.exe")).unwrap();
        std::fs::write(dir.join("MicrosoftGame.config"), r#"<Executable Name="Game.exe"/>"#).unwrap();
        let reserved = super::reserve_early(&dir);
        let nothing = super::reserve_early(&dir.join("missing"));
        std::fs::remove_dir_all(&dir).unwrap();
        let reserved = reserved.unwrap();
        assert!(!reserved.is_empty() && reserved.base().is_multiple_of(0x10000));
        assert!(nothing.is_none());
    }

    #[test]
    fn a_title_runs_its_entry_point_on_a_main_thread_with_its_tls() {
        use xsemu_loader::testpe::{Builder, TLS_CALLBACK_CALLS};
        let dir = std::env::temp_dir().join(format!("xsemu-run-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut exe = Builder::sample().build();
        // The entry point becomes the sample's function returning the first u32 of the calling
        // thread's TLS block, whose template is all 7s.
        exe[0xa8..0xac].copy_from_slice(&0x1040u32.to_le_bytes());
        std::fs::write(dir.join("Game.exe"), exe).unwrap();
        std::fs::write(dir.join("MicrosoftGame.config"), r#"<Executable Name="Game.exe"/>"#).unwrap();

        let reserved = super::reserve_early(&dir).unwrap();
        let cwd = std::env::current_dir().unwrap();
        let mut running = super::start(&dir, reserved, &dir.join("sandbox"), |_| Ok(())).unwrap();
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
        assert_eq!(running.name, "Game.exe");
        assert_eq!(code, 0x0707_0707, "the main thread has the executable's TLS");
        // SAFETY: the executable stays mapped; its callback's counts are u32s by reason.
        let calls = |reason: u64| unsafe { ((base + TLS_CALLBACK_CALLS + 4 * reason) as *const u32).read_volatile() };
        assert_eq!(calls(1), 1, "the TLS callback saw the process start once");
        assert!(calls(2) >= 1, "and the main thread start");
    }
}
