//! A placed texture's subresources out of the title's tiled bytes, into rows the host copies into
//! its texture: the console's layout ([`states::texture_surface`](super::states::texture_surface))
//! read through its address tables. Plain Rust.

use crate::formats::xg_layout::Surface;

/// Where one subresource goes in the host's upload buffer: its copyable footprint.
#[derive(Clone, Copy, Debug)]
pub struct Rows {
    pub mip: u32,
    pub slice: u32,
    /// Its first row's offset in the upload buffer.
    pub offset: usize,
    pub pitch: usize,
    pub rows: u32,
    /// The bytes of each row the host copies.
    pub row_bytes: usize,
}

/// Whether the Core can untile `surface`: a 2D colour texture, single-sampled. Volumes, depth and
/// multisampled textures can't yet.
pub fn supported(surface: &Surface) -> bool {
    surface.mip_addresses(0, 0, 1, 1).is_some()
}

/// Copies subresource `rows` of `surface` out of `tiled`, the whole resource from its first byte,
/// into `out`. False when the subresource isn't in the surface or a run lies outside either
/// buffer.
pub fn untile(surface: &Surface, tiled: &[u8], rows: &Rows, out: &mut [u8]) -> bool {
    let plane = surface.plane();
    let element = plane.element_bytes() as usize;
    let Some((width, height, _, _)) = plane.mip_extent(rows.mip) else { return false };
    let (width, height) = (width.min((rows.row_bytes / element) as u32), height.min(rows.rows));
    let Some(table) = surface.mip_addresses(rows.slice, rows.mip, width, height) else { return false };
    out.get_mut(rows.offset..).is_some_and(|out| table.detile(tiled, 0, out, rows.pitch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::xg_layout::Desc;
    use crate::xs::states::texture_surface;

    fn surface(width: u64, height: u32, slices: u16, mips: u16, format: u32) -> Surface {
        texture_surface(Desc {
            dimension: 3,
            alignment: 0,
            width,
            height,
            slices,
            mips,
            format,
            samples: 1,
            quality: 0,
            layout: 0,
            flags: 0,
        })
        .unwrap()
    }

    /// Every element's bytes in the tiled resource name its place, so each untiled row can be
    /// checked against the console's element addresses.
    fn untiles_every_subresource(s: &Surface) {
        let plane = s.plane();
        let element = plane.element_bytes() as usize;
        let mut tiled = vec![0u8; s.size() as usize];
        let tag = |mip: u32, slice: u32, x: u32, y: u32| (mip << 28 | slice << 24 | y << 12 | x).to_le_bytes();
        let mut subresources = Vec::new();
        let mut offset = 0;
        for slice in 0..plane.array_size() {
            for mip in 0..plane.mip_count() {
                let (w, h, _, _) = plane.mip_extent(mip).unwrap();
                for y in 0..h {
                    for x in 0..w {
                        let at = s.element_offset(0, mip, x.into(), y, slice, 0).unwrap().offset as usize;
                        tiled[at..at + 4.min(element)].copy_from_slice(&tag(mip, slice, x, y)[..4.min(element)]);
                    }
                }
                let pitch = (w as usize * element).next_multiple_of(256);
                subresources.push(Rows { mip, slice, offset, pitch, rows: h, row_bytes: w as usize * element });
                offset = (offset + pitch * h as usize).next_multiple_of(512);
            }
        }
        let mut out = vec![0u8; offset];
        for r in &subresources {
            assert!(untile(s, &tiled, r, &mut out), "{r:?}");
            let (w, h, _, _) = plane.mip_extent(r.mip).unwrap();
            for y in 0..h {
                for x in 0..w {
                    let at = r.offset + y as usize * r.pitch + x as usize * element;
                    assert_eq!(out[at..at + 4.min(element)], tag(r.mip, r.slice, x, y)[..4.min(element)], "{r:?} at ({x}, {y})");
                }
            }
        }
    }

    #[test]
    fn subresources_come_out_where_the_console_put_their_elements() {
        untiles_every_subresource(&surface(64, 64, 1, 1, 28));
        untiles_every_subresource(&surface(200, 120, 3, 0, 28));
        untiles_every_subresource(&surface(256, 256, 2, 0, 71));
        untiles_every_subresource(&surface(512, 64, 1, 4, 61));
    }

    #[test]
    fn a_subresource_outside_the_surface_or_its_buffers_is_refused() {
        let s = surface(64, 64, 1, 1, 28);
        assert!(supported(&s));
        let tiled = vec![0u8; s.size() as usize];
        let rows = Rows { mip: 0, slice: 0, offset: 0, pitch: 256, rows: 64, row_bytes: 256 };
        assert!(untile(&s, &tiled, &rows, &mut vec![0; 256 * 64]));
        assert!(!untile(&s, &tiled, &Rows { slice: 1, ..rows }, &mut vec![0; 256 * 64]));
        assert!(!untile(&s, &tiled, &Rows { mip: 1, ..rows }, &mut vec![0; 256 * 64]));
        assert!(!untile(&s, &tiled, &rows, &mut vec![0; 256 * 63]));
        assert!(!untile(&s, &tiled[..tiled.len() / 2], &rows, &mut vec![0; 256 * 64]));
        assert!(!untile(&s, &tiled, &Rows { offset: 256, ..rows }, &mut vec![0; 256 * 64]));
    }
}
