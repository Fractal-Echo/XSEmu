//! The container a title hands to pipeline creation, and what is inside it.
//!
//! A console shader is a standard DXBC container ([`Dxbc`]): a header and a table of FourCC-tagged parts. The console
//! compiler stores its program in the `DXIL` part ([`program`]). Next to the PC layout's header and LLVM bitcode, that
//! part may hold an `XDAT` index of blobs, and one of them is the GFX10 machine code with everything the hardware needs
//! to run it ([`native`]); this is the compiler's original backend. The compiler's ACO backend (Mesa's) puts its code
//! in an `ACCC` part for compute ([`native::fspx`]) or an `ACGS` part for graphics, by default next to the original
//! backend's code and with `-noprecompile` in place of it. Graphics ACO code runs only through serialized pipelines,
//! whose blocks carry it, so an `ACGS` part is recognised but not read.
//!
//! ```text
//! 0x00  "DXBC"
//! 0x04  digest[16]
//! 0x14  version major u16, minor u16
//! 0x18  total size u32
//! 0x1C  part count u32
//! 0x20  part offsets u32[count], each to: fourcc[4], size u32, data[size]
//! ```

pub mod native;
pub mod program;
pub mod signature;

use crate::bytes::{slice, u16_at, u32_at};
use crate::{Error, Result};

pub use native::{HwStage, NativeProgram, StageIo, Wave};
pub use program::{IndexEntry, Program, ProgramKind};
pub use signature::{Element, Signature};

/// A part's tag.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FourCC(pub [u8; 4]);

impl FourCC {
    pub const DXIL: FourCC = FourCC(*b"DXIL");
    /// The program with debug data, standing in for `DXIL` in some containers.
    pub const STAT: FourCC = FourCC(*b"STAT");
    /// ACO compute code ([`native::fspx`]).
    pub const ACCC: FourCC = FourCC(*b"ACCC");
    /// ACO graphics code.
    pub const ACGS: FourCC = FourCC(*b"ACGS");
    pub const RTS0: FourCC = FourCC(*b"RTS0");
    pub const PSV0: FourCC = FourCC(*b"PSV0");
    pub const ISG1: FourCC = FourCC(*b"ISG1");
    pub const OSG1: FourCC = FourCC(*b"OSG1");
    /// A mesh shader's per-primitive outputs.
    pub const PSG1: FourCC = FourCC(*b"PSG1");
    pub const SFI0: FourCC = FourCC(*b"SFI0");
    pub const HASH: FourCC = FourCC(*b"HASH");

    /// The tag as text, with bytes that aren't printable ASCII as `.`.
    pub fn label(self) -> String {
        self.0.iter().map(|&b| if b.is_ascii_graphic() { b as char } else { '.' }).collect()
    }
}

impl std::fmt::Debug for FourCC {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Part<'a> {
    pub tag: FourCC,
    pub data: &'a [u8],
}

/// A parsed DXBC container: its parts in table order, borrowed from the title's bytes.
#[derive(Clone, Debug)]
pub struct Dxbc<'a> {
    pub digest: [u8; 16],
    pub version: (u16, u16),
    /// The container's bytes, cut to its declared size.
    pub bytes: &'a [u8],
    pub parts: Vec<Part<'a>>,
}

const HEADER: u64 = 0x20;
/// Real containers have about a dozen parts; a count past this is garbage, not a container.
const MAX_PARTS: u32 = 64;

