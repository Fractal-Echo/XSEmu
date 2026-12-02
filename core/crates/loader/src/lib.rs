//! Title loading: the package folder and its `MicrosoftGame.config` ([`Package`]), PE image mapping at the title's base, relocations, TLS, and binding imports to the
//! kernel's export tables, with the census of every import that isn't bound.
//!
//! Everything here works on bytes: [`Pe::parse`] reads the headers of the file, [`Pe::map_into`]
//! lays the image out in memory the caller owns (the console address space, or a buffer for
//! `xsemu-core inspect`), and [`load`] does the rest in the order Windows does it: relocate, read
//! the imports, TLS and exports from the mapped image, bind. [`lay_out`] and [`Laid::bind`] are
//! the two halves, for images that import from each other. The caller maps the memory and sets page
//! protections; the kernel supplies the [`Resolver`].

mod bytes;
mod census;
mod exports;
mod imports;
#[cfg(windows)]
pub mod map;
mod package;
mod pe;
mod reloc;
#[cfg(any(test, feature = "testpe"))]
pub mod testpe;
mod tls;

pub use census::{Census, ModuleCensus};
pub use exports::{Export, ExportTable};
pub use imports::{Import, Symbol, read as read_imports};
pub use package::{Package, PackageError};
pub use pe::{Dir, Error, Pe, Section};
pub use reloc::RelocStats;
pub use tls::{ArrayLoad, Tls, array_loads};

/// Where an import goes. The kernel answers for each import of the title.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binding {
    /// Implemented: the address of the Core's function.
    Bound(u64),
    /// Not implemented: the address of a trap that names the import when the title calls it, so a
    /// missing function is never a silent zero. The census lists it.
    Trap(u64),
}

/// The kernel's export tables, seen from the loader. `id` is the import's index in
/// [`Loaded::imports`], for traps that name what was called.
pub trait Resolver {
    fn resolve(&self, import: &Import, id: usize) -> Binding;
}

/// A title image laid out, relocated and bound.
#[derive(Debug)]
pub struct Loaded {
    pub base: u64,
    pub entry: Option<u64>,
    pub relocations: RelocStats,
    pub imports: Vec<Import>,
    pub tls: Option<Tls>,
    pub exports: ExportTable,
    pub census: Census,
}

/// An image laid out and relocated, its tables read, nothing bound yet. Its exports are known at
/// this point, so images that import from each other can find each other before either is bound.
#[derive(Debug)]
pub struct Laid {
    pub base: u64,
    pub entry: Option<u64>,
    pub relocations: RelocStats,
    pub imports: Vec<Import>,
    pub tls: Option<Tls>,
    pub exports: ExportTable,
}

/// Lays out `file` in `image` (at least `size_of_image` bytes, standing for memory at `base`),
/// applies relocations for `base`, and reads the imports, the TLS directory and the exports.
pub fn lay_out(pe: &Pe, file: &[u8], image: &mut [u8], base: u64) -> Result<Laid, Error> {
    pe.map_into(file, image)?;
    let image = &mut image[..pe.size_of_image as usize];
    if base.checked_add(u64::from(pe.size_of_image)).is_none_or(|end| end > pe::USER_SPACE_END) {
        return Err(Error::Malformed("the base leaves no room for the image"));
    }
    let relocations = reloc::apply(pe, image, base)?;
    let imports = imports::read(pe, image)?;
    if imports.iter().any(|i| !i.delay && i.iat_rva.checked_add(8).is_none_or(|end| end > pe.size_of_image)) {
        return Err(Error::Malformed("import address table"));
    }
    let tls = tls::read(pe, image, base)?;
    let exports = exports::read(pe, image)?;
    let entry = (pe.entry_rva != 0).then(|| base + u64::from(pe.entry_rva));
    Ok(Laid { base, entry, relocations, imports, tls, exports })
}

