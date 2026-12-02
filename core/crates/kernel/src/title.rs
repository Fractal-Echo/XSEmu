//! The running title, process-wide: the binder its images bind through, and its executable. The
//! Core's own implementations of Windows functions (the loader functions first) answer from here,
//! since a title calls them as plain functions with no context of ours.
//!
//! Loading and starting title DLLs happens under the host's own loader lock (ntdll's), as Windows
//! does for its DLLs. It is reentrant, because a `DllMain` may load another DLL, and each image's
//! start is recorded before its `DllMain` runs, so a nested load never starts it twice. Being the
//! host's lock, it also orders the title's starts with the calls for threads starting and ending,
//! which the host's loader makes under it: a thread a `DllMain` starts waits until that DLL has
//! started, then gets its thread call.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use xsemu_loader::ExportTable;

use crate::Binder;
use crate::start::{Image, LoaderLock, assign_tls, attach, running};

pub struct Title {
    pub binder: Binder,
    exe: OnceLock<Exe>,
    lock: LoaderLock,
    /// Each started image by base: `Ok` once its start began, the reason when it refused.
    started: Mutex<HashMap<u64, Result<(), String>>>,
}

/// The title's executable, once mapped.
#[derive(Clone, Debug)]
pub struct Exe {
    pub path: PathBuf,
    pub base: u64,
    pub exports: ExportTable,
}

static TITLE: OnceLock<Title> = OnceLock::new();

/// Makes `binder` the process's title. A process runs one title; a second call is refused.
pub fn install(binder: Binder) -> Result<&'static Title, String> {
    let mut fresh = Some(Title { binder, exe: OnceLock::new(), lock: LoaderLock, started: Mutex::default() });
    let title = TITLE.get_or_init(|| fresh.take().expect("taken once"));
    if fresh.is_some() { Err("a title is already installed".into()) } else { Ok(title) }
}

pub fn get() -> Option<&'static Title> {
    TITLE.get()
}

impl Title {
    pub fn set_exe(&self, exe: Exe) {
        let _ = self.exe.set(exe);
    }

    pub fn exe(&self) -> Option<&Exe> {
        self.exe.get()
    }

    /// Loads a DLL the title ships, as `LoadLibrary` does: mapped and bound if nothing loaded it
    /// yet, then every image not started yet gets its TLS (on threads already running too) and its
    /// start-up calls, each after the DLLs it imports from. A DLL that refused to start stays
    /// refused.
    pub fn load_dll(&self, module: &str) -> Result<u64, String> {
        let _held = self.lock.enter();
        let loaded = self.binder.title().ensure(&self.binder, module);
        self.start_pending();
        let base = loaded?;
        match self.refused(base) {
            Some(why) => Err(why),
            None => Ok(base),
        }
    }

    /// Starts the title's executable, as Windows starts a process: first every DLL loaded while its
    /// imports were bound, each after the DLLs it imports from, then the executable's own TLS and
    /// TLS callbacks. Its entry point is the caller's to run. Fails, as the process start would,
    /// when a DLL the executable imports failed to load or start.
    pub fn start_exe(&self, exe: Image) -> Result<(), String> {
        let _held = self.lock.enter();
        self.start_pending();
        let dlls = self.binder.title();
        if let Some((module, why)) = exe.imports.iter().find_map(|m| dlls.failed(m).map(|why| (m, why))) {
            return Err(format!("{}: {module} failed to load or start: {why}", exe.name));
        }
        assign_tls(std::slice::from_ref(&exe)).map_err(|e| format!("{}: {e}", exe.name))?;
        self.state().insert(exe.base, Ok(()));
        attach(std::slice::from_ref(&exe))?;
        running(&exe);
        Ok(())
    }

    /// Runs `f` under the loader lock, then starts any image it loaded (a forwarder can load a DLL).
    pub fn locked<T>(&self, f: impl FnOnce() -> T) -> T {
        let _held = self.lock.enter();
        let out = f();
        self.start_pending();
        out
    }

    /// Starts every loaded image that hasn't started yet, each after the DLLs it imports from. An
    /// image that imports from a DLL that failed or refused is refused too, as Windows fails its
    /// load. A refused DLL gives out nothing more: no handle, no exports to later bindings.
    /// Called under the loader lock.
    fn start_pending(&self) {
        let dlls = self.binder.title();
        let pending: Vec<_> = {
            let mut started = self.state();
            let pending: Vec<_> = dlls.images().into_iter().filter(|i| !started.contains_key(&i.base)).collect();
            for i in &pending {
                started.insert(i.base, Ok(()));
            }
            pending
        };
        let refuse = |image: &crate::start::Image, why: String| {
            dlls.refuse(&image.name, &why);
            self.state().insert(image.base, Err(why));
        };
        if let Err(e) = assign_tls(&pending) {
            for image in &pending {
                refuse(image, e.to_string());
            }
            return;
        }
        for image in &pending {
            if let Some(dependency) = image.imports.iter().find(|m| dlls.failed(m).is_some()) {
                refuse(image, format!("{}: {dependency} failed to load or start", image.name));
            } else if let Err(e) = attach(std::slice::from_ref(image)) {
                refuse(image, e);
            } else {
                running(image);
            }
        }
    }

    /// Why the image at `base` refused to start, if it did.
    pub fn refused(&self, base: u64) -> Option<String> {
        self.state().get(&base).and_then(|r| r.clone().err())
    }

    fn state(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Result<(), String>>> {
        self.started.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_loader_lock_is_reentrant_and_exclusive() {
        let lock = std::sync::Arc::new(LoaderLock);
        let outer = lock.enter();
        let inner = lock.enter();
        let other = std::sync::Arc::clone(&lock);
        let (started, start) = std::sync::mpsc::channel();
        let (tx, rx) = std::sync::mpsc::channel();
        let t = xsemu_telemetry::thread::spawn("test-loader-lock", xsemu_telemetry::thread::Role::Other, move || {
            started.send(()).unwrap();
            let _h = other.enter();
            tx.send(()).unwrap();
        })
        .unwrap();
        assert!(
            start.recv_timeout(std::time::Duration::from_millis(100)).is_err(),
            "a new thread's start calls wait for the lock, as they would for a DllMain running under it"
        );
        drop(inner);
        assert!(rx.recv_timeout(std::time::Duration::from_millis(100)).is_err(), "still held once");
        drop(outer);
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        t.join().unwrap();
    }
}
