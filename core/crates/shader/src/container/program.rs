//! The program in a container's `DXIL` part: the PC layout's header and bitcode, and the console compiler's `XDAT`
//! index of the blobs it stores in the same part.
//!
//! ```text
//! 0x00  program version u32: kind << 16 | shader model major << 4 | minor
//! 0x04  program size in dwords u32
//! 0x08  "DXIL"
//! 0x0C  DXIL version u32
//! 0x10  bitcode offset u32, from 0x08 (16 on PC: the bitcode follows the header)
//! 0x14  bitcode size u32
//! 0x18  "XDAT", u32 entry count, u32 (not read), then 12-byte entries: u32 kind, u32 offset, u32 size,
//!       offsets from the part's start. Only the console compiler writes it; the bitcode then starts after it.
//! ```
//!
//! Entry kinds seen: 0x07 the program header and bitcode again (a stub when the DXIL was stripped), 0x0a compiler
//! options (`xbop`), 0x0c the native program blob, 0x0d the same packed (`XBCH`), 0x0e a table not read yet, 0x10 and
//! 0x12 16-byte blobs (0x10 is the shader's hash).

use crate::bytes::{slice, u32_at};
use crate::{Error, Result};

const LLVM_MAGIC: [u8; 4] = [0x42, 0x43, 0xC0, 0xDE];
/// The bitcode of a program whose code was stripped and travels another way: four bytes, "NOBC".
pub const STRIPPED: &[u8] = b"NOBC";
const XDAT_AT: u64 = 0x18;
const XDAT_ENTRIES_AT: u64 = 0x24;
const MAX_XDAT_ENTRIES: u32 = 64;

/// The program kind the version word names (DXIL's numbering).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProgramKind {
    Pixel,
    Vertex,
    Geometry,
    Hull,
    Domain,
    Compute,
    Library,
    RayGeneration,
    Intersection,
    AnyHit,
    ClosestHit,
    Miss,
    Callable,
    Mesh,
    Amplification,
    Node,
    Other(u16),
}

impl ProgramKind {
    pub fn from_raw(raw: u16) -> Self {
        use ProgramKind::*;
        const KINDS: [ProgramKind; 16] = [
            Pixel,
            Vertex,
            Geometry,
            Hull,
            Domain,
            Compute,
            Library,
            RayGeneration,
            Intersection,
            AnyHit,
            ClosestHit,
            Miss,
            Callable,
            Mesh,
            Amplification,
            Node,
        ];
        KINDS.get(usize::from(raw)).copied().unwrap_or(Other(raw))
    }

    pub fn raw(self) -> u16 {
        match self {
            ProgramKind::Other(raw) => raw,
            kind => (0..16).find(|&r| ProgramKind::from_raw(r) == kind).expect("every named kind has a number"),
        }
    }

    /// Ray-tracing library stages, which only the `rt` path builds.
    pub fn is_ray_tracing(self) -> bool {
        use ProgramKind::*;
        matches!(self, Library | RayGeneration | Intersection | AnyHit | ClosestHit | Miss | Callable)
    }
}

/// One blob the `XDAT` index names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexEntry<'a> {
    pub kind: u32,
    pub data: &'a [u8],
}

impl IndexEntry<'_> {
    pub const PROGRAM: u32 = 0x07;
    pub const OPTIONS: u32 = 0x0a;
    pub const NATIVE: u32 = 0x0c;
    pub const NATIVE_PACKED: u32 = 0x0d;
    pub const HASH: u32 = 0x10;
}

#[derive(Clone, Debug)]
pub struct Program<'a> {
    pub kind: ProgramKind,
    pub shader_model: (u8, u8),
    pub dxil_version: u32,
    /// LLVM bitcode; empty when the program has none. A stub when the compiler stripped it
    /// ([`super::STUB_BITCODE_BYTES`]).
    pub bitcode: &'a [u8],
    /// The console compiler's index, in its order; empty for the PC layout.
    pub index: Vec<IndexEntry<'a>>,
}

impl<'a> Program<'a> {
    pub fn parse(part: &'a [u8]) -> Result<Self> {
        let word = |at| u32_at(part, at).ok_or(Error::Malformed("program header truncated"));
        let version = word(0)?;
        let size = u64::from(word(4)?) * 4;
        if size < 24 || size > part.len() as u64 {
            return Err(Error::Malformed("program size disagrees with its part"));
        }
        if slice(part, 8, 4) != Some(b"DXIL") {
            return Err(Error::Malformed("program lacks its DXIL magic"));
        }
        let program = &part[..size as usize];
        let bitcode_at = 8 + u64::from(word(0x10)?);
        let bitcode = slice(program, bitcode_at, word(0x14)?.into()).ok_or(Error::Malformed("bitcode runs past the program"))?;
        if bitcode_at < 24 {
            return Err(Error::Malformed("bitcode overlaps the program header"));
        }
        if !bitcode.is_empty() && bitcode != STRIPPED && !bitcode.starts_with(&LLVM_MAGIC) {
            return Err(Error::Malformed("bitcode lacks the LLVM magic"));
        }
        Ok(Program {
            kind: ProgramKind::from_raw((version >> 16) as u16),
            shader_model: (((version >> 4) & 0xF) as u8, (version & 0xF) as u8),
            dxil_version: word(0x0C)?,
            bitcode,
            index: index(part, bitcode_at)?,
        })
    }

    /// The entries of one kind, in index order.
    pub fn entries(&self, kind: u32) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.index.iter().filter(move |e| e.kind == kind).map(|e| e.data)
    }
}

