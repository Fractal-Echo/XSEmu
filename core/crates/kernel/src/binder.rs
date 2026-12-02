//! The kernel's side of binding: every import of a title goes to the Core's own function, a DLL the
//! title ships, the host's, or a named trap, in the order the crate docs give, and the binder
//! counts where each one went.

use std::fmt;
use std::sync::Mutex;

use xsemu_loader::{Binding, Import, Resolver, Symbol};

use crate::dlls::{Found, TitleDlls};
use crate::{Exports, Name, Source, is_bare_name, source};

/// How many forwarders one import may follow before it counts as missing.
const MAX_FORWARDS: u32 = 8;

/// Finds a function on the host: `host::lookup` on Windows.
pub type HostLookup = fn(&str, Name<'_>) -> Option<u64>;
/// Makes a trap named `module!function` and returns its address.
pub type MakeTrap = Box<dyn FnMut(String) -> u64 + Send>;

/// Where one import goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Core(u64),
    Title(u64),
    Host(u64),
    /// Nothing answers it: a console function the Core doesn't implement yet, a function a DLL the
    /// title ships doesn't export (or a DLL that couldn't be loaded), or one the host lacks.
    Missing(Source),
    /// A host function the title never reaches ([`crate::withheld`]): it would start a process,
    /// write the registry, or reach the PC's files by path.
    Withheld,
}

impl Route {
    fn slot(self) -> usize {
        match self {
            Route::Core(_) => 0,
            Route::Title(_) => 1,
            Route::Host(_) => 2,
            Route::Missing(Source::Console) => 3,
            Route::Missing(Source::Title) => 4,
            Route::Missing(Source::Host) => 5,
            Route::Withheld => 6,
        }
    }
}

const LABELS: [&str; 7] = [
    "the Core's",
    "the title's DLLs",
    "host Windows",
    "console",
    "missing in the title's DLLs",
    "missing on the host",
    "withheld from the host",
];
const BOUND: usize = 3;

/// Imports by where they went, for `inspect` and the boot log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally([usize; LABELS.len()]);

impl Tally {
    pub fn get(&self, route: Route) -> usize {
        self.0[route.slot()]
    }
}

impl fmt::Display for Tally {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let list = |range: std::ops::Range<usize>| {
            let parts: Vec<String> = range.filter(|&i| self.0[i] > 0).map(|i| format!("{} {}", self.0[i], LABELS[i])).collect();
            if parts.is_empty() { "none".to_owned() } else { parts.join(", ") }
        };
        write!(f, "bound: {}; trapped: {}", list(0..BOUND), list(BOUND..LABELS.len()))
    }
}

pub struct Binder {
    exports: Exports,
    title: TitleDlls,
    host: HostLookup,
    trap: Mutex<MakeTrap>,
    tally: Mutex<Tally>,
}

impl Binder {
    pub fn new(exports: Exports, title: TitleDlls, host: HostLookup, trap: MakeTrap) -> Binder {
        Binder { exports, title, host, trap: Mutex::new(trap), tally: Mutex::default() }
    }

    /// A binder for a title that will run: host functions are the host's, traps are live
    /// ([`crate::trap`]).
    #[cfg(windows)]
    pub fn live(exports: Exports, title: TitleDlls) -> Binder {
        let mut traps = crate::trap::Traps::default();
        let make = move |name: String| match traps.add(name) {
            Ok(address) => address,
            Err(e) => panic!("making an import trap: {e}"),
        };
        Binder::new(exports, title, crate::host::lookup, Box::new(make))
    }

    pub fn route(&self, module: &str, name: Name<'_>) -> Route {
        self.route_within(module, name, MAX_FORWARDS)
    }