impl<'a> Dxbc<'a> {
    /// Parses the header and the part table. The bytes may run past the container (a scan hands in the rest of a file);
    /// the declared size cuts them.
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        if bytes.len() < HEADER as usize || &bytes[..4] != b"DXBC" {
            return Err(Error::NotDxbc);
        }
        let total = u32_at(bytes, 0x18).ok_or(Error::NotDxbc)?;
        let bytes = slice(bytes, 0, total.into()).ok_or(Error::Malformed("container size runs past the data"))?;
        let count = u32_at(bytes, 0x1C).ok_or(Error::Malformed("container header truncated"))?;
        if count > MAX_PARTS {
            return Err(Error::Malformed("implausible part count"));
        }
        let table_end = HEADER + 4 * u64::from(count);
        if table_end > bytes.len() as u64 {
            return Err(Error::Malformed("part table runs past the container"));
        }
        let mut parts = Vec::with_capacity(count as usize);
        for i in 0..u64::from(count) {
            let at = u64::from(u32_at(bytes, HEADER + 4 * i).ok_or(Error::Malformed("part table truncated"))?);
            if at < table_end {
                return Err(Error::Malformed("part overlaps the header or the part table"));
            }
            let head = slice(bytes, at, 8).ok_or(Error::Malformed("part header runs past the container"))?;
            let size = u32_at(head, 4).ok_or(Error::Malformed("part header truncated"))?;
            let data = slice(bytes, at + 8, size.into()).ok_or(Error::Malformed("part runs past the container"))?;
            parts.push(Part { tag: FourCC(head[..4].try_into().expect("a 4-byte slice")), data });
        }
        let digest = bytes[4..20].try_into().expect("a 16-byte slice");
        let version = (u16_at(bytes, 0x14).unwrap_or(0), u16_at(bytes, 0x16).unwrap_or(0));
        Ok(Dxbc { digest, version, bytes, parts })
    }

    /// The first part with this tag.
    pub fn part(&self, tag: FourCC) -> Option<&'a [u8]> {
        self.parts.iter().find(|p| p.tag == tag).map(|p| p.data)
    }
}

/// How a container gives its program: native code from the compiler's original backend, DXIL bitcode, ACO code
/// (`ACCC` or `ACGS`), or a combination.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Form {
    /// The original backend's GFX10 code only: the bitcode is absent or a stub. The common kind.
    Native,
    /// The original backend's GFX10 code and DXIL bitcode.
    NativeAndDxil,
    /// DXIL bitcode only, as on PC.
    Dxil,
    /// ACO code only (`-noprecompile`).
    Aco,
    /// The original backend's code and ACO code, the ACO compiler's default.
    NativeAndAco,
    /// A program whose code was stripped ([`program::STRIPPED`]) and no native code: the code reaches pipeline creation
    /// some other way.
    Shell,
    /// Neither a program nor native code (a root signature on its own, say).
    Empty,
}

impl Form {
    pub fn label(self) -> &'static str {
        match self {
            Form::Native => "native",
            Form::NativeAndDxil => "native+dxil",
            Form::Dxil => "dxil",
            Form::Aco => "aco",
            Form::NativeAndAco => "native+aco",
            Form::Shell => "shell",
            Form::Empty => "empty",
        }
    }
}

/// Bitcode shorter than this is the stub the compiler leaves when it strips the DXIL. A real module, even an empty
/// shader's, carries its identification, type table and metadata blocks and is well over a kilobyte.
pub const STUB_BITCODE_BYTES: usize = 256;

/// Everything a translation needs from one container.
#[derive(Clone, Debug)]
pub struct Shader<'a> {
    pub dxbc: Dxbc<'a>,
    /// The `DXIL` (or `STAT`) part's program, when there is one.
    pub program: Option<Program<'a>>,
    /// The GFX10 programs: one per hardware stage the compiler made (a vertex shader can carry two), the original
    /// backend's first, then an `ACCC` part's.
    pub native: Vec<NativeProgram>,
    pub inputs: Signature,
    pub outputs: Signature,
    /// A mesh shader's per-primitive outputs.
    pub primitive_outputs: Signature,
}

