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
//! Core implements them or they trap. The game runtime is the PC's or the Core's by the setting
//! `kernel.gameruntime` ([`GameRuntime`]). [`Binder`] applies the order and counts where imports went.

mod binder;
pub mod cpus;
mod dlls;
pub mod errors;
mod exports;
#[cfg(windows)]
pub mod files;
pub mod gameruntime;
#[cfg(windows)]
mod gamesave;
#[cfg(windows)]
pub mod host;
#[cfg(windows)]
pub mod libloader;
mod modules;
#[cfg(windows)]
mod physical;
#[cfg(windows)]
mod registry;
pub mod sandbox;
pub mod saves;
#[cfg_attr(not(windows), allow(dead_code))]
mod spans;
#[cfg(windows)]
pub mod start;
#[cfg(windows)]
pub mod sysinfo;
#[cfg(windows)]
pub mod threads;
#[cfg(windows)]
pub mod title;
pub mod tls_loads;
#[cfg(windows)]
pub mod trap;
pub mod unimplemented;
pub mod windowing;
pub mod withheld;
pub mod xalloc;
#[cfg(windows)]
pub mod xmem;
#[cfg(windows)]
mod xuser;

pub use binder::{Binder, HostLookup, MakeTrap, Route, Tally};
pub use dlls::{Found, TitleDlls};
pub use exports::{Export, Exports, family};
pub use modules::{GameRuntime, Source, file_name, game_runtime, is_bare_name, set_game_runtime, shipped_dlls, source};
#[cfg(windows)]
pub use physical::{set_commit_at_map, set_commit_on_use};

use xsemu_settings::{Apply, Def, Kind};

pub const SETTINGS: &[Def] = &[
    Def {
        id: "kernel.gameruntime",
        group: "System",
        label: "Game runtime",
        help: "host: the PC's installed game runtime (Gaming Services) answers the title, with the Core in front where the console's differs. core: only the Core's own.",
        kind: Kind::Choice { options: GameRuntime::OPTIONS, default: 0 },
        apply: Apply::Restart,
    },
    Def {
        id: "kernel.traps",
        group: "System",
        label: "Unimplemented calls",
        help: "A diagnostic. stop: a call the Core doesn't implement stops the title with its name. log: the call is logged and counted, and returns its family's failure (E_NOTIMPL, FALSE with ERROR_CALL_NOT_IMPLEMENTED, ...), so one run lists the stops ahead.",
        kind: Kind::Choice { options: unimplemented::Mode::OPTIONS, default: 0 },
        apply: Apply::Restart,
    },
    Def {
        id: "memory.commit_on_use",
        group: "System",
        label: "Commit memory on use",
        help: "on: the title's physical pages are reserved, and each is committed (and counted) the first time anything uses it. off: each section of them is committed whole when the title allocates it, as a reference.",
        kind: Kind::Bool { default: true },
        apply: Apply::Restart,
    },
    Def {
        id: "memory.commit_at_map",
        group: "System",
        label: "Commit memory at map",
        help: "With memory on use: on: a page is committed when the title maps it, so its first touch through the mapping doesn't fault. off: at its first touch.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
];

/// Every function the Core takes over from the modules a title imports.
pub fn core_exports() -> Exports {
    #[cfg(windows)]
    let entries = [
        errors::exports(),
        files::exports(),
        gameruntime::exports(),
        libloader::exports(),
        registry::exports(),
        sysinfo::exports(),
        threads::exports(),
        windowing::exports(),
        xmem::exports(),
    ]
    .concat();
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
