//! The import directory and the delay-load import directory: which module, which function (by name
//! or ordinal), and the IAT slot the loader writes the function's address into. Read from the mapped
//! image, where every RVA is an offset.

use std::fmt;

use crate::bytes::{read_name, read_u16, read_u32, read_u64};
use crate::pe::{Dir, Error, Pe};

const MAX_MODULES: u32 = 4096;
const MAX_THUNKS: u32 = 1 << 16;
const ORDINAL_FLAG: u64 = 1 << 63;
const DELAY_RVA_BASED: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Symbol {
    Name(String),
    Ordinal(u16),
}

impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Symbol::Name(n) => f.write_str(n),
            Symbol::Ordinal(o) => write!(f, "#{o}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Import {
    /// The module name in lower case (`kernel32.dll`, `api-ms-win-core-file-l1-1-0.dll`), as module
    /// names compare without case.
    pub module: String,
    pub symbol: Symbol,
    pub iat_rva: u32,
    /// From the delay-load directory: bound by the title's own helper at first call, not at load.
    pub delay: bool,
}

/// Every import of the image, the import directory first, then the delay-load directory, each in
/// table order.
pub fn read(pe: &Pe, image: &[u8]) -> Result<Vec<Import>, Error> {
    let mut out = Vec::new();
    if let Some((dir, _)) = pe.dir(Dir::Import) {
        for i in 0..MAX_MODULES {
            let at = dir.checked_add(i * 20).ok_or(Error::Malformed("import directory"))?;
            let field = |o: u32| read_u32(image, at + o).ok_or(Error::Truncated("import directory"));
            let (names, name, iat) = (field(0)?, field(12)?, field(16)?);
            if name == 0 && iat == 0 {
                return read_delay(pe, image, out);
            }
            let module = module_name(image, name)?;
            thunks(image, &module, if names != 0 { names } else { iat }, iat, false, &mut out)?;
        }
        return Err(Error::Malformed("import directory has no end"));
    }
    read_delay(pe, image, out)
}

fn read_delay(pe: &Pe, image: &[u8], mut out: Vec<Import>) -> Result<Vec<Import>, Error> {
    let Some((dir, _)) = pe.dir(Dir::DelayImport) else { return Ok(out) };
    for i in 0..MAX_MODULES {
        let at = dir.checked_add(i * 32).ok_or(Error::Malformed("delay import directory"))?;
        let field = |o: u32| read_u32(image, at + o).ok_or(Error::Truncated("delay import directory"));
        let (attributes, name, iat, names) = (field(0)?, field(4)?, field(12)?, field(16)?);
        if name == 0 {
            return Ok(out);
        }
        if attributes & DELAY_RVA_BASED == 0 {
            return Err(Error::Malformed("delay import table uses addresses, not RVAs"));
        }
        let module = module_name(image, name)?;
        thunks(image, &module, names, iat, true, &mut out)?;
    }
    Err(Error::Malformed("delay import directory has no end"))
}

fn module_name(image: &[u8], rva: u32) -> Result<String, Error> {
    Ok(read_name(image, rva).ok_or(Error::Malformed("import module name"))?.to_ascii_lowercase())
}

fn thunks(image: &[u8], module: &str, names: u32, iat: u32, delay: bool, out: &mut Vec<Import>) -> Result<(), Error> {
    for i in 0..MAX_THUNKS {
        let at = names.checked_add(i * 8).ok_or(Error::Malformed("import name table"))?;
        let thunk = read_u64(image, at).ok_or(Error::Truncated("import name table"))?;
        if thunk == 0 {
            return Ok(());
        }
        let symbol = if thunk & ORDINAL_FLAG != 0 {
            Symbol::Ordinal(thunk as u16)
        } else {
            let hint_name = u32::try_from(thunk).map_err(|_| Error::Malformed("import name RVA"))?;
            read_u16(image, hint_name).ok_or(Error::Truncated("import hint"))?;
            Symbol::Name(read_name(image, hint_name + 2).ok_or(Error::Malformed("import name"))?)
        };
        let iat_rva = iat.checked_add(i * 8).ok_or(Error::Malformed("import address table"))?;
        out.push(Import { module: module.to_owned(), symbol, iat_rva, delay });
    }
    Err(Error::Malformed("import name table has no end"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testpe::Builder;

    #[test]
    fn names_ordinals_and_delay_loads_are_read_in_table_order() {
        let file = Builder::sample().build();
        let pe = Pe::parse(&file).unwrap();
        let mut image = vec![0; pe.size_of_image as usize];
        pe.map_into(&file, &mut image).unwrap();
        let imports = read(&pe, &image).unwrap();
        let seen: Vec<_> = imports.iter().map(|i| (i.module.as_str(), i.symbol.to_string(), i.delay)).collect();
        assert_eq!(
            seen,
            [
                ("kernel.dll", "Implemented".into(), false),
                ("kernel.dll", "Missing".into(), false),
                ("gfx.dll", "#7".into(), false),
                ("late.dll", "LateOne".into(), true),
            ]
        );
        assert_eq!(imports[1].iat_rva, imports[0].iat_rva + 8);
    }
}