impl Laid {
    /// Writes every bound or trapped import into its IAT slot in `image`, the memory [`lay_out`]
    /// filled. Delay-loaded imports are listed, not bound: the title's own helper binds them
    /// through the kernel at first call.
    pub fn bind(self, image: &mut [u8], resolver: &dyn Resolver) -> Result<Loaded, Error> {
        let mut census = Census::default();
        for (id, import) in self.imports.iter().enumerate() {
            if import.delay {
                census.add_delay(import);
                continue;
            }
            let binding = resolver.resolve(import, id);
            let (Binding::Bound(addr) | Binding::Trap(addr)) = binding;
            bytes::write_u64(image, import.iat_rva, addr).ok_or(Error::Truncated("import address table"))?;
            census.add(import, binding);
        }
        let Laid { base, entry, relocations, imports, tls, exports } = self;
        Ok(Loaded { base, entry, relocations, imports, tls, exports, census })
    }
}

/// [`lay_out`], then [`Laid::bind`].
pub fn load(pe: &Pe, file: &[u8], image: &mut [u8], base: u64, resolver: &dyn Resolver) -> Result<Loaded, Error> {
    lay_out(pe, file, image, base)?.bind(image, resolver)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testpe::Builder;

    struct Kernel;

    impl Resolver for Kernel {
        fn resolve(&self, import: &Import, id: usize) -> Binding {
            match (&*import.module, &import.symbol) {
                ("kernel.dll", Symbol::Name(n)) if n == "Implemented" => Binding::Bound(0x7000_0000),
                _ => Binding::Trap(0xdead_0000 + id as u64),
            }
        }
    }

    #[test]
    fn a_title_maps_relocates_binds_and_counts_what_is_missing() {
        let file = Builder::sample().build();
        let pe = Pe::parse(&file).unwrap();
        let mut image = vec![0xcc; pe.size_of_image as usize];
        let base = pe.image_base + 0x1000_0000;
        let loaded = load(&pe, &file, &mut image, base, &Kernel).unwrap();

        assert_eq!(loaded.entry, Some(base + 0x1000));
        assert_eq!(loaded.relocations.entries, 6);
        assert_eq!(bytes::read_u64(&image, 0x2000), Some(base + 0x1010), "a DIR64 slot moves with the image");

        let iat = |i: u32| bytes::read_u64(&image, loaded.imports[i as usize].iat_rva).unwrap();
        assert_eq!(iat(0), 0x7000_0000);
        assert_eq!(iat(1), 0xdead_0001);
        assert_eq!(iat(2), 0xdead_0002);

        let k = &loaded.census.modules["kernel.dll"];
        assert_eq!((k.bound, k.trapped.len()), (1, 1));
        assert_eq!(loaded.census.modules["gfx.dll"].trapped, vec![Symbol::Ordinal(7)]);
        assert_eq!(loaded.census.modules["late.dll"].delayed, vec![Symbol::Name("LateOne".into())]);
        assert_eq!(loaded.census.trapped(), 2);

        let tls = loaded.tls.unwrap();
        assert_eq!(tls.callbacks, vec![0x1020]);
        assert_eq!(tls.raw_data, 0x3100..0x3110);
        assert_eq!(tls.zero_fill, 0x20);
        assert_eq!(tls.array_loads, [ArrayLoad { rva: 0x1046, reg: 1 }], "the TLS reader's load");
    }

    #[test]
    fn an_import_slot_outside_the_image_is_refused_before_anything_binds() {
        let mut file = Builder::sample().build();
        // The second descriptor's IAT RVA (file offset of RVA 0x3014 + 16 in .rdata).
        file[0x800 + 0x14 + 16..][..4].copy_from_slice(&0x4ffcu32.to_le_bytes());
        let pe = Pe::parse(&file).unwrap();
        let mut image = vec![0; pe.size_of_image as usize];
        assert_eq!(lay_out(&pe, &file, &mut image, pe.image_base).unwrap_err(), Error::Malformed("import address table"));
    }

    #[test]
    fn an_image_without_relocations_only_loads_at_its_own_base() {
        let file = Builder::sample().without_relocations().build();
        let pe = Pe::parse(&file).unwrap();
        let mut image = vec![0; pe.size_of_image as usize];
        assert_eq!(load(&pe, &file, &mut image, pe.image_base + 0x10000, &Kernel).unwrap_err(), Error::NotRelocatable);
        assert!(load(&pe, &file, &mut image, pe.image_base, &Kernel).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn system_images_load_moved_and_move_back_byte_for_byte() {
        let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        for name in ["ntdll.dll", "kernel32.dll", "d3d12.dll", "dxgi.dll"] {
            let file = std::fs::read(system.join(name)).unwrap();
            let pe = Pe::parse(&file).unwrap();
            let mut home = vec![0; pe.size_of_image as usize];
            pe.map_into(&file, &mut home).unwrap();
            let imports = imports::read(&pe, &home).unwrap();
            assert!(name == "ntdll.dll" || !imports.is_empty(), "{name} imports something");

            let moved_to = pe.image_base + 0x10_0000_0000;
            let mut moved = home.clone();
            let stats = reloc::apply(&pe, &mut moved, moved_to).unwrap();
            assert!(stats.entries > 0, "{name} has relocations");
            assert_ne!(moved, home);
            let mut there = pe.clone();
            there.image_base = moved_to;
            reloc::apply(&there, &mut moved, pe.image_base).unwrap();
            assert!(moved == home, "{name} moves back byte for byte");
        }
    }

    #[test]
    fn fixups_never_reach_past_the_image_into_a_larger_buffer() {
        let mut file = Builder::sample().build();
        file[0xc00..0xc04].copy_from_slice(&0x4000u32.to_le_bytes());
        file[0xc08..0xc0a].copy_from_slice(&0xaffcu16.to_le_bytes());
        let pe = Pe::parse(&file).unwrap();
        let size = pe.size_of_image as usize;
        let mut image = vec![0xcc; size + 16];
        assert_eq!(load(&pe, &file, &mut image, pe.image_base + 0x10000, &Kernel).unwrap_err(), Error::Truncated("relocation target"));
        assert!(image[size..].iter().all(|&b| b == 0xcc));
        let past_the_top = pe::USER_SPACE_END - 0x1000;
        assert_eq!(
            load(&pe, &file, &mut image, past_the_top, &Kernel).unwrap_err(),
            Error::Malformed("the base leaves no room for the image")
        );
    }

    #[test]
    fn a_tls_directory_with_callbacks_and_no_template_loads() {
        let mut file = Builder::sample().build();
        file[0x880..0x890].fill(0);
        let pe = Pe::parse(&file).unwrap();
        let mut image = vec![0; pe.size_of_image as usize];
        let tls = load(&pe, &file, &mut image, pe.image_base, &Kernel).unwrap().tls.unwrap();
        assert_eq!((tls.raw_data, tls.callbacks), (0..0, vec![0x1020]));
    }

    #[test]
    fn every_truncation_of_a_title_is_an_error_never_a_panic() {
        let file = Builder::sample().build();
        for len in 0..file.len() {
            let cut = &file[..len];
            if let Ok(pe) = Pe::parse(cut) {
                let mut image = vec![0; pe.size_of_image as usize];
                let _ = load(&pe, cut, &mut image, pe.image_base, &Kernel);
            }
        }
    }

    #[test]
    fn every_corrupted_byte_of_a_title_is_an_error_never_a_panic() {
        let file = Builder::sample().build();
        for i in 0..file.len().min(0x1000) {
            for v in [0x00, 0x7f, 0xff] {
                let mut bad = file.clone();
                bad[i] = v;
                if let Ok(pe) = Pe::parse(&bad) {
                    if pe.size_of_image > 1 << 24 {
                        continue;
                    }
                    let mut image = vec![0; pe.size_of_image as usize];
                    let _ = load(&pe, &bad, &mut image, pe.image_base + 0x10000, &Kernel);
                }
            }
        }
    }
}
