//! The DLLs a title ships in its folder, which answer imports before the host does. Each is loaded
//! the first time an import needs it: laid out, its exports read, and only then its own imports
//! bound through the same binder, so DLLs that import from each other (or from themselves) find
//! each other's exports. Live, a DLL is mapped into this process; for `inspect` it is only laid out,
//! and its exports are given at its preferred base.
//!
//! Not yet: running a DLL's TLS callbacks and `DllMain` before the title starts.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use xsemu_loader::{Export, ExportTable, Pe};

use crate::{Binder, Name, Source, file_name, shipped_dlls, source};

/// What a shipped DLL answers for one of its functions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Found {
    Address(u64),
    /// Another module's function: (module file name, function name or `#ordinal`).
    Forward(String, String),
    /// The DLL doesn't export it, or the DLL couldn't be loaded.
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    LaidOut,
    #[cfg(windows)]
    Mapped,
}

struct Module {
    base: u64,
    exports: ExportTable,
}

pub struct TitleDlls {
    files: HashMap<String, PathBuf>,
    how: How,
    modules: Mutex<HashMap<String, Result<Module, String>>>,
    #[cfg(windows)]
    mapped: Mutex<Vec<(String, xsemu_loader::map::Mapped)>>,
    /// DLLs whose mapping failed after their exports were given out, kept so those addresses stay
    /// valid memory.
    #[cfg(windows)]
    held: Mutex<Vec<xsemu_loader::map::Held>>,
}

impl TitleDlls {
    fn new(files: HashMap<String, PathBuf>, how: How) -> TitleDlls {
        TitleDlls {
            files,
            how,
            modules: Mutex::default(),
            #[cfg(windows)]
            mapped: Mutex::default(),
            #[cfg(windows)]
            held: Mutex::default(),
        }
    }

    /// No DLLs: every import goes to the Core, the host or a trap.
    pub fn none() -> TitleDlls {
        TitleDlls::new(HashMap::new(), How::LaidOut)
    }

    /// The DLLs in `folder`, laid out in buffers when first needed, never run.
    pub fn laid_out(folder: &Path) -> std::io::Result<TitleDlls> {
        Ok(TitleDlls::new(shipped_dlls(folder)?, How::LaidOut))
    }

    /// The DLLs in `folder`, mapped into this process when first needed.
    #[cfg(windows)]
    pub fn mapped(folder: &Path) -> std::io::Result<TitleDlls> {
        Ok(TitleDlls::new(shipped_dlls(folder)?, How::Mapped))
    }

    pub fn ships(&self, module: &str) -> bool {
        self.files.contains_key(&file_name(module))
    }

    /// `name` in the shipped DLL `module`, loading the DLL first if no import needed it yet.
    pub fn find(&self, binder: &Binder, module: &str, name: Name<'_>) -> Found {
        let file = file_name(module);
        if self.ensure(binder, &file).is_err() {
            return Found::Missing;
        }
        let modules = self.lock();
        let Some(Ok(m)) = modules.get(&file) else { return Found::Missing };
        let export = match name {
            Name::Name(n) => m.exports.by_name(n),
            Name::Ordinal(o) => m.exports.by_ordinal(o),
        };
        match export {
            Some(Export::Rva(rva)) => Found::Address(m.base + u64::from(*rva)),
            Some(Export::Forward(to)) => match to.rsplit_once('.') {
                Some((module, function)) => Found::Forward(file_name(module), function.to_owned()),
                None => Found::Missing,
            },
            None => Found::Missing,
        }
    }

    /// The DLLs mapped so far, in the order their start-up runs: each after the DLLs it imports
    /// from, since a DLL finishes mapping only after its imports are bound.
    #[cfg(windows)]
    pub fn images(&self) -> Vec<crate::start::Image> {
        let mapped = self.mapped.lock().unwrap_or_else(|e| e.into_inner());
        mapped.iter().map(|(name, m)| crate::start::Image::of(name.clone(), &m.loaded, true)).collect()
    }

