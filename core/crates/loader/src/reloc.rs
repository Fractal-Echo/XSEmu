//! Base relocations: moving an image from its preferred base to where the Core put it.

use crate::bytes::{read_u16, read_u32, read_u64, write_u32, write_u64};
use crate::pe::{Dir, Error, Pe};

const ABSOLUTE: u16 = 0;
const HIGHLOW: u16 = 3;
const DIR64: u16 = 10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RelocStats {
    pub blocks: u32,
    /// Fixups in the table, whether or not the image moved.
    pub entries: u32,
    /// How far the image moved from its preferred base.
    pub delta: i64,
}

/// Walks the relocation table of the mapped `image` and, when `base` differs from the preferred
/// base, applies each fixup.
pub fn apply(pe: &Pe, image: &mut [u8], base: u64) -> Result<RelocStats, Error> {
    let delta = base.wrapping_sub(pe.image_base);
    let mut stats = RelocStats { delta: delta as i64, ..RelocStats::default() };
    if delta != 0 && !pe.relocatable() {
        return Err(Error::NotRelocatable);
    }
    let Some((dir, size)) = pe.dir(Dir::BaseReloc) else { return Ok(stats) };
    let end = dir.checked_add(size).ok_or(Error::Malformed("relocation directory"))?;
    let mut block = dir;
    while block < end {
        let page = read_u32(image, block).ok_or(Error::Truncated("relocation block"))?;
        let len = read_u32(image, block + 4).ok_or(Error::Truncated("relocation block"))?;
        if len < 8 || len % 2 != 0 || block.checked_add(len).is_none_or(|e| e > end) {
            return Err(Error::Malformed("relocation block size"));
        }
        for at in (block + 8..block + len).step_by(2) {
            let e = read_u16(image, at).ok_or(Error::Truncated("relocation entry"))?;
            let target = page.checked_add(u32::from(e & 0xfff)).ok_or(Error::Malformed("relocation target"))?;
            let fixed = match e >> 12 {
                ABSOLUTE => continue,
                DIR64 => {
                    let v = read_u64(image, target).ok_or(Error::Truncated("relocation target"))?;
                    (delta == 0).then_some(()).or_else(|| write_u64(image, target, v.wrapping_add(delta)))
                }
                HIGHLOW => {
                    let v = read_u32(image, target).ok_or(Error::Truncated("relocation target"))?;
                    (delta == 0).then_some(()).or_else(|| write_u32(image, target, v.wrapping_add(delta as u32)))
                }
                other => return Err(Error::UnknownRelocation(other)),
            };
            fixed.ok_or(Error::Truncated("relocation target"))?;
            stats.entries += 1;
        }
        stats.blocks += 1;
        block += len;
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testpe::Builder;

    fn mapped() -> (Pe, Vec<u8>) {
        let file = Builder::sample().build();
        let pe = Pe::parse(&file).unwrap();
        let mut image = vec![0; pe.size_of_image as usize];
        pe.map_into(&file, &mut image).unwrap();
        (pe, image)
    }

    #[test]
    fn at_the_preferred_base_nothing_changes() {
        let (pe, mut image) = mapped();
        let before = image.clone();
        let s = apply(&pe, &mut image, pe.image_base).unwrap();
        assert_eq!((s.blocks, s.entries, s.delta), (2, 6, 0));
        assert_eq!(image, before);
    }

    #[test]
    fn moving_down_and_back_up_restores_the_image() {
        let (pe, mut image) = mapped();
        let before = image.clone();
        let low = pe.image_base - 0x4000_0000;
        assert_eq!(apply(&pe, &mut image, low).unwrap().delta, -0x4000_0000);
        assert_eq!(read_u64(&image, 0x2000), Some(low + 0x1010));
        let mut back = pe.clone();
        back.image_base = low;
        apply(&back, &mut image, pe.image_base).unwrap();
        assert_eq!(image, before);
    }
}