    fn route_within(&self, module: &str, name: Name<'_>, forwards: u32) -> Route {
        if let Some(address) = self.exports.find(module, name) {
            return Route::Core(address);
        }
        match source(module, self.title.ships(module)) {
            Source::Title => match self.title.find(self, module, name) {
                Found::Address(a) => Route::Title(a),
                Found::Forward(to, function) if forwards > 0 => {
                    let ordinal = function.strip_prefix('#').and_then(|n| n.parse().ok());
                    let name = ordinal.map_or(Name::Name(&function), Name::Ordinal);
                    self.route_within(&to, name, forwards - 1)
                }
                Found::Forward(..) | Found::Missing => Route::Missing(Source::Title),
            },
            Source::Host if matches!(name, Name::Name(n) if crate::withheld::withheld(n)) => Route::Withheld,
            Source::Host if is_bare_name(module) => (self.host)(module, name).map_or(Route::Missing(Source::Host), Route::Host),
            other => Route::Missing(other),
        }
    }

    pub fn title(&self) -> &TitleDlls {
        &self.title
    }

    pub fn tally(&self) -> Tally {
        *self.tally.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Resolver for Binder {
    fn resolve(&self, import: &Import, _: usize) -> Binding {
        let name = match &import.symbol {
            Symbol::Name(n) => Name::Name(n),
            Symbol::Ordinal(o) => Name::Ordinal(*o),
        };
        let route = self.route(&import.module, name);
        self.tally.lock().unwrap_or_else(|e| e.into_inner()).0[route.slot()] += 1;
        match route {
            Route::Core(a) | Route::Title(a) | Route::Host(a) => Binding::Bound(a),
            Route::Missing(_) | Route::Withheld => {
                let mut trap = self.trap.lock().unwrap_or_else(|e| e.into_inner());
                Binding::Trap(trap(format!("{}!{}", import.module, import.symbol)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::Export;

    fn host(module: &str, name: Name<'_>) -> Option<u64> {
        match (module, name) {
            ("api-ms-win-core-synch-l1-2-0.dll", Name::Name("Sleep")) => Some(0x1000),
            (m, Name::Ordinal(3)) if m.ends_with("ws2_32.dll") => Some(0x2000),
            (m, _) if m.starts_with("msvcp140") => Some(0x3000),
            ("kernel.dll", Name::Name("Implemented")) => Some(0x4000),
            _ => None,
        }
    }

    fn import(module: &str, symbol: Symbol) -> Import {
        Import { module: module.to_owned(), symbol, iat_rva: 0, delay: false }
    }

    /// A title folder holding the loader's sample image as `msvcp140.dll` and `sample.dll`, and a
    /// `broken.dll` that isn't an image.
    fn folder() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("xsemu-binder-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sample = xsemu_loader::testpe::Builder::sample().build();
        std::fs::write(dir.join("msvcp140.dll"), &sample).unwrap();
        std::fs::write(dir.join("Sample.dll"), &sample).unwrap();
        std::fs::write(dir.join("broken.dll"), b"MZ").unwrap();
        dir
    }

    #[test]
    fn imports_go_to_the_core_then_the_title_then_the_host_then_a_named_trap() {
        let named = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&named);
        let trap: MakeTrap = Box::new(move |n| {
            let mut log = log.lock().unwrap();
            log.push(n);
            0xdead_0000 + log.len() as u64
        });
        let exports = Exports::new(&[
            Export { family: "xmem", name: "XMemAlloc", address: 0x10 },
            Export { family: "api-ms-win-core-synch", name: "Sleep", address: 0x20 },
        ]);
        let dir = folder();
        let b = Binder::new(exports, TitleDlls::laid_out(&dir).unwrap(), host, trap);
        let entry = xsemu_loader::testpe::BASE + 0x1000;
        let cases = [
            (import("xmem.dll", Symbol::Name("XMemAlloc".into())), Binding::Bound(0x10)),
            (import("api-ms-win-core-synch-l1-2-0.dll", Symbol::Name("Sleep".into())), Binding::Bound(0x20)),
            (import("ws2_32.dll", Symbol::Ordinal(3)), Binding::Bound(0x2000)),
            (import("sample.dll", Symbol::Name("Entry".into())), Binding::Bound(entry)),
            (import("sample", Symbol::Ordinal(5)), Binding::Bound(entry)),
            (import("sample.dll", Symbol::Name("Forwarded".into())), Binding::Bound(0x4000)),
            (import("msvcp140", Symbol::Name("Entry".into())), Binding::Bound(entry)),
            (import("xmem.dll", Symbol::Name("XMemFree".into())), Binding::Trap(0xdead_0001)),
            (import("msvcp140.dll", Symbol::Name("?_Xlength_error@std@@YAXPEBD@Z".into())), Binding::Trap(0xdead_0002)),
            (import("kernel32.dll", Symbol::Name("NotOnThisHost".into())), Binding::Trap(0xdead_0003)),
            (import("broken.dll", Symbol::Name("Anything".into())), Binding::Trap(0xdead_0004)),
            (import(r"c:\temp\ws2_32.dll", Symbol::Ordinal(3)), Binding::Trap(0xdead_0005)),
        ];
        for (i, (imp, want)) in cases.iter().enumerate() {
            assert_eq!(b.resolve(imp, i), *want, "{}!{}", imp.module, imp.symbol);
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            *named.lock().unwrap(),
            [
                "xmem.dll!XMemFree",
                "msvcp140.dll!?_Xlength_error@std@@YAXPEBD@Z",
                "kernel32.dll!NotOnThisHost",
                "broken.dll!Anything",
                r"c:\temp\ws2_32.dll!#3",
            ],
            "the title's own copy wins over the host's, with or without .dll; a path never reaches the host; every trap names its import"
        );
        let loaded = b.title().loaded();
        assert_eq!(loaded.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>(), ["broken.dll", "msvcp140.dll", "sample.dll"]);
        assert!(loaded[0].1.as_ref().is_err_and(|e| e.contains("truncated")), "{:?}", loaded[0]);
        assert_eq!(loaded[2].1, Ok(xsemu_loader::testpe::BASE));
        let t = b.tally();
        assert_eq!((t.get(Route::Core(0)), t.get(Route::Title(0))), (2, 3));
        assert_eq!(
            t.to_string(),
            "bound: 2 the Core's, 3 the title's DLLs, 2 host Windows; trapped: 1 console, 2 missing in the title's DLLs, 2 missing on the host"
        );
        assert_eq!(Tally::default().to_string(), "bound: none; trapped: none");
    }

    #[test]
    fn a_forwarder_to_a_function_nobody_exports_traps() {
        let dir = std::env::temp_dir().join(format!("xsemu-binder-loop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("kernel.dll"), xsemu_loader::testpe::Builder::sample().build()).unwrap();
        let b = Binder::new(Exports::default(), TitleDlls::laid_out(&dir).unwrap(), host, Box::new(|_| 0xdead));
        let route = b.route("kernel.dll", Name::Name("Forwarded"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(route, Route::Missing(Source::Title), "kernel.Forwarded forwards to kernel.Implemented, which it doesn't export");
    }

    #[test]
    fn host_functions_that_start_processes_write_the_registry_or_take_paths_are_withheld() {
        let b = Binder::new(Exports::new(&[]), TitleDlls::none(), |_, _| Some(0x1000), Box::new(|_| 0));
        for name in ["CreateProcessW", "RegSetValueExW", "ShellExecuteExW", "MoveFileWithProgressW", "_wsystem"] {
            assert_eq!(b.route("kernel32.dll", Name::Name(name)), Route::Withheld, "{name}");
        }
        assert_eq!(b.route("advapi32.dll", Name::Name("RegOpenKeyW")), Route::Host(0x1000), "reads stay the host's");
        let owned = Exports::new(&[Export { family: "kernel32", name: "CreateFileW", address: 0x2000 }]);
        let b = Binder::new(owned, TitleDlls::none(), |_, _| Some(0x1000), Box::new(|_| 0));
        assert_eq!(b.route("kernel32.dll", Name::Name("CreateFileW")), Route::Core(0x2000), "the Core's own come first");
    }
}