impl<'a> Shader<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        let dxbc = Dxbc::parse(bytes)?;
        let program = dxbc.part(FourCC::DXIL).or_else(|| dxbc.part(FourCC::STAT)).map(Program::parse).transpose()?;
        let mut native = match &program {
            Some(p) => native::from_index(p)?,
            None => Vec::new(),
        };
        if let Some(accc) = dxbc.part(FourCC::ACCC) {
            native.push(native::fspx(accc)?);
        }
        let signature = |tag| dxbc.part(tag).map(Signature::parse).transpose().map(Option::unwrap_or_default);
        Ok(Shader {
            inputs: signature(FourCC::ISG1)?,
            outputs: signature(FourCC::OSG1)?,
            primitive_outputs: signature(FourCC::PSG1)?,
            dxbc,
            program,
            native,
        })
    }

    pub fn form(&self) -> Form {
        let dxil = self.program.as_ref().is_some_and(|p| p.bitcode.len() >= STUB_BITCODE_BYTES);
        let accc = self.dxbc.part(FourCC::ACCC).is_some();
        let aco = accc || self.dxbc.part(FourCC::ACGS).is_some();
        let native = self.native.len() > usize::from(accc);
        match (aco, native, dxil) {
            (true, true, _) => Form::NativeAndAco,
            (true, false, _) => Form::Aco,
            (false, true, false) => Form::Native,
            (false, true, true) => Form::NativeAndDxil,
            (false, false, true) => Form::Dxil,
            (false, false, false) if self.program.as_ref().is_some_and(|p| p.bitcode == program::STRIPPED) => Form::Shell,
            (false, false, false) => Form::Empty,
        }
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod build {
    //! Synthetic containers for tests: the layouts the parsers read, written from the field descriptions.

    /// A DXBC container with these parts, in this order.
    pub fn dxbc(parts: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"DXBC");
        out.extend_from_slice(&[0x11; 16]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(parts.len() as u32).to_le_bytes());
        let mut at = 0x20 + 4 * parts.len();
        for (_, data) in parts {
            out.extend_from_slice(&(at as u32).to_le_bytes());
            at += 8 + data.len();
        }
        for (tag, data) in parts {
            out.extend_from_slice(*tag);
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
        }
        let total = out.len() as u32;
        out[0x18..0x1C].copy_from_slice(&total.to_le_bytes());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_come_back_in_table_order() {
        let bytes = build::dxbc(&[(b"SFI0", &[1, 2, 3, 4]), (b"HASH", &[9; 20])]);
        let c = Dxbc::parse(&bytes).unwrap();
        assert_eq!(c.version, (1, 0));
        assert_eq!(c.parts.len(), 2);
        assert_eq!(c.part(FourCC::SFI0), Some(&[1u8, 2, 3, 4][..]));
        assert_eq!(c.part(FourCC::HASH).map(<[u8]>::len), Some(20));
        assert_eq!(c.part(FourCC::DXIL), None);

        let mut swapped = bytes.clone();
        swapped.copy_within(0x20..0x24, 0x40);
        swapped.copy_within(0x24..0x28, 0x20);
        swapped.copy_within(0x40..0x44, 0x24);
        let c = Dxbc::parse(&swapped).unwrap();
        assert_eq!(c.parts[0].tag, FourCC::HASH);
    }

    #[test]
    fn trailing_bytes_are_cut_by_the_declared_size() {
        let mut bytes = build::dxbc(&[(b"SFI0", &[0; 8])]);
        let len = bytes.len();
        bytes.extend_from_slice(&[0xEE; 100]);
        assert_eq!(Dxbc::parse(&bytes).unwrap().bytes.len(), len);
    }

    #[test]
    fn every_truncation_and_bad_offset_is_an_error() {
        let bytes = build::dxbc(&[(b"SFI0", &[0; 8]), (b"HASH", &[0; 20])]);
        for len in 0..bytes.len() {
            assert!(Dxbc::parse(&bytes[..len]).is_err(), "length {len}");
        }
        for offset in [0u32, 4, 0x20, 0x27, u32::MAX, u32::MAX - 7, bytes.len() as u32 - 4] {
            let mut bad = bytes.clone();
            bad[0x20..0x24].copy_from_slice(&offset.to_le_bytes());
            assert!(Dxbc::parse(&bad).is_err(), "offset {offset:#x}");
        }
        let mut bad = bytes.clone();
        bad[0x1C..0x20].copy_from_slice(&(MAX_PARTS + 1).to_le_bytes());
        assert_eq!(Dxbc::parse(&bad).unwrap_err(), Error::Malformed("implausible part count"));
        let mut bad = bytes.clone();
        bad[0x2C..0x30].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(Dxbc::parse(&bad).is_err(), "a part size past the end");
        assert_eq!(Dxbc::parse(b"DXBX0000000000000000000000000000").unwrap_err(), Error::NotDxbc);
    }

    #[test]
    fn a_container_without_a_program_is_empty() {
        let bytes = build::dxbc(&[(b"RTS0", &[0; 24])]);
        let s = Shader::parse(&bytes).unwrap();
        assert_eq!(s.form(), Form::Empty);
        assert!(s.inputs.elements.is_empty());
    }
}
