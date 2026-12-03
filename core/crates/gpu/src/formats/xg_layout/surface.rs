// Ported from TuxBox (https://github.com/brcly/TuxBox) at c1139ab, `runtime/xg/src/computer.rs`, `xg/src/addressing.rs` and `xg/src/lib.rs`,
// licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0).
// Changed for XSEmu on 2026-12-03: HRESULTs and paths for the Core; the computer's description
// rules, addressing and layout gathered into `Surface`, which returns values instead of writing
// title pointers, with the hardware version as `Hardware`.
// Part of XSEmu, GPL-3.0-or-later; see THIRD_PARTY.md.
//! A whole texture as the console's XG computes it: its planes (the data, and the metadata or
//! depth and stencil planes it carries), the layout it reports, and where each element sits.
//! [`Surface::from_desc`] applies `XGCreateTextureComputer`'s rules to an `XG_RESOURCE_DESC`.
use super::*;

#[cfg(test)]
#[path = "tests/surface.rs"]
mod tests;

/// The `XG_HARDWARE_VERSION` layouts are computed for: the two profiles checked against the
/// console's library. Their bank rotations and metadata tiles differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hardware {
    /// Version 3.
    Version3,
    /// Version 4, Lockhart: Series S, the Core's console.
    Lockhart,
}

impl Hardware {
    /// The profile of `XG_HARDWARE_VERSION` `version`; none for a version without checked layouts.
    #[must_use]
    pub fn from_version(version: u32) -> Option<Self> {
        match version {
            3 => Some(Self::Version3),
            4 => Some(Self::Lockhart),
            _ => None,
        }
    }
}

/// An element's place: a byte offset from the start of the resource and, for metadata planes
/// that pack several elements in a byte, the bit inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Element {
    pub offset: u64,
    pub bit: u32,
}

/// The element a byte offset falls in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Coordinate {
    pub plane: u32,
    pub mip: u32,
    pub x: u64,
    pub y: u32,
    /// The array slice, or the depth slice of a volume.
    pub slice: u32,
    pub sample: u32,
}

/// One texture's layout and addressing. `dimension` is XG's: 2 for 1D, 3 for 2D, 4 for 3D.
#[derive(Clone, Copy)]
pub struct Surface {
    pub(crate) plane: Plane,
    pub(crate) dimension: u32,
    /// 0 none, 1 the colour mask plane, 2 the DCC plane.
    pub(crate) color_metadata: u8,
    pub(crate) flags: u32,
    pub(crate) depth_stencil: Option<DepthStencil>,
    pub(crate) version_four: bool,
}

/// Xbox's default 2D color layout, the supported 4 KiB swizzle. Neither UAV
/// access nor disabled color metadata alters it, including for block-compressed
/// textures; a UAV-only surface larger than one bank is placed before this.
fn color_4k(desc: &Desc) -> Result<Plane, i32> {
    let mut tiled = *desc;
    tiled.layout = 261;
    tiled.flags &= !0x0030_0004;
    let mut plane = Plane::compute(&tiled)?;
    if desc.flags & 0x4 != 0 {
        plane.select_uav_x();
    }
    Ok(plane)
}

impl Surface {
    /// A surface of one placed plane with its metadata `kind` (0 none, 1 colour mask, 2 DCC).
    #[must_use]
    pub fn new(mut plane: Plane, dimension: u32, color_metadata: u8, flags: u32, hardware: Hardware) -> Self {
        let version_four = hardware == Hardware::Lockhart;
        if version_four {
            plane.select_version_four();
        }
        Self { plane, dimension, color_metadata, flags, depth_stencil: None, version_four }
    }

