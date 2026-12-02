//! The console OS surface: title threads (named, mapped onto host CPU sets), synchronisation, time,
//! the XMem front end, system services and the export tables the loader binds against.
//!
//! Phase 3 starts with binding (docs/core/ARCHITECTURE.md, section 3). Every import a title makes
//! is answered, in this order, by:
//! 1. the Core's own implementation ([`Exports`]), which can take over single functions of any
//!    module, a Windows one included;
//! 2. a DLL the title ships in its own folder ([`TitleDlls`]), loaded when an import first needs
//!    it, its own imports bound through the same binder;
//! 3. the host's Windows ([`Source::Host`], `host.rs`): the API sets, the UCRT and the Windows DLLs;
//! 4. a named trap (`trap.rs`): calling it stops the title with the import's name, so a missing
//!    function is never a silent zero.
//!
//! Console system modules (xmem, d3d12_xs, the audio processors, ...) are [`Source::Console`]: the
//! Core implements them or they trap. [`Binder`] applies the order and counts where imports went.

mod binder;
pub mod cpus;
mod dlls;
pub mod errors;
mod exports;
#[cfg(windows)]
pub mod files;
#[cfg(windows)]
pub mod host;
#[cfg(windows)]
pub mod libloader;
mod modules;
#[cfg(windows)]
mod physical;
pub mod sandbox;
#[cfg(windows)]
pub mod start;
#[cfg(windows)]
pub mod sysinfo;
#[cfg(windows)]
pub mod threads;
#[cfg(windows)]
pub mod title;
#[cfg(windows)]
pub mod trap;
pub mod withheld;
pub mod xalloc;
#[cfg(windows)]
pub mod xmem;

pub use binder::{Binder, HostLookup, MakeTrap, Route, Tally};
pub use dlls::{Found, TitleDlls};
pub use exports::{Export, Exports, family};
pub use modules::{Source, file_name, is_bare_name, shipped_dlls, source};

/// Every function the Core takes over from the modules a title imports.
pub fn core_exports() -> Exports {
    #[cfg(windows)]
    let entries =
        [errors::exports(), files::exports(), libloader::exports(), sysinfo::exports(), threads::exports(), xmem::exports()].concat();
    #[cfg(not(windows))]
    let entries: Vec<Export> = Vec::new();
    Exports::new(&entries)
}

/// An imported function, by name or by ordinal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Name<'a> {
    Name(&'a str),
    Ordinal(u16),
}