/// The `XDAT` index between the header and the bitcode, if the part has one.
fn index(part: &[u8], bitcode_at: u64) -> Result<Vec<IndexEntry<'_>>> {
    if bitcode_at < XDAT_ENTRIES_AT || slice(part, XDAT_AT, 4) != Some(b"XDAT") {
        return Ok(Vec::new());
    }
    let count = u32_at(part, XDAT_AT + 4).ok_or(Error::Malformed("XDAT index truncated"))?;
    if count > MAX_XDAT_ENTRIES {
        return Err(Error::Malformed("implausible XDAT entry count"));
    }
    (0..u64::from(count))
        .map(|i| {
            let at = XDAT_ENTRIES_AT + 12 * i;
            let word = |k: u64| u32_at(part, at + 4 * k).ok_or(Error::Malformed("XDAT index truncated"));
            let (kind, offset, size) = (word(0)?, word(1)?, word(2)?);
            let data = slice(part, offset.into(), size.into()).ok_or(Error::Malformed("XDAT entry runs past its part"))?;
            Ok(IndexEntry { kind, data })
        })
        .collect()
}

#[cfg(any(test, feature = "testing"))]
pub mod build {
    use super::LLVM_MAGIC;

    /// Bitcode of `len` bytes (at least 4) that starts with the LLVM magic.
    pub fn bitcode(len: usize) -> Vec<u8> {
        let mut b = LLVM_MAGIC.to_vec();
        b.resize(len.max(4), 0xAB);
        b
    }

    /// A `DXIL` part: the header, an `XDAT` index of `entries` if there are any, the bitcode, then the entries' blobs.
    pub fn part(kind: u16, sm: (u8, u8), bitcode: &[u8], entries: &[(u32, &[u8])]) -> Vec<u8> {
        let xdat = if entries.is_empty() { 0 } else { 12 + 12 * entries.len() };
        let bitcode_at = 24 + xdat;
        let program_len = (bitcode_at + bitcode.len()).next_multiple_of(4);
        let mut out = Vec::new();
        out.extend_from_slice(&((u32::from(kind) << 16) | (u32::from(sm.0) << 4) | u32::from(sm.1)).to_le_bytes());
        out.extend_from_slice(&((program_len / 4) as u32).to_le_bytes());
        out.extend_from_slice(b"DXIL");
        out.extend_from_slice(&0x106u32.to_le_bytes());
        out.extend_from_slice(&((bitcode_at - 8) as u32).to_le_bytes());
        out.extend_from_slice(&(bitcode.len() as u32).to_le_bytes());
        if !entries.is_empty() {
            out.extend_from_slice(b"XDAT");
            out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
            out.extend_from_slice(&0x24u32.to_le_bytes());
            let mut at = program_len;
            for (kind, blob) in entries {
                for w in [*kind, at as u32, blob.len() as u32] {
                    out.extend_from_slice(&w.to_le_bytes());
                }
                at += blob.len().next_multiple_of(4);
            }
        }
        out.extend_from_slice(bitcode);
        out.resize(program_len, 0);
        for (_, blob) in entries {
            out.extend_from_slice(blob);
            out.resize(out.len().next_multiple_of(4), 0);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pc_layout_has_no_index() {
        let bc = build::bitcode(40);
        let part = build::part(5, (6, 6), &bc, &[]);
        let p = Program::parse(&part).unwrap();
        assert_eq!(p.kind, ProgramKind::Compute);
        assert_eq!(p.shader_model, (6, 6));
        assert_eq!(p.dxil_version, 0x106);
        assert_eq!(p.bitcode, &bc[..]);
        assert!(p.index.is_empty());
    }

    #[test]
    fn the_console_layout_indexes_its_blobs() {
        let bc = build::bitcode(12);
        let part = build::part(0, (6, 5), &bc, &[(0x0a, b"xbop-opts"), (0x10, &[7; 16])]);
        let p = Program::parse(&part).unwrap();
        assert_eq!(p.kind, ProgramKind::Pixel);
        assert_eq!(p.bitcode, &bc[..]);
        assert_eq!(p.index.len(), 2);
        assert_eq!(p.entries(IndexEntry::OPTIONS).next(), Some(&b"xbop-opts"[..]));
        assert_eq!(p.entries(IndexEntry::HASH).next(), Some(&[7u8; 16][..]));
        assert_eq!(p.entries(IndexEntry::NATIVE).count(), 0);
    }

    #[test]
    fn kinds_round_trip_through_their_numbers() {
        for raw in 0..20 {
            assert_eq!(ProgramKind::from_raw(raw).raw(), raw);
        }
        assert!(ProgramKind::ClosestHit.is_ray_tracing());
        assert!(!ProgramKind::Mesh.is_ray_tracing());
    }

    #[test]
    fn broken_programs_are_errors() {
        let part = build::part(0, (6, 5), &build::bitcode(12), &[(0x0a, &[1; 8])]);
        for len in 0..part.len() {
            if let Ok(p) = Program::parse(&part[..len]) {
                panic!("{len} bytes parsed as {p:?}");
            }
        }
        let mut bad = part.clone();
        bad[0x1C..0x20].copy_from_slice(&65u32.to_le_bytes());
        assert_eq!(Program::parse(&bad).unwrap_err(), Error::Malformed("implausible XDAT entry count"));
        let mut bad = part.clone();
        bad[0x28..0x2C].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(Program::parse(&bad).unwrap_err(), Error::Malformed("XDAT entry runs past its part"));
        let mut bad = part.clone();
        bad[0x10..0x14].copy_from_slice(&4u32.to_le_bytes());
        assert!(Program::parse(&bad).is_err(), "bitcode over the header");
        let mut bad = build::part(0, (6, 0), &build::bitcode(8), &[]);
        bad[24] = 0;
        assert_eq!(Program::parse(&bad).unwrap_err(), Error::Malformed("bitcode lacks the LLVM magic"));
    }
}
