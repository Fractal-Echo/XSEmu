//! PE32+ headers: the DOS stub's pointer, the COFF header, the optional header, the data
//! directories and the section table. Only x64 images are accepted, as the console runs nothing else.

use std::fmt;

use crate::bytes::{read_u16, read_u32, read_u64, slice};

const MACHINE_AMD64: u16 = 0x8664;
const MAGIC_PE32_PLUS: u16 = 0x20b;
const FILE_RELOCS_STRIPPED: u16 = 0x0001;
const FILE_DLL: u16 = 0x2000;
const MAX_SECTIONS: u16 = 96;
const MAX_IMAGE: u32 = 0x8000_0000;
/// The end of x64 user space (47 bits): no image can sit above it.
pub const USER_SPACE_END: u64 = 1 << 47;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    NotPe(&'static str),
    NotX64(u16),
    Truncated(&'static str),
    Malformed(&'static str),
    ImageTooSmall { need: u32, have: usize },
    NotRelocatable,
    UnknownRelocation(u16),
    Os(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotPe(why) => write!(f, "not a PE image: {why}"),
            Error::NotX64(m) => write!(f, "not an x64 image (machine 0x{m:04x})"),
            Error::Truncated(what) => write!(f, "truncated: {what} runs past the end"),
            Error::Malformed(what) => write!(f, "malformed: {what}"),
            Error::ImageTooSmall { need, have } => write!(f, "the image needs 0x{need:x} bytes, the target has 0x{have:x}"),
            Error::NotRelocatable => f.write_str("the image has no relocations and can't move from its preferred base"),
            Error::UnknownRelocation(t) => write!(f, "relocation type {t} isn't one x64 images use"),
            Error::Os(what) => f.write_str(what),
        }
    }
}

impl std::error::Error for Error {}

/// The data directories the loader reads, by their index in the optional header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Export = 0,
    Import = 1,
    Exception = 3,
    BaseReloc = 5,
    Tls = 9,
    LoadConfig = 10,
    Iat = 12,
    DelayImport = 13,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub virtual_address: u32,
    pub virtual_size: u32,
    pub raw_offset: u32,
    pub raw_size: u32,
    pub characteristics: u32,
}

impl Section {
    pub const EXECUTE: u32 = 0x2000_0000;
    pub const READ: u32 = 0x4000_0000;
    pub const WRITE: u32 = 0x8000_0000;

    /// The bytes the section spans in memory: its virtual size, or its raw size when a linker left
    /// the virtual size at zero.
    pub fn span(&self) -> u32 {
        if self.virtual_size == 0 { self.raw_size } else { self.virtual_size }
    }

    /// `rwx` with dashes, as `inspect` prints it.
    pub fn protection(&self) -> String {
        let c = self.characteristics;
        [(Self::READ, 'r'), (Self::WRITE, 'w'), (Self::EXECUTE, 'x')].iter().map(|&(bit, ch)| if c & bit != 0 { ch } else { '-' }).collect()
    }
}

/// The parsed headers of a PE32+ x64 image.
#[derive(Clone, Debug)]
pub struct Pe {
    pub image_base: u64,
    pub size_of_image: u32,
    pub size_of_headers: u32,
    pub entry_rva: u32,
    pub section_alignment: u32,
    pub file_alignment: u32,
    pub characteristics: u16,
    pub dll_characteristics: u16,
    pub subsystem: u16,
    pub stack_reserve: u64,
    pub stack_commit: u64,
    pub sections: Vec<Section>,
    dirs: Vec<(u32, u32)>,
}

