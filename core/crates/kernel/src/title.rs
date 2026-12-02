//! The running title, process-wide: the binder its images bind through, and its executable. The
//! Core's own implementations of Windows functions (the loader functions first) answer from here,
//! since a title calls them as plain functions with no context of ours.

use std::path::PathBuf;
use std::sync::OnceLock;

use crate::Binder;
use crate::start::{assign_tls, attach};

pub struct Title {
    pub binder: Binder,
    exe: OnceLock<Exe>,
}

/// The title's executable, once mapped.
#[derive(Clone, Debug)]
pub struct Exe {
    pub path: PathBuf,
    pub base: u64,
}

static TITLE: OnceLock<Title> = OnceLock::new();

/// Makes `binder` the process's title. A process runs one title; a second call is refused.
pub fn install(binder: Binder) -> Result<&'static Title, String> {
    let mut fresh = Some(Title { binder, exe: OnceLock::new() });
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

    /// Loads a DLL the title ships, as `LoadLibrary` does: mapped and bound if no import loaded it
    /// yet, then every image that brought in gets its TLS (on threads already running too) and its
    /// start-up calls.
    pub fn load_dll(&self, module: &str) -> Result<u64, String> {
        let dlls = self.binder.title();
        let before = dlls.images().len();
        let base = dlls.ensure(&self.binder, module)?;
        let new = &dlls.images()[before..];
        assign_tls(new).map_err(|e| e.to_string())?;
        attach(new)?;
        Ok(base)
    }
}
