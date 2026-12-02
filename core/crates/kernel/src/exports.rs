//! The Core's export table: the functions the Core implements, keyed by module family and name.
//! A family is a module name without `.dll` and, for API sets, without the version
//! (`api-ms-win-core-memory-l1-1-0.dll` is `api-ms-win-core-memory`), so one entry serves every
//! version of a contract. Ordinals are names of the form `#N`.

use std::collections::HashMap;

use crate::Name;

#[derive(Clone, Copy, Debug)]
pub struct Export {
    pub family: &'static str,
    pub name: &'static str,
    pub address: u64,
}

#[derive(Debug, Default)]
pub struct Exports {
    map: HashMap<(String, String), u64>,
}

/// A module's family: lower case, no `.dll`, and no `-lN-N-N` contract version.
pub fn family(module: &str) -> String {
    let m = module.to_ascii_lowercase();
    let m = m.strip_suffix(".dll").unwrap_or(&m);
    let parts: Vec<&str> = m.split('-').collect();
    let versioned = parts.len() > 3
        && parts[parts.len() - 3].strip_prefix('l').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        && parts[parts.len() - 2..].iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    if versioned { parts[..parts.len() - 3].join("-") } else { m.to_owned() }
}

fn key(name: Name<'_>) -> String {
    match name {
        Name::Name(n) => n.to_owned(),
        Name::Ordinal(o) => format!("#{o}"),
    }
}

impl Exports {
    pub fn new(entries: &[Export]) -> Exports {
        let map = entries.iter().map(|e| ((family(e.family), e.name.to_owned()), e.address)).collect();
        Exports { map }
    }

    /// Adds `entries`, which answer for their names from now on.
    pub fn extend(&mut self, entries: &[Export]) {
        self.map.extend(entries.iter().map(|e| ((family(e.family), e.name.to_owned()), e.address)));
    }

    pub fn find(&self, module: &str, name: Name<'_>) -> Option<u64> {
        self.map.get(&(family(module), key(name))).copied()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_set_versions_share_one_family() {
        assert_eq!(family("api-ms-win-core-memory-l1-1-0.dll"), "api-ms-win-core-memory");
        assert_eq!(family("API-MS-WIN-CORE-SYNCH-L1-2-1.DLL"), "api-ms-win-core-synch");
        assert_eq!(family("ext-ms-win-rtcore-ntuser-window-ansi-l1-1-0.dll"), "ext-ms-win-rtcore-ntuser-window-ansi");
        assert_eq!(family("libhttpclient.gdk.dll"), "libhttpclient.gdk");
        assert_eq!(family("xmem.dll"), "xmem");
        assert_eq!(family("ws2_32"), "ws2_32");
    }

    #[test]
    fn exports_are_found_by_family_name_and_ordinal() {
        let e = Exports::new(&[
            Export { family: "api-ms-win-core-memory-l1-1-0", name: "VirtualAlloc", address: 0x10 },
            Export { family: "xmem", name: "XMemAlloc", address: 0x20 },
            Export { family: "gameinput", name: "#1", address: 0x30 },
        ]);
        assert_eq!(e.find("api-ms-win-core-memory-l1-1-2.dll", Name::Name("VirtualAlloc")), Some(0x10));
        assert_eq!(e.find("XMEM.DLL", Name::Name("XMemAlloc")), Some(0x20));
        assert_eq!(e.find("xmem.dll", Name::Name("xmemalloc")), None, "function names keep their case");
        assert_eq!(e.find("gameinput.dll", Name::Ordinal(1)), Some(0x30));
        assert_eq!(e.len(), 3);
    }
}