impl Pe {
    pub fn parse(file: &[u8]) -> Result<Pe, Error> {
        if read_u16(file, 0) != Some(0x5a4d) {
            return Err(Error::NotPe("no MZ header"));
        }
        let nt = read_u32(file, 0x3c).ok_or(Error::Truncated("DOS header"))?;
        match read_u32(file, nt) {
            Some(0x0000_4550) => {}
            Some(_) => return Err(Error::NotPe("no PE signature")),
            None => return Err(Error::Truncated("PE signature")),
        }
        let coff = nt.checked_add(4).ok_or(Error::Malformed("NT header offset"))?;
        let head = slice(file, coff, 20).ok_or(Error::Truncated("COFF header"))?;
        let field16 = |o: u32| read_u16(head, o).unwrap_or(0);
        let machine = field16(0);
        if machine != MACHINE_AMD64 {
            return Err(Error::NotX64(machine));
        }
        let section_count = field16(2);
        let optional_size = u32::from(field16(16));
        let characteristics = field16(18);
        if section_count > MAX_SECTIONS {
            return Err(Error::Malformed("more sections than any linker emits"));
        }

        let opt_at = coff + 20;
        let opt = slice(file, opt_at, optional_size as usize).ok_or(Error::Truncated("optional header"))?;
        if read_u16(opt, 0) != Some(MAGIC_PE32_PLUS) {
            return Err(Error::NotPe("not a PE32+ optional header"));
        }
        let u32_at = |o: u32| read_u32(opt, o).ok_or(Error::Truncated("optional header"));
        let u64_at = |o: u32| read_u64(opt, o).ok_or(Error::Truncated("optional header"));
        let u16_at = |o: u32| read_u16(opt, o).ok_or(Error::Truncated("optional header"));
        let dir_count = u32_at(108)?.min(16);
        let mut dirs = Vec::with_capacity(dir_count as usize);
        for i in 0..dir_count {
            dirs.push((u32_at(112 + i * 8)?, u32_at(116 + i * 8)?));
        }
        let pe = Pe {
            entry_rva: u32_at(16)?,
            image_base: u64_at(24)?,
            section_alignment: u32_at(32)?,
            file_alignment: u32_at(36)?,
            size_of_image: u32_at(56)?,
            size_of_headers: u32_at(60)?,
            subsystem: u16_at(68)?,
            dll_characteristics: u16_at(70)?,
            stack_reserve: u64_at(72)?,
            stack_commit: u64_at(80)?,
            characteristics,
            sections: Self::sections(file, opt_at + optional_size, section_count)?,
            dirs,
        };
        if pe.size_of_image == 0 || pe.size_of_image > MAX_IMAGE {
            return Err(Error::Malformed("size of image"));
        }
        if pe.image_base.checked_add(u64::from(pe.size_of_image)).is_none_or(|end| end > USER_SPACE_END) {
            return Err(Error::Malformed("the image ends past user address space"));
        }
        if pe.size_of_headers > pe.size_of_image {
            return Err(Error::Malformed("the headers are larger than the image"));
        }
        if pe.entry_rva >= pe.size_of_image {
            return Err(Error::Malformed("the entry point is outside the image"));
        }
        if pe.image_base & 0xffff != 0 {
            return Err(Error::Malformed("image base isn't 64 KiB aligned"));
        }
        for s in &pe.sections {
            if s.virtual_address.checked_add(s.span()).is_none_or(|end| end > pe.size_of_image) {
                return Err(Error::Malformed("a section ends past the size of image"));
            }
        }
        Ok(pe)
    }

    fn sections(file: &[u8], at: u32, count: u16) -> Result<Vec<Section>, Error> {
        (0..u32::from(count))
            .map(|i| {
                let s = slice(file, at + i * 40, 40).ok_or(Error::Truncated("section table"))?;
                let name = &s[..8];
                let name = &name[..name.iter().position(|&c| c == 0).unwrap_or(8)];
                let f = |o: u32| read_u32(s, o).unwrap_or(0);
                Ok(Section {
                    name: String::from_utf8_lossy(name).into_owned(),
                    virtual_size: f(8),
                    virtual_address: f(12),
                    raw_size: f(16),
                    raw_offset: f(20),
                    characteristics: f(36),
                })
            })
            .collect()
    }

    /// A data directory's (RVA, size), or `None` when the image doesn't have it.
    pub fn dir(&self, d: Dir) -> Option<(u32, u32)> {
        self.dirs.get(d as usize).copied().filter(|&(rva, size)| rva != 0 && size != 0)
    }

    pub fn is_dll(&self) -> bool {
        self.characteristics & FILE_DLL != 0
    }

    pub fn relocatable(&self) -> bool {
        self.characteristics & FILE_RELOCS_STRIPPED == 0 && self.dir(Dir::BaseReloc).is_some()
    }