    /// The mapped DLL holding `at`, as its file name and the offset in it.
    pub fn place(&self, at: u64) -> Option<String> {
        #[cfg(windows)]
        {
            let mapped = self.mapped.lock().unwrap_or_else(|e| e.into_inner());
            mapped.iter().find_map(|(name, m)| {
                let (base, len) = (m.region().base(), m.region().len() as u64);
                (base..base + len).contains(&at).then(|| format!("{name}+{:#x}", at - base))
            })
        }
        #[cfg(not(windows))]
        {
            let _ = at;
            None
        }
    }

    /// The host modules that loading `module` binds to: its own imports, and those of the shipped
    /// DLLs it brings in that aren't loaded yet, read from their files. Delay imports bind when
    /// first called, so they aren't here.
    pub fn host_imports(&self, module: &str) -> Vec<String> {
        let (mut seen, mut out) = (HashSet::new(), BTreeSet::new());
        let mut todo = vec![file_name(module)];
        while let Some(file) = todo.pop() {
            if !seen.insert(file.clone()) || self.lock().contains_key(&file) {
                continue;
            }
            let Some(bytes) = self.files.get(&file).and_then(|path| std::fs::read(path).ok()) else { continue };
            let Ok(pe) = Pe::parse(&bytes) else { continue };
            let mut image = vec![0; pe.size_of_image as usize];
            let imports = pe.map_into(&bytes, &mut image).ok().and_then(|()| xsemu_loader::read_imports(&pe, &image).ok());
            for import in imports.unwrap_or_default().into_iter().filter(|i| !i.delay) {
                let module = file_name(&import.module);
                if self.files.contains_key(&module) {
                    todo.push(module);
                } else if source(&module, false) == Source::Host {
                    out.insert(module);
                }
            }
        }
        out.into_iter().collect()
    }

    /// Loads the shipped DLL `module` if no import or call loaded it yet; returns its base.
    pub fn ensure(&self, binder: &Binder, module: &str) -> Result<u64, String> {
        let file = file_name(module);
        let Some(path) = self.files.get(&file) else { return Err(format!("{file} isn't shipped with the title")) };
        if !self.lock().contains_key(&file) {
            self.load(binder, &file, path);
        }
        match self.lock().get(&file) {
            Some(Ok(m)) => Ok(m.base),
            Some(Err(e)) => Err(e.clone()),
            None => Err(format!("{file} wasn't loaded")),
        }
    }

    /// The base of the shipped DLL `module`, if it's loaded.
    pub fn base(&self, module: &str) -> Option<u64> {
        self.lock().get(&file_name(module)).and_then(|m| m.as_ref().ok()).map(|m| m.base)
    }

    /// The file name and path of the loaded shipped DLL at `base`.
    pub fn at(&self, base: u64) -> Option<(String, PathBuf)> {
        let modules = self.lock();
        let (file, _) = modules.iter().find(|(_, m)| m.as_ref().is_ok_and(|m| m.base == base))?;
        Some((file.clone(), self.files.get(file)?.clone()))
    }

