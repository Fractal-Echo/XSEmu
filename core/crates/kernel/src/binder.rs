//! The kernel's side of binding: every import of a title goes to the Core's own function, the host's,
//! or a named trap, in the order the crate docs give, and the binder counts where each one went.

use std::collections::HashSet;
use std::fmt;
use std::sync::Mutex;

use xsemu_loader::{Binding, Import, Resolver, Symbol};

use crate::{Exports, Name, Source, file_name, is_bare_name, source};

/// Finds a function on the host: `host::lookup` on Windows.
pub type HostLookup = fn(&str, Name<'_>) -> Option<u64>;
/// Makes a trap named `module!function` and returns its address.
pub type MakeTrap = Box<dyn FnMut(String) -> u64 + Send>;

/// Where one import goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Core(u64),
    Host(u64),
    /// Nothing answers it: a console function the Core doesn't implement yet, a function of a module
    /// the title ships (those aren't mapped yet), or one the host's Windows lacks.
    Missing(Source),
}

impl Route {
    fn slot(self) -> usize {
        match self {
            Route::Core(_) => 0,
            Route::Host(_) => 1,
            Route::Missing(Source::Console) => 2,
            Route::Missing(Source::Title) => 3,
            Route::Missing(Source::Host) => 4,
        }
    }
}

const LABELS: [&str; 5] = ["the Core's", "host Windows", "console", "shipped with the title (not mapped yet)", "missing on the host"];
const BOUND: usize = 2;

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
    shipped: HashSet<String>,
    host: HostLookup,
    trap: Mutex<MakeTrap>,
    tally: Mutex<Tally>,
}

impl Binder {
    /// `shipped` holds the lower-case file names of the DLLs in the title's folder.
    pub fn new(exports: Exports, shipped: HashSet<String>, host: HostLookup, trap: MakeTrap) -> Binder {
        Binder { exports, shipped, host, trap: Mutex::new(trap), tally: Mutex::default() }
    }

    /// A binder for a title that will run: host functions are the host's, traps are live
    /// ([`crate::trap`]).
    #[cfg(windows)]
    pub fn live(exports: Exports, shipped: HashSet<String>) -> Binder {
        let mut traps = crate::trap::Traps::default();
        let make = move |name: String| match traps.add(name) {
            Ok(address) => address,
            Err(e) => panic!("making an import trap: {e}"),
        };
        Binder::new(exports, shipped, crate::host::lookup, Box::new(make))
    }

    pub fn route(&self, module: &str, name: Name<'_>) -> Route {
        if let Some(address) = self.exports.find(module, name) {
            return Route::Core(address);
        }
        match source(module, self.shipped.contains(&file_name(module))) {
            Source::Host if is_bare_name(module) => (self.host)(module, name).map_or(Route::Missing(Source::Host), Route::Host),
            Source::Host => Route::Missing(Source::Host),
            other => Route::Missing(other),
        }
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
            Route::Core(a) | Route::Host(a) => Binding::Bound(a),
            Route::Missing(_) => {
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
            _ => None,
        }
    }

    fn import(module: &str, symbol: Symbol) -> Import {
        Import { module: module.to_owned(), symbol, iat_rva: 0, delay: false }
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
        let b = Binder::new(exports, HashSet::from(["msvcp140.dll".to_owned()]), host, trap);
        let cases = [
            (import("xmem.dll", Symbol::Name("XMemAlloc".into())), Binding::Bound(0x10)),
            (import("api-ms-win-core-synch-l1-2-0.dll", Symbol::Name("Sleep".into())), Binding::Bound(0x20)),
            (import("ws2_32.dll", Symbol::Ordinal(3)), Binding::Bound(0x2000)),
            (import("xmem.dll", Symbol::Name("XMemFree".into())), Binding::Trap(0xdead_0001)),
            (import("msvcp140.dll", Symbol::Name("?_Xlength_error@std@@YAXPEBD@Z".into())), Binding::Trap(0xdead_0002)),
            (import("kernel32.dll", Symbol::Name("NotOnThisHost".into())), Binding::Trap(0xdead_0003)),
            (import("msvcp140", Symbol::Name("?_Xout_of_range@std@@YAXPEBD@Z".into())), Binding::Trap(0xdead_0004)),
            (import(r"c:\temp\ws2_32.dll", Symbol::Ordinal(3)), Binding::Trap(0xdead_0005)),
        ];
        for (i, (imp, want)) in cases.iter().enumerate() {
            assert_eq!(b.resolve(imp, i), *want, "{}!{}", imp.module, imp.symbol);
        }
        assert_eq!(
            *named.lock().unwrap(),
            [
                "xmem.dll!XMemFree",
                "msvcp140.dll!?_Xlength_error@std@@YAXPEBD@Z",
                "kernel32.dll!NotOnThisHost",
                "msvcp140!?_Xout_of_range@std@@YAXPEBD@Z",
                r"c:\temp\ws2_32.dll!#3",
            ],
            "the title's own copy wins over the host's, with or without .dll; a path never reaches the host; every trap names its import"
        );
        let t = b.tally();
        assert_eq!(t.get(Route::Core(0)), 2);
        assert_eq!(t.get(Route::Missing(Source::Title)), 2);
        assert_eq!(
            t.to_string(),
            "bound: 2 the Core's, 1 host Windows; trapped: 1 console, 2 shipped with the title (not mapped yet), 2 missing on the host"
        );
        assert_eq!(Tally::default().to_string(), "bound: none; trapped: none");
    }
}