    /// The surface `XGCreateTextureComputer` makes for `desc`.
    ///
    /// # Errors
    ///
    /// `E_NOTIMPL` for a description family not checked against the console's library (depth
    /// targets under Lockhart among them), `E_INVALIDARG` for one the console refuses.
    pub fn from_desc(desc: &Desc, hardware: Hardware) -> Result<Self, i32> {
        if DepthStencil::supports_flags(desc.flags) {
            if hardware == Hardware::Lockhart {
                return Err(E_NOTIMPL);
            }
            let depth = DepthStencil::compute(desc)?;
            let mut surface = Self::new(depth.data_plane(false), 3, 0, desc.flags, hardware);
            surface.depth_stencil = Some(depth);
            return Ok(surface);
        }
        let (plane, dimension) = match desc.dimension {
            2 if matches!(desc.alignment, 0 | 256 | 4096 | 65536)
                && desc.flags & !0x300004 == 0
                && desc.samples == 1
                && desc.quality == 0
                && desc.height == 1
                && matches!(desc.layout, 0 | 256) =>
            {
                let mut linear = *desc;
                linear.dimension = 3;
                linear.alignment = 0;
                linear.flags = 0;
                linear.layout = 256;
                if (70..=84).contains(&desc.format) || (94..=99).contains(&desc.format) {
                    return Err(E_INVALIDARG);
                }
                (Plane::compute(&linear)?, 2)
            }
            4 => {
                let allowed_flags = if desc.layout == 261 && !matches!(desc.format, 70..=84 | 94..=99) { 0x300005 } else { 0x300004 };
                if !(desc.alignment == 0 || (desc.layout == 261 && desc.alignment == 4096))
                    || desc.flags & !allowed_flags != 0
                    || desc.samples != 1
                    || desc.quality != 0
                {
                    return Err(E_NOTIMPL);
                }
                let Ok(width) = u32::try_from(desc.width) else { return Err(E_NOTIMPL) };
                let swizzle = match desc.layout {
                    256 => 0,
                    261 => 5,
                    _ => return Err(E_NOTIMPL),
                };
                (Plane::compute_volume(width, desc.height, u32::from(desc.slices), u32::from(desc.mips), desc.format, swizzle)?, 4)
            }
            3 if matches!(desc.layout, 257 | 258) => (Plane::compute_microtile(desc)?, 3),
            3 if matches!(desc.layout, 265 | 266 | 273 | 274) => (Plane::compute_sparse_64k(desc)?, 3),
            3 if desc.layout == 0 && uav_64k(desc) => {
                let placed = if desc.mips > 1 { Plane::compute_64k_mips(desc) } else { Plane::compute_64k_color(desc) };
                // A shape the 64 KiB profiles cannot hold keeps the 4 KiB placement.
                (placed.or_else(|_| color_4k(desc))?, 3)
            }
            3 if desc.layout == 0
                && desc.mips > 1
                && matches!(desc.flags, 1 | 5 | 0x100001 | 0x100005 | 0x200001 | 0x200005 | 0x300001 | 0x300005)
                && matches!(desc.format, 1..=4 | 9..=18 | 23..=39 | 41..=43 | 48..=54 | 56..=65 | 87 | 88 | 90..=93) =>
            {
                (Plane::compute_64k_mips(desc)?, 3)
            }
            3 if desc.layout == 0
                && matches!(desc.flags, 1 | 5 | 0x100001 | 0x100005 | 0x200001 | 0x200005 | 0x300001 | 0x300005 | 0xc00001 | 0xc00005)
                && matches!(desc.format, 1..=4 | 9..=18 | 23..=39 | 41..=43 | 48..=54 | 56..=65 | 87 | 88 | 90..=93) =>
            {
                (Plane::compute_64k_color(desc)?, 3)
            }
            3 if matches!(desc.layout, 0 | 261) => (color_4k(desc)?, 3),
            _ => (Plane::compute(desc)?, 3),
        };
        let color_metadata = if desc.mips > 1 {
            0
        } else if matches!(desc.flags, 0xc00001 | 0xc00005) {
            2
        } else if matches!(desc.flags, 1 | 5) && dimension == 3 && desc.layout == 0 && plane.element_bytes() <= 8 {
            1
        } else {
            0
        };
        Ok(Self::new(plane, dimension, color_metadata, desc.flags, hardware))
    }

    /// The data plane: the colour plane, or the depth plane of a depth target.
    #[must_use]
    pub fn plane(&self) -> &Plane {
        &self.plane
    }

    /// XG's resource dimension: 2 for 1D, 3 for 2D, 4 for 3D.
    #[must_use]
    pub fn dimension(&self) -> u32 {
        self.dimension
    }

    /// The depth and stencil planes of a depth target.
    #[must_use]
    pub fn depth_stencil(&self) -> Option<&DepthStencil> {
        self.depth_stencil.as_ref()
    }