    /// Every DLL loaded so far, by file name: its base, or why it couldn't be loaded.
    pub fn loaded(&self) -> Vec<(String, Result<u64, String>)> {
        let mut out: Vec<_> = self.lock().iter().map(|(f, m)| (f.clone(), m.as_ref().map(|m| m.base).map_err(Clone::clone))).collect();
        out.sort();
        out
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Result<Module, String>>> {
        self.modules.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn load(&self, binder: &Binder, file: &str, path: &Path) {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => return self.settle(file, Err(e.to_string())),
        };
        let pe = match Pe::parse(&bytes) {
            Ok(pe) => pe,
            Err(e) => return self.settle(file, Err(e.to_string())),
        };
        match self.how {
            How::LaidOut => {
                let mut image = vec![0; pe.size_of_image as usize];
                let laid = xsemu_loader::lay_out(&pe, &bytes, &mut image, pe.image_base);
                self.settle(file, laid.map(|l| Module { base: l.base, exports: l.exports }).map_err(|e| e.to_string()));
            }
            #[cfg(windows)]
            How::Mapped => self.map(binder, file, &pe, &bytes),
        }
        let _ = binder;
    }

    #[cfg(windows)]
    fn map(&self, binder: &Binder, file: &str, pe: &Pe, bytes: &[u8]) {
        use xsemu_loader::map;
        let staged = match map::reserve(pe).and_then(|r| map::stage(r, pe, bytes)) {
            Ok(s) => s,
            Err(e) => return self.settle(file, Err(e.to_string())),
        };
        self.settle(file, Ok(Module { base: staged.base(), exports: staged.exports().clone() }));
        match staged.finish(pe, binder) {
            Ok(m) => self.mapped.lock().unwrap_or_else(|e| e.into_inner()).push((file.to_owned(), m)),
            Err(held) => {
                self.settle(file, Err(held.error.to_string()));
                self.held.lock().unwrap_or_else(|e| e.into_inner()).push(held);
            }
        }
    }

    /// Marks a loaded DLL as refused: it gives out no exports, handle or base from now on. Its
    /// memory stays mapped, since addresses it gave out before may still be held.
    pub fn refuse(&self, module: &str, why: &str) {
        self.settle(&file_name(module), Err(why.to_owned()));
    }

    /// Why the shipped DLL `module` failed to load or was refused, if it was.
    pub fn failed(&self, module: &str) -> Option<String> {
        self.lock().get(&file_name(module)).and_then(|m| m.as_ref().err().cloned())
    }

    fn settle(&self, file: &str, module: Result<Module, String>) {
        self.lock().insert(file.to_owned(), module);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_without_dlls_ships_nothing() {
        let t = TitleDlls::none();
        assert!(!t.ships("msvcp140.dll"));
        assert!(t.loaded().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_shipped_dll_maps_and_binds_through_the_binder_even_when_it_imports_itself() {
        use crate::{Exports, Route, Source};
        let dir = std::env::temp_dir().join(format!("xsemu-dlls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("kernel.dll"), xsemu_loader::testpe::Builder::sample().build()).unwrap();
        let b = Binder::new(Exports::default(), TitleDlls::mapped(&dir).unwrap(), crate::host::lookup, Box::new(|_| 0xdead));
        let route = b.route("kernel.dll", Name::Name("Entry"));
        std::fs::remove_dir_all(&dir).unwrap();
        let [(file, Ok(base))] = &b.title().loaded()[..] else { panic!("{:?}", b.title().loaded()) };
        assert_eq!((file.as_str(), route), ("kernel.dll", Route::Title(base + 0x1000)));
        // SAFETY: the sample's entry is mapped and readable.
        assert_eq!(unsafe { *((base + 0x1000) as *const u8) }, 0x89, "the sample's code is there");
        let t = b.tally();
        assert_eq!(t.get(Route::Missing(Source::Title)), 2, "the sample's own imports of kernel.dll looked in itself: {t}");
        assert_eq!(t.get(Route::Missing(Source::Host)), 1, "gfx.dll isn't on the host: {t}");
    }

    #[cfg(windows)]
    #[test]
    fn a_dll_the_image_itself_breaks_fails_before_its_exports_are_given_out() {
        use crate::{Exports, Route, Source};
        let dir = std::env::temp_dir().join(format!("xsemu-dlls-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut file = xsemu_loader::testpe::Builder::sample().build();
        let exception_dir = 0x98 + 112 + 3 * 8;
        file[exception_dir..exception_dir + 8].copy_from_slice(&[0xf0, 0x4f, 0, 0, 0, 1, 0, 0]);
        std::fs::write(dir.join("kernel.dll"), file).unwrap();
        let b = Binder::new(Exports::default(), TitleDlls::mapped(&dir).unwrap(), crate::host::lookup, Box::new(|_| 0xdead));
        let route = b.route("kernel.dll", Name::Name("Entry"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(route, Route::Missing(Source::Title));
        let loaded = b.title().loaded();
        assert!(loaded[0].1.as_ref().is_err_and(|e| e.contains("exception directory")), "{loaded:?}");
        assert_eq!(b.tally().get(Route::Missing(Source::Title)), 0, "its own imports were never bound");
    }
}