    /// Lays the file out as it sits in memory: headers, then each section at its RVA, the rest of
    /// `image` zeroed. `image` stands for the `size_of_image` bytes at the image's base.
    pub fn map_into(&self, file: &[u8], image: &mut [u8]) -> Result<(), Error> {
        let size = self.size_of_image as usize;
        let have = image.len();
        let image = image.get_mut(..size).ok_or(Error::ImageTooSmall { need: self.size_of_image, have })?;
        image.fill(0);
        let headers = (self.size_of_headers as usize).min(file.len()).min(size);
        image[..headers].copy_from_slice(&file[..headers]);
        for s in &self.sections {
            let len = s.raw_size.min(s.span()) as usize;
            if len == 0 {
                continue;
            }
            let src = slice(file, s.raw_offset, len).ok_or(Error::Truncated("section data"))?;
            let dst = s.virtual_address as usize;
            image[dst..dst + len].copy_from_slice(src);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testpe::Builder;

    #[test]
    fn headers_of_a_title_parse() {
        let file = Builder::sample().build();
        let pe = Pe::parse(&file).unwrap();
        assert_eq!(pe.image_base, 0x1_4000_0000);
        assert_eq!(pe.entry_rva, 0x1000);
        assert_eq!(pe.sections.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), [".text", ".data", ".rdata", ".reloc"]);
        assert_eq!(pe.sections[0].protection(), "r-x");
        assert!(pe.relocatable() && !pe.is_dll());
        assert!(pe.dir(Dir::Import).is_some() && pe.dir(Dir::LoadConfig).is_none());
        assert_eq!(pe.dir(Dir::Export), Some((0x3280, 0xa0)));
    }

    #[test]
    fn other_files_are_refused_by_name() {
        assert_eq!(Pe::parse(b"hello").unwrap_err(), Error::NotPe("no MZ header"));
        let mut file = Builder::sample().build();
        file[0x84..0x86].copy_from_slice(&0x14cu16.to_le_bytes());
        assert_eq!(Pe::parse(&file).unwrap_err(), Error::NotX64(0x14c));
    }

    #[test]
    fn headers_cut_short_are_truncated_not_foreign() {
        let file = Builder::sample().build();
        for len in [0x40, 0x81, 0xa0, 0x200] {
            assert!(matches!(Pe::parse(&file[..len]), Err(Error::Truncated(_))), "{len:#x}");
        }
    }

    #[test]
    fn headers_that_overflow_the_address_space_are_refused() {
        let mut file = Builder::sample().build();
        file[0xb0..0xb8].copy_from_slice(&0xffff_ffff_ffff_0000u64.to_le_bytes());
        assert_eq!(Pe::parse(&file).unwrap_err(), Error::Malformed("the image ends past user address space"));
        let mut file = Builder::sample().build();
        file[0xa8..0xac].copy_from_slice(&0x5000u32.to_le_bytes());
        assert_eq!(Pe::parse(&file).unwrap_err(), Error::Malformed("the entry point is outside the image"));
        let mut file = Builder::sample().build();
        file[0xd4..0xd8].copy_from_slice(&0x6000u32.to_le_bytes());
        assert_eq!(Pe::parse(&file).unwrap_err(), Error::Malformed("the headers are larger than the image"));
    }

    #[test]
    fn mapping_places_sections_at_their_rva_and_zero_fills_the_rest() {
        let file = Builder::sample().build();
        let pe = Pe::parse(&file).unwrap();
        let mut image = vec![0xcc; pe.size_of_image as usize + 16];
        pe.map_into(&file, &mut image).unwrap();
        assert_eq!(&image[..2], b"MZ");
        assert_eq!(image[0x1000], 0xff, "the first byte of .text");
        assert!(image[pe.size_of_headers as usize..0x1000].iter().all(|&b| b == 0));
        assert_eq!(image[pe.size_of_image as usize], 0xcc, "nothing past the image is touched");
        let mut small = vec![0; 16];
        assert!(matches!(pe.map_into(&file, &mut small), Err(Error::ImageTooSmall { .. })));
    }
}