    /// Bytes of the whole resource, every plane included.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.depth_stencil.map_or_else(|| self.plane.size + self.plane.color_metadata_size(self.color_metadata), DepthStencil::size)
    }

    /// The resource's base alignment in bytes.
    #[must_use]
    pub fn alignment(&self) -> u64 {
        self.plane.alignment
    }

    /// Byte offset of mip `level` of `plane` from the start of the resource.
    #[must_use]
    pub fn mip_offset(&self, plane: u32, level: u32) -> Option<u64> {
        if let Some(depth) = self.depth_stencil {
            return if level == 0 { depth.base(plane) } else { None };
        }
        match plane {
            0 => self.plane.mip_offset(level),
            1 if self.color_metadata != 0 && level == 0 => Some(self.plane.size),
            _ => None,
        }
    }

    /// The whole `XG_RESOURCE_LAYOUT`: every plane, inactive planes and reserved fields zero.
    #[must_use]
    pub fn layout(&self) -> Layout {
        let mut layout = Layout::of_plane(self.plane, self.dimension);
        if let Some(depth) = self.depth_stencil {
            depth.write_planes(&mut layout);
        } else if self.color_metadata != 0 {
            layout.append_color_metadata(self.color_metadata);
        }
        layout
    }

    /// The swizzle pattern of `plane`; only the data plane of a colour surface has one here.
    ///
    /// # Errors
    ///
    /// `E_INVALIDARG` for another plane or a depth target, `E_NOTIMPL` for a mode without a
    /// checked pattern.
    pub fn swizzle_pattern(&self, plane: u32) -> Result<SwizzlePatternInfo, i32> {
        if plane != 0 || self.depth_stencil.is_some() {
            return Err(E_INVALIDARG);
        }
        self.plane.swizzle_pattern_info(self.dimension).ok_or(E_NOTIMPL)
    }

    /// Where element `(x, y)` of `slice` (or depth slice, in a volume), mip `mip` and sample
    /// `sample` of `plane` sits; none outside the surface.
    #[must_use]
    pub fn element_offset(&self, plane: u32, mip: u32, x: u64, y: u32, slice: u32, sample: u32) -> Option<Element> {
        if let Some(depth) = self.depth_stencil {
            let (sample_offset, address) = depth.query_sample(plane, sample).zip(depth.offset(plane, x, y, slice))?;
            if mip != 0 {
                return None;
            }
            return Some(Element { offset: address + sample_offset, bit: 0 });
        }
        let color_samples = self.plane.color_samples();
        if color_samples > 1 {
            if sample >= color_samples {
                return None;
            }
            return if plane == 0 && mip == 0 {
                self.plane.color_sample_offset(slice, x, y, sample).map(|offset| Element { offset, bit: 0 })
            } else {
                None
            };
        }
        if plane == 1 && self.color_metadata != 0 && sample == 0 && mip == 0 && slice < self.plane.array_size() {
            if x >= 16384 || y >= 16384 {
                return None;
            }
            let (xb, yb): (&[u64], &[u64]) = if self.version_four {
                match (self.color_metadata, self.plane.element_bytes()) {
                    (1, _) => {
                        (&[0, 0, 0, 4, 0x1000, 0x2010, 0x820, 0x80, 0x200, 0x4000], &[0, 0, 0, 8, 0x1800, 0x2000, 0x840, 0x100, 0x400, 0])
                    }
                    (_, 1) => (
                        &[0, 0, 0, 0, 0x1000, 0x2008, 0x810, 0x40, 0x100, 0x400],
                        &[0, 0, 0, 0, 0x1800, 0x2000, 0x820, 0x80, 0x200, 0x4000],
                    ),
                    (_, 2) => {
                        (&[0, 0, 0, 0, 0x1000, 0x2010, 0x820, 0x80, 0x200, 0x4000], &[0, 0, 0, 8, 0x1800, 0x2000, 0x840, 0x100, 0x400, 0])
                    }
                    (_, 4) => (&[0, 0, 0, 8, 0x1000, 0x2020, 0x840, 0x100, 0x400], &[0, 0, 0, 0x10, 0x1800, 0x2000, 0x880, 0x200, 0x4000]),
                    (_, 8) => (&[0, 0, 0, 0x10, 0x1000, 0x2040, 0x880, 0x200, 0x4000], &[0, 0, 8, 0x20, 0x1800, 0x2000, 0x900, 0x400, 0]),
                    (_, 16) => (&[0, 0, 8, 0x20, 0x1000, 0x2080, 0x900, 0x400], &[0, 0, 0x10, 0x40, 0x1800, 0x2000, 0xa00, 0x4000]),
                    _ => return None,
                }
            } else if self.color_metadata == 2 {
                match self.plane.element_bytes() {
                    16 => (
                        &[0, 0, 8, 0x8000, 0x1000, 0x4000, 0x2040, 0x900, 0x8400, 0],
                        &[0, 0, 0x10, 0x20, 0x1800, 0x2000, 0x4080, 0xa00, 0x8000, 0],
                    ),
                    8 => (
                        &[0, 0, 0, 0x10, 0x1000, 0x4000, 0xa000, 0x880, 0x8200, 0],
                        &[0, 0, 8, 0x20, 0x1800, 0x2000, 0x4040, 0x900, 0x8400, 0],
                    ),
                    4 => (
                        &[0, 0, 0, 8, 0x1000, 0x4000, 0xa000, 0x840, 0x8100, 0x400],
                        &[0, 0, 0, 0x10, 0x1800, 0x2000, 0x4020, 0x880, 0x8200, 0],
                    ),
                    2 => (
                        &[0, 0, 0, 0, 0x1000, 0x4000, 0xa000, 0x820, 0x8080, 0x200],
                        &[0, 0, 0, 8, 0x1800, 0x2000, 0x4010, 0x840, 0x8100, 0x400],
                    ),
                    1 => (
                        &[0, 0, 0, 0, 0x1000, 0x4000, 0xa000, 0x810, 0x8040, 0x100, 0x400],
                        &[0, 0, 0, 0, 0x1800, 0x2000, 0x4008, 0x820, 0x8080, 0x200, 0],
                    ),
                    _ => return None,
                }
            } else {
                (&[0, 0, 0, 4, 0x1000, 0x4000, 0xa000, 0x820, 0x80, 0x200], &[0, 0, 0, 8, 0x1800, 0x2000, 0xc010, 0x840, 0x100, 0x400])
            };
            let mut bits = 0u64;
            for i in 0..xb.len() {
                if x & (1 << i) != 0 {
                    bits ^= xb[i];
                }
                if y & (1 << i) != 0 {
                    bits ^= yb[i];
                }
            }
            let (tw, th, block_bytes) = self.plane.metadata_block(self.color_metadata);
            let (width, height, _) = self.plane.image_extent();
            let stride = u64::from(width.div_ceil(tw));
            let block_bits = block_bytes * 8;
            bits += (u64::from(y / th) * stride + x / u64::from(tw)) * block_bits;
            let wide = self.color_metadata == 2 && !self.version_four;
            if slice & 1 != 0 {
                bits ^= if wide { 0x4000 } else { 0x2000 };
            }
            if slice & 2 != 0 {
                bits ^= if wide { 0x2000 } else { 0x1000 };
            }
            if slice & 4 != 0 && wide {
                bits ^= 0x1000;
            }
            bits += u64::from(slice) * stride * u64::from(height.div_ceil(th)) * block_bits;
            return Some(Element { offset: bits / 8, bit: (bits % 8) as u32 });
        }
        if plane != 0 || sample != 0 {
            return None;
        }
        let offset = if self.dimension == 4 {
            self.plane.element_offset_in_volume(slice, mip, x, y)
        } else {
            self.plane.element_offset_for_hardware(slice, mip, x, y, self.version_four)
        };
        offset.map(|offset| Element { offset, bit: 0 })
    }

    /// The address table of the first `width` x `rows` elements of mip `mip` in `slice` of the
    /// data plane, under this surface's hardware version; none for multisampled colour or out of
    /// range. Each entry agrees with [`Surface::element_offset`].
    #[must_use]
    pub fn mip_addresses(&self, slice: u32, mip: u32, width: u32, rows: u32) -> Option<MipAddresses> {
        if self.depth_stencil.is_some() || self.dimension == 4 {
            return None;
        }
        self.plane.mip_addresses(slice, mip, width, rows, self.version_four)
    }

    /// The element whose bytes hold `offset`, as the console answers: in a linear surface, or the
    /// HTILE of a depth target as one element; none in a tiled surface or padding.
    #[must_use]
    pub fn coordinate(&self, offset: u64) -> Option<Coordinate> {
        // HTILE is resolved as a single metadata subresource by the driver.
        let (mip, x, y, slice) = if self.depth_stencil.is_some_and(|d| offset < d.htile_bytes()) {
            (0, 0, 0, 0)
        } else {
            self.plane.linear_coordinate(offset)?
        };
        Some(Coordinate { plane: 0, mip, x, y, slice, sample: 0 })
    }
}
