//! The export directory: what an image offers to the images that import from it, by name and by
//! ordinal. An export is code or data at an RVA, or a forwarder naming a function of another
//! module (`kernel32.dll` forwards to `ntdll.dll` this way, and a DLL a title ships can too).

use std::collections::HashMap;

use crate::bytes::{read_name, read_u16, read_u32};
use crate::pe::{Dir, Error, Pe};

/// Bounds on what one directory may declare, so a corrupted count can't ask for gigabytes.
const MAX_FUNCTIONS: u32 = 0x1_0000;
const MAX_NAMES: u32 = 0x1_0000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Export {
    Rva(u32),
    /// `module.function` or `module.#ordinal`, the module without `.dll`.
    Forward(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportTable {
    /// The image's own name for itself, when it gives one.
    pub name: Option<String>,
    ordinal_base: u32,
    functions: Vec<Option<Export>>,
    names: HashMap<String, usize>,
}

impl ExportTable {
    pub fn by_name(&self, name: &str) -> Option<&Export> {
        self.names.get(name).and_then(|&i| self.functions[i].as_ref())
    }

    pub fn by_ordinal(&self, ordinal: u16) -> Option<&Export> {
        let i = u32::from(ordinal).checked_sub(self.ordinal_base)?;
        self.functions.get(i as usize)?.as_ref()
    }

    /// Exported functions, named or not.
    pub fn len(&self) -> usize {
        self.functions.iter().flatten().count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn named(&self) -> usize {
        self.names.len()
    }
}

/// The export directory of a laid-out image; empty when it has none.
pub fn read(pe: &Pe, image: &[u8]) -> Result<ExportTable, Error> {
    let Some((dir, size)) = pe.dir(Dir::Export) else { return Ok(ExportTable::default()) };
    let field = |o: u32| dir.checked_add(o).and_then(|at| read_u32(image, at)).ok_or(Error::Truncated("export directory"));
    let (name, ordinal_base, count, name_count) = (field(12)?, field(16)?, field(20)?, field(24)?);
    let (functions_at, names_at, ordinals_at) = (field(28)?, field(32)?, field(36)?);
    if count > MAX_FUNCTIONS || name_count > MAX_NAMES {
        return Err(Error::Malformed("export directory counts"));
    }
    let inside = |rva: u32| rva >= dir && rva - dir < size;
    let mut functions = Vec::with_capacity(count as usize);
    for i in 0..count {
        let rva = functions_at.checked_add(i * 4).and_then(|at| read_u32(image, at)).ok_or(Error::Truncated("export address table"))?;
        functions.push(match rva {
            0 => None,
            r if inside(r) => Some(Export::Forward(read_name(image, r).ok_or(Error::Malformed("export forwarder"))?)),
            r if r < pe.size_of_image => Some(Export::Rva(r)),
            _ => return Err(Error::Malformed("export address")),
        });
    }
    let mut names = HashMap::with_capacity(name_count as usize);
    for i in 0..name_count {
        let at = names_at.checked_add(i * 4).and_then(|at| read_u32(image, at)).ok_or(Error::Truncated("export name table"))?;
        let index = ordinals_at.checked_add(i * 2).and_then(|at| read_u16(image, at)).ok_or(Error::Truncated("export ordinal table"))?;
        if u32::from(index) >= count {
            return Err(Error::Malformed("export ordinal"));
        }
        names.insert(read_name(image, at).ok_or(Error::Malformed("export name"))?, usize::from(index));
    }
    let name = match name {
        0 => None,
        n => Some(read_name(image, n).ok_or(Error::Malformed("export module name"))?),
    };
    Ok(ExportTable { name, ordinal_base, functions, names })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testpe::Builder;

    fn sample() -> (Pe, Vec<u8>) {
        let file = Builder::sample().build();
        let pe = Pe::parse(&file).unwrap();
        let mut image = vec![0; pe.size_of_image as usize];
        pe.map_into(&file, &mut image).unwrap();
        (pe, image)
    }

    #[test]
    fn exports_are_found_by_name_and_ordinal_and_forwarders_are_kept() {
        let (pe, image) = sample();
        let t = read(&pe, &image).unwrap();
        assert_eq!(t.name.as_deref(), Some("sample.dll"));
        assert_eq!(t.by_name("Entry"), Some(&Export::Rva(0x1000)));
        assert_eq!(t.by_ordinal(5), Some(&Export::Rva(0x1000)));
        assert_eq!(t.by_ordinal(6), None, "an empty slot exports nothing");
        assert_eq!(t.by_name("Forwarded"), Some(&Export::Forward("kernel.Implemented".into())));
        assert_eq!(t.by_ordinal(7), t.by_name("Forwarded"));
        assert_eq!((t.by_ordinal(4), t.by_ordinal(8), t.by_name("entry")), (None, None, None));
        assert_eq!((t.len(), t.named()), (2, 2));
    }

    #[test]
    fn a_corrupted_directory_is_an_error_not_a_panic() {
        let (pe, image) = sample();
        let (dir, _) = pe.dir(Dir::Export).unwrap();
        for (offset, value) in [(20, 0x7fff_ffff), (28, 0xffff_fff0), (32, 0xffff_fff0), (36, 0xffff_fff0), (12, 0xffff_fff0)] {
            let mut bad = image.clone();
            bad[(dir + offset) as usize..][..4].copy_from_slice(&u32::to_le_bytes(value));
            assert!(read(&pe, &bad).is_err(), "field +{offset}");
        }
        let mut bad = image.clone();
        bad[0x32c8..0x32ca].copy_from_slice(&9u16.to_le_bytes());
        assert_eq!(read(&pe, &bad).unwrap_err(), Error::Malformed("export ordinal"));
    }
}
