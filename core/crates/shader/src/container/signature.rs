//! Input and output signatures (`ISG1`, `OSG1`, `PSG1`): the PC's format, which the console's containers keep. The
//! native stage data names signature rows; these say what each row is.
//!
//! ```text
//! 0x00  u32 element count, u32 offset of the first element (8)
//! each  32 B: u32 stream, u32 name offset (from the part's start), u32 semantic index, u32 system value,
//!       u32 component type, u32 register, u8 mask, u8 read-write mask, u16 0, u32 minimum precision
//! ```

use crate::bytes::{cstr_at, slice, u32_at};
use crate::{Error, Result};

const ELEMENT: u64 = 32;
const MAX_ELEMENTS: u32 = 256;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Signature {
    pub elements: Vec<Element>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Element {
    pub stream: u32,
    pub name: String,
    pub semantic_index: u32,
    /// D3D's system value number: 0 none, 1 position, 2 clip distance, ...
    pub system_value: u32,
    /// 1 uint32, 2 sint32, 3 float32, ...
    pub component_type: u32,
    pub register: u32,
    pub mask: u8,
    pub rw_mask: u8,
    pub min_precision: u32,
}

impl Signature {
    pub fn parse(part: &[u8]) -> Result<Self> {
        let count = u32_at(part, 0).ok_or(Error::Malformed("signature header truncated"))?;
        let first = u32_at(part, 4).ok_or(Error::Malformed("signature header truncated"))?;
        if count > MAX_ELEMENTS {
            return Err(Error::Malformed("implausible signature element count"));
        }
        let elements = (0..u64::from(count))
            .map(|i| {
                let e =
                    slice(part, u64::from(first) + ELEMENT * i, ELEMENT).ok_or(Error::Malformed("signature element runs past its part"))?;
                let word = |k: usize| u32::from_le_bytes(e[4 * k..4 * k + 4].try_into().expect("inside the element"));
                let name = cstr_at(part, word(1).into()).ok_or(Error::Malformed("signature name isn't text in its part"))?;
                Ok(Element {
                    stream: word(0),
                    name: name.to_owned(),
                    semantic_index: word(2),
                    system_value: word(3),
                    component_type: word(4),
                    register: word(5),
                    mask: e[24],
                    rw_mask: e[25],
                    min_precision: word(7),
                })
            })
            .collect::<Result<_>>()?;
        Ok(Signature { elements })
    }

    /// The elements in one register (a packed register holds several).
    pub fn row(&self, register: u32) -> impl Iterator<Item = &Element> {
        self.elements.iter().filter(move |e| e.register == register)
    }
}

#[cfg(test)]
pub(crate) mod build {
    /// A signature part of `(name, index, system value, register, mask)` elements, all float32 on stream 0.
    pub fn part(elements: &[(&str, u32, u32, u32, u8)]) -> Vec<u8> {
        let names_at = 8 + 32 * elements.len();
        let mut names = Vec::new();
        let mut out = Vec::new();
        out.extend_from_slice(&(elements.len() as u32).to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        for (name, index, sv, reg, mask) in elements {
            let name_at = (names_at + names.len()) as u32;
            names.extend_from_slice(name.as_bytes());
            names.push(0);
            for w in [0, name_at, *index, *sv, 3, *reg] {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out.extend_from_slice(&[*mask, *mask, 0, 0]);
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        out.extend_from_slice(&names);
        out.resize(out.len().next_multiple_of(4), 0);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elements_read_with_their_names() {
        let part = build::part(&[("SV_Position", 0, 1, 0, 0xF), ("TEXCOORD", 3, 0, 1, 0x3), ("TEXCOORD", 4, 0, 1, 0xC)]);
        let s = Signature::parse(&part).unwrap();
        assert_eq!(s.elements.len(), 3);
        assert_eq!((s.elements[0].name.as_str(), s.elements[0].system_value, s.elements[0].mask), ("SV_Position", 1, 0xF));
        assert_eq!(s.row(1).map(|e| e.semantic_index).collect::<Vec<_>>(), [3, 4]);
        assert_eq!(s.elements[1].component_type, 3);
    }

    #[test]
    fn broken_signatures_are_errors() {
        let part = build::part(&[("A", 0, 0, 0, 1)]);
        for len in 0..34 {
            assert!(Signature::parse(&part[..len]).is_err(), "{len}");
        }
        let mut bad = part.clone();
        bad[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(Signature::parse(&bad).is_err());
        let mut bad = part.clone();
        bad[0..4].copy_from_slice(&1000u32.to_le_bytes());
        assert!(Signature::parse(&bad).is_err());
    }
}
