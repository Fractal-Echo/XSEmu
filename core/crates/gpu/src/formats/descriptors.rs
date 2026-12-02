//! RDNA2 (GFX10.3) resource descriptors: the bytes a console shader reads to reach a buffer (V#,
//! 16 bytes), an image (T#, 32 bytes) or a sampler (S#, 16 bytes). Console descriptor heaps hold
//! them as they are, and titles write, copy and patch them themselves, so the Core writes and reads
//! the same bytes.
//!
//! Field layouts and the plausibility rules follow AME (`src/xbox/d3d12/device.cpp`,
//! `descriptors.cpp`, `d3d12x_internal.hpp`; public domain, see THIRD_PARTY.md), checked against
//! the field lists of AMD's RDNA2 ISA guide and Mesa's `gfx10-rsrc.json`.
//!
//! A T# carries its resource's swizzle mode. The Core lays every resource out the host's way for
//! now, so the views it writes use [`SW_LINEAR`]; the console's tiled layouts arrive with their
//! tiling code in `formats/`.

/// Where one of a view's components comes from (SQ_SEL): a constant or a memory component.
pub type DstSel = [u8; 4];
pub const SEL_0: u8 = 0;
pub const SEL_1: u8 = 1;
pub const SEL_X: u8 = 4;
pub const SEL_Y: u8 = 5;
pub const SEL_Z: u8 = 6;
pub const SEL_W: u8 = 7;
pub const IDENTITY: DstSel = [SEL_X, SEL_Y, SEL_Z, SEL_W];

fn bits(v: u32, lo: u32, count: u32) -> u32 {
    (v >> lo) & ((1 << count) - 1)
}

fn dst_sel_bits(s: DstSel) -> u32 {
    s.iter().enumerate().fold(0, |w, (i, &c)| w | (u32::from(c) & 7) << (3 * i))
}

fn dst_sel_of(w: u32) -> DstSel {
    std::array::from_fn(|i| bits(w, 3 * i as u32, 3) as u8)
}

/// Selects 2 and 3 are reserved; a descriptor using them is not one.
fn valid_dst_sel(w: u32) -> bool {
    (0..4).all(|i| !matches!(bits(w, 3 * i, 3), 2 | 3))
}

/// The lowest address a real descriptor points at: the first 64 KiB are never mapped.
const LOWEST_ADDRESS: u64 = 0x10000;

/// What a buffer access past the end does, and how `records` counts (OOB_SELECT).
pub const OOB_STRUCTURED_WITH_OFFSET: u32 = 0;
pub const OOB_STRUCTURED: u32 = 1;
pub const OOB_DISABLED: u32 = 2;
/// `records` counts bytes.
pub const OOB_RAW: u32 = 3;

/// A buffer descriptor (V#), SQ_BUF_RSRC_WORD0..3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferDescriptor {
    /// 48 bits.
    pub address: u64,
    /// Bytes per record, 14 bits; 0 for a raw buffer.
    pub stride: u32,
    pub records: u32,
    pub dst_sel: DstSel,
    /// The GFX10 buffer format, 7 bits; 0 for raw and structured buffers.
    pub format: u32,
    pub resource_level: bool,
    pub oob: u32,
}

impl BufferDescriptor {
    pub const BYTES: usize = 16;

    /// `bytes` of raw memory (byte address buffers); larger than 4 GiB is clamped.
    pub fn raw(address: u64, bytes: u64) -> BufferDescriptor {
        BufferDescriptor {
            address,
            stride: 0,
            records: bytes.min(u64::from(u32::MAX)) as u32,
            dst_sel: IDENTITY,
            format: 0,
            resource_level: true,
            oob: OOB_RAW,
        }
    }

    /// `count` records of `stride` bytes, read as the shader declares them (structured buffers);
    /// `format` non-zero makes them typed.
    pub fn strided(address: u64, count: u32, stride: u32, format: u32) -> BufferDescriptor {
        let oob = if stride == 0 { OOB_RAW } else { OOB_STRUCTURED };
        BufferDescriptor { address, stride, records: count, dst_sel: IDENTITY, format, resource_level: true, oob }
    }

    /// The buffer's size in bytes.
    pub fn size(&self) -> u64 {
        if self.stride == 0 || self.oob == OOB_RAW { u64::from(self.records) } else { u64::from(self.records) * u64::from(self.stride) }
    }

    pub fn encode(&self) -> [u32; 4] {
        [
            self.address as u32,
            ((self.address >> 32) as u32 & 0xffff) | (self.stride & 0x3fff) << 16,
            self.records,
            dst_sel_bits(self.dst_sel) | (self.format & 0x7f) << 12 | u32::from(self.resource_level) << 24 | (self.oob & 3) << 28,
        ]
    }

    pub fn decode(d: &[u32; 4]) -> BufferDescriptor {
        BufferDescriptor {
            address: u64::from(d[0]) | u64::from(bits(d[1], 0, 16)) << 32,
            stride: bits(d[1], 16, 14),
            records: d[2],
            dst_sel: dst_sel_of(d[3]),
            format: bits(d[3], 12, 7),
            resource_level: bits(d[3], 24, 1) != 0,
            oob: bits(d[3], 28, 2),
        }
    }

    /// The V# in `d` if it looks like one: type 0, valid selects and format, and a sane range.
    /// Heaps mix descriptor kinds and titles leave junk in free slots, so a scan checks first.
    pub fn plausible(d: &[u32; 4]) -> Option<BufferDescriptor> {
        const MAX_BYTES: u64 = 16 << 30;
        if d[3] >> 30 != 0 || d[3] & 0x7ffff == 0 || !valid_dst_sel(d[3]) || bits(d[3], 12, 7) > 77 {
            return None;
        }
        let b = BufferDescriptor::decode(d);
        let size = b.size();
        (b.address >= LOWEST_ADDRESS && size != 0 && size <= MAX_BYTES).then_some(b)
    }
}

/// A constant buffer view as the console writes it: a V# over `size` bytes (rounded up to 16) at
/// `location`, 16-byte records. These two qwords are what a retail title's inlined
/// `CreateConstantBufferView` writes, so the Core writes the same.
pub fn constant_buffer(location: u64, size: u32) -> [u64; 2] {
    [location.wrapping_add(0x0010_0000_0000_0000), ((u64::from(size) + 15) >> 4) + 0x0002_403c_0000_0000]
}

/// An image descriptor's TYPE (SQ_RSRC_IMG_*).
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageType {
    D1 = 8,
    D2 = 9,
    D3 = 10,
    Cube = 11,
    D1Array = 12,
    D2Array = 13,
    D2Msaa = 14,
    D2MsaaArray = 15,
}

impl ImageType {
    pub fn from_bits(v: u32) -> Option<ImageType> {
        Some(match v {
            8 => ImageType::D1,
            9 => ImageType::D2,
            10 => ImageType::D3,
            11 => ImageType::Cube,
            12 => ImageType::D1Array,
            13 => ImageType::D2Array,
            14 => ImageType::D2Msaa,
            15 => ImageType::D2MsaaArray,
            _ => return None,
        })
    }

    pub fn is_msaa(self) -> bool {
        matches!(self, ImageType::D2Msaa | ImageType::D2MsaaArray)
    }

    /// Whether `depth` is the view's last slice (cube faces count as slices) rather than a volume's.
    pub fn is_layered(self) -> bool {
        matches!(self, ImageType::D1Array | ImageType::D2Array | ImageType::D2MsaaArray | ImageType::Cube)
    }
}

/// The linear swizzle mode: rows one after another.
pub const SW_LINEAR: u32 = 0;

/// RDNA2's swizzle modes: linear, the 256 B, 4 KiB and 64 KiB families, and the 64 KiB _T, 4 KiB _X
/// and 64 KiB _X families. 12-15 and 28-31 (the variable modes) aren't used.
pub fn is_valid_swizzle_mode(sw_mode: u32) -> bool {
    sw_mode <= 11 || (16..=27).contains(&sw_mode)
}

/// The base alignment of a swizzle mode's block: the address bits below it can carry a pipe and
/// bank XOR rather than address.
fn swizzle_alignment(sw_mode: u32) -> u64 {
    match sw_mode & 0x1f {
        0..=3 => 256,
        4..=7 | 20..=23 => 4096,
        12..=15 | 28..=31 => 512 << 10,
        _ => 64 << 10,
    }
}

/// The mip count of a full chain for an image this size.
pub fn max_mip_levels(width: u32, height: u32, depth: u32) -> u32 {
    32 - width.max(height).max(depth).max(1).leading_zeros()
}

/// An image descriptor (T#), SQ_IMG_RSRC_WORD0..7. Words 6 and 7 (compression metadata) are zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureDescriptor {
    /// 256-byte aligned, 48 bits.
    pub address: u64,
    /// The lowest LOD sampled, unsigned 4.8 fixed point.
    pub min_lod: u32,
    /// The GFX10 image format, 9 bits.
    pub format: u32,
    /// 1 to 16384.
    pub width: u32,
    pub height: u32,
    pub dst_sel: DstSel,
    pub base_level: u32,
    /// The view's last mip; for MSAA, log2 of the sample count.
    pub last_level: u32,
    pub sw_mode: u32,
    pub kind: ImageType,
    /// A volume's depth - 1, or the view's last slice.
    pub depth: u32,
    pub base_array: u32,
    /// The resource's mip count - 1.
    pub max_mip: u32,
    /// A volume bound for writes (ARRAY_PITCH 1): \`base_array\` and \`depth\` are then its first
    /// and last slice at the bound mip, rather than the whole volume at mip 0.
    pub uav_3d: bool,
}

impl TextureDescriptor {
    pub const BYTES: usize = 32;

    pub fn encode(&self) -> [u32; 8] {
        let (w, h) = (self.width.max(1) - 1, self.height.max(1) - 1);
        [
            (self.address >> 8) as u32,
            ((self.address >> 40) as u32 & 0xff) | (self.min_lod & 0xfff) << 8 | (self.format & 0x1ff) << 20 | (w & 3) << 30,
            ((w >> 2) & 0xfff) | (h & 0x3fff) << 14 | 1 << 31,
            dst_sel_bits(self.dst_sel)
                | (self.base_level & 0xf) << 12
                | (self.last_level & 0xf) << 16
                | (self.sw_mode & 0x1f) << 20
                | (self.kind as u32) << 28,
            (self.depth & 0x1fff) | (self.base_array & 0x1fff) << 16,
            u32::from(self.uav_3d) | (self.max_mip & 0xf) << 4 | 4 << 20,
            0,
            0,
        ]
    }

    /// The T# in `d`; none when its type isn't an image type.
    pub fn decode(d: &[u32; 8]) -> Option<TextureDescriptor> {
        let kind = ImageType::from_bits(bits(d[3], 28, 4))?;
        let sw_mode = bits(d[3], 20, 5);
        let address = (u64::from(d[0]) << 8 | u64::from(bits(d[1], 0, 8)) << 40) & !(swizzle_alignment(sw_mode) - 1);
        Some(TextureDescriptor {
            address,
            min_lod: bits(d[1], 8, 12),
            format: bits(d[1], 20, 9),
            width: (bits(d[1], 30, 2) | bits(d[2], 0, 12) << 2) + 1,
            height: bits(d[2], 14, 14) + 1,
            dst_sel: dst_sel_of(d[3]),
            base_level: bits(d[3], 12, 4),
            last_level: bits(d[3], 16, 4),
            sw_mode,
            kind,
            depth: bits(d[4], 0, 13),
            base_array: bits(d[4], 16, 13),
            max_mip: bits(d[5], 4, 4),
            uav_3d: bits(d[5], 0, 4) == 1,
        })
    }

    /// The T# in `d` if it looks like one a driver wrote: an image type, valid selects, a known
    /// format and swizzle mode, sizes and mips that fit together.
    pub fn plausible(d: &[u32; 8]) -> Option<TextureDescriptor> {
        if d[3] >> 28 < ImageType::D1 as u32 || !valid_dst_sel(d[3]) || d[7] & 0xff00_0000 != 0 || d[2] & (3 << 12 | 3 << 28) != 0 {
            return None;
        }
        let t = TextureDescriptor::decode(d)?;
        if t.address < LOWEST_ADDRESS || !super::dxgi::is_known_image_format(t.format) || !is_valid_swizzle_mode(t.sw_mode) {
            return None;
        }
        let ok = match t.kind {
            ImageType::D1 | ImageType::D1Array => {
                let dxgi = super::dxgi::dxgi_for_gfx10(t.format);
                let compressed = super::dxgi::format(dxgi).is_some_and(|f| f.flags & super::dxgi::BLOCK_COMPRESSED != 0);
                t.height == 1 && !compressed
            }
            ImageType::D3 => t.width <= 2048 && t.height <= 2048 && t.depth < 2048,
            ImageType::Cube => t.width == t.height,
            _ => true,
        };
        let slices = !t.kind.is_layered() || (t.depth < 8192 && t.base_array <= t.depth);
        let mips = if t.kind.is_msaa() {
            t.last_level <= 4 && t.max_mip == 0
        } else {
            let depth = if t.kind == ImageType::D3 { t.depth + 1 } else { 1 };
            t.max_mip < max_mip_levels(t.width, t.height, depth) && t.base_level <= t.last_level && t.last_level <= t.max_mip
        };
        (ok && slices && mips).then_some(t)
    }
}

/// SQ_TEX_CLAMP: what a coordinate outside 0..1 reads.
pub const CLAMP_WRAP: u32 = 0;
pub const CLAMP_MIRROR: u32 = 1;
pub const CLAMP_LAST_TEXEL: u32 = 2;
pub const CLAMP_MIRROR_ONCE_LAST_TEXEL: u32 = 3;
pub const CLAMP_HALF_BORDER: u32 = 4;
pub const CLAMP_MIRROR_ONCE_HALF_BORDER: u32 = 5;
pub const CLAMP_BORDER: u32 = 6;
pub const CLAMP_MIRROR_ONCE_BORDER: u32 = 7;

/// SQ_TEX_XY_FILTER.
pub const XY_POINT: u32 = 0;
pub const XY_BILINEAR: u32 = 1;
pub const XY_ANISO_POINT: u32 = 2;
pub const XY_ANISO_BILINEAR: u32 = 3;

/// SQ_TEX_MIP_FILTER.
pub const MIP_NONE: u32 = 0;
pub const MIP_POINT: u32 = 1;
pub const MIP_LINEAR: u32 = 2;

/// FILTER_MODE: blend the taps, or take their minimum or maximum.
pub const FILTER_BLEND: u32 = 0;
pub const FILTER_MIN: u32 = 1;
pub const FILTER_MAX: u32 = 2;

/// BORDER_COLOR_TYPE; `BORDER_TABLE` reads entry `border_color_ptr` of the heap's border table.
pub const BORDER_TRANSPARENT_BLACK: u32 = 0;
pub const BORDER_OPAQUE_BLACK: u32 = 1;
pub const BORDER_OPAQUE_WHITE: u32 = 2;
pub const BORDER_TABLE: u32 = 3;

/// A sampler descriptor (S#), SQ_IMG_SAMP_WORD0..3.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SamplerDescriptor {
    /// U, V, W: `CLAMP_*`.
    pub clamp: [u32; 3],
    /// log2 of the anisotropy, 0 to 4.
    pub max_aniso_ratio: u32,
    /// The comparison `sample_c` makes (never, less, equal, less-equal, greater, not-equal,
    /// greater-equal, always).
    pub depth_compare: u32,
    pub force_unnormalized: bool,
    pub aniso_threshold: u32,
    pub aniso_bias: u32,
    pub filter_mode: u32,
    /// Unsigned 4.8 fixed point.
    pub min_lod: u32,
    pub max_lod: u32,
    pub perf_mip: u32,
    pub perf_z: u32,
    /// Signed 6.8 fixed point, -32 to 32.
    pub lod_bias: i32,
    pub lod_bias_secondary: u32,
    pub xy_mag: u32,
    pub xy_min: u32,
    pub z_filter: u32,
    pub mip_filter: u32,
    pub aniso_override: bool,
    pub border_color_ptr: u32,
    pub border_color_type: u32,
}

impl SamplerDescriptor {
    pub const BYTES: usize = 16;

    pub fn encode(&self) -> [u32; 4] {
        let [u, v, w] = self.clamp;
        [
            (u & 7)
                | (v & 7) << 3
                | (w & 7) << 6
                | (self.max_aniso_ratio & 7) << 9
                | (self.depth_compare & 7) << 12
                | u32::from(self.force_unnormalized) << 15
                | (self.aniso_threshold & 7) << 16
                | (self.aniso_bias & 0x3f) << 21
                | (self.filter_mode & 3) << 29,
            (self.min_lod & 0xfff) | (self.max_lod & 0xfff) << 12 | (self.perf_mip & 0xf) << 24 | (self.perf_z & 0xf) << 28,
            (self.lod_bias as u32 & 0x3fff)
                | (self.lod_bias_secondary & 0x3f) << 14
                | (self.xy_mag & 3) << 20
                | (self.xy_min & 3) << 22
                | (self.z_filter & 3) << 24
                | (self.mip_filter & 3) << 26
                | u32::from(self.aniso_override) << 29,
            (self.border_color_ptr & 0xfff) | (self.border_color_type & 3) << 30,
        ]
    }

    pub fn decode(d: &[u32; 4]) -> SamplerDescriptor {
        SamplerDescriptor {
            clamp: [bits(d[0], 0, 3), bits(d[0], 3, 3), bits(d[0], 6, 3)],
            max_aniso_ratio: bits(d[0], 9, 3),
            depth_compare: bits(d[0], 12, 3),
            force_unnormalized: bits(d[0], 15, 1) != 0,
            aniso_threshold: bits(d[0], 16, 3),
            aniso_bias: bits(d[0], 21, 6),
            filter_mode: bits(d[0], 29, 2),
            min_lod: bits(d[1], 0, 12),
            max_lod: bits(d[1], 12, 12),
            perf_mip: bits(d[1], 24, 4),
            perf_z: bits(d[1], 28, 4),
            lod_bias: ((bits(d[2], 0, 14) << 18) as i32) >> 18,
            lod_bias_secondary: bits(d[2], 14, 6),
            xy_mag: bits(d[2], 20, 2),
            xy_min: bits(d[2], 22, 2),
            z_filter: bits(d[2], 24, 2),
            mip_filter: bits(d[2], 26, 2),
            aniso_override: bits(d[2], 29, 1) != 0,
            border_color_ptr: bits(d[3], 0, 12),
            border_color_type: bits(d[3], 30, 2),
        }
    }

    /// The S# in `d` if the console's driver could have written it: the bits it always leaves
    /// clear are clear and the anisotropy is at most 16x.
    pub fn plausible(d: &[u32; 4]) -> Option<SamplerDescriptor> {
        let ok = d[0] & 1 << 31 == 0 && bits(d[0], 9, 3) <= 4 && d[2] & 0xc000_0000 == 0 && d[3] & 0x3fff_f000 == 0;
        ok.then(|| SamplerDescriptor::decode(d))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_constant_buffer_view_is_the_consoles_two_qwords() {
        let q = constant_buffer(0x0000_7123_4567_8900, 300);
        assert_eq!(q, [0x0010_7123_4567_8900, 0x0002_403c_0000_0013]);
        let null = constant_buffer(0x2_0000_0000, 1);
        assert_eq!(null, [0x0010_0002_0000_0000, 0x0002_403c_0000_0001]);
        // SAFETY: two qwords read as four dwords.
        let d: [u32; 4] = unsafe { std::mem::transmute(q) };
        let b = BufferDescriptor::plausible(&d).expect("a CBV is a V#");
        assert_eq!((b.address, b.stride, b.records, b.size()), (0x7123_4567_8900, 16, 19, 304));
    }

    #[test]
    fn constant_buffer_sizes_round_up_to_records_without_a_256_rule() {
        assert_eq!(constant_buffer(0x10000, 16)[1] & 0xffff_ffff, 1);
        assert_eq!(constant_buffer(0x10000, 17)[1] & 0xffff_ffff, 2);
        assert_eq!(constant_buffer(0x10000, 100)[1] & 0xffff_ffff, 7);
        assert_eq!(constant_buffer(0x10000, 65536)[1] & 0xffff_ffff, 4096);
    }

    #[test]
    fn buffer_descriptors_round_trip() {
        let cases = [
            BufferDescriptor::raw(0x1234_5678_9a00, 0x1_0000),
            BufferDescriptor::strided(0xffff_0000_0040, 1000, 48, 0),
            BufferDescriptor::strided(0x10_0000, 64, 16, 77),
            BufferDescriptor {
                dst_sel: [SEL_Z, SEL_Y, SEL_X, SEL_1],
                resource_level: false,
                oob: OOB_DISABLED,
                ..BufferDescriptor::raw(0x10000, 4)
            },
        ];
        for b in cases {
            assert_eq!(BufferDescriptor::decode(&b.encode()), b);
            assert_eq!(BufferDescriptor::plausible(&b.encode()), Some(b));
        }
        assert_eq!(BufferDescriptor::raw(0x10000, 1 << 40).records, u32::MAX);
        assert_eq!(BufferDescriptor::strided(0x10000, 1000, 48, 0).size(), 48_000);
        assert_eq!(BufferDescriptor::raw(0x10000, 1000).size(), 1000);
    }

    #[test]
    fn buffer_plausibility_rejects_junk() {
        let good = BufferDescriptor::raw(0x10_0000, 256).encode();
        assert!(BufferDescriptor::plausible(&good).is_some());
        let with = |i: usize, v: u32| {
            let mut d = good;
            d[i] = v;
            d
        };
        assert!(BufferDescriptor::plausible(&[0; 4]).is_none(), "the null descriptor");
        assert!(BufferDescriptor::plausible(&with(3, good[3] | 1 << 30)).is_none(), "an image's type");
        assert!(BufferDescriptor::plausible(&with(3, (good[3] & !7) | 2)).is_none(), "a reserved select");
        assert!(BufferDescriptor::plausible(&with(3, (good[3] & !(0x7f << 12)) | 100 << 12)).is_none(), "no such format");
        assert!(BufferDescriptor::plausible(&with(0, 0x100)).is_none(), "an address in the first 64 KiB");
        assert!(BufferDescriptor::plausible(&with(2, 0)).is_none(), "empty");
        assert!(BufferDescriptor::plausible(&[0x3f80_0000; 4]).is_none(), "floats");
    }

    fn texture() -> TextureDescriptor {
        TextureDescriptor {
            address: 0x12_3456_7800,
            min_lod: 0x180,
            format: 56,
            width: 1920,
            height: 1080,
            dst_sel: [SEL_Z, SEL_Y, SEL_X, SEL_W],
            base_level: 1,
            last_level: 5,
            sw_mode: SW_LINEAR,
            kind: ImageType::D2Array,
            depth: 5,
            base_array: 2,
            max_mip: 10,
            uav_3d: false,
        }
    }

    #[test]
    fn texture_descriptors_round_trip() {
        let cases = [
            texture(),
            TextureDescriptor { kind: ImageType::D3, width: 256, height: 128, depth: 63, base_array: 0, max_mip: 8, ..texture() },
            TextureDescriptor {
                kind: ImageType::D3,
                width: 256,
                height: 128,
                depth: 11,
                base_array: 4,
                max_mip: 8,
                uav_3d: true,
                ..texture()
            },
            TextureDescriptor { kind: ImageType::D1, width: 16384, height: 1, max_mip: 14, last_level: 14, ..texture() },
            TextureDescriptor { kind: ImageType::Cube, width: 512, height: 512, depth: 11, base_array: 6, max_mip: 9, ..texture() },
            TextureDescriptor { kind: ImageType::D2Msaa, base_level: 0, last_level: 2, max_mip: 0, depth: 0, base_array: 0, ..texture() },
            TextureDescriptor { sw_mode: 24, address: 0x40_0000_0000, format: 169, ..texture() },
        ];
        for t in cases {
            assert_eq!(TextureDescriptor::decode(&t.encode()), Some(t), "{t:?}");
            assert_eq!(TextureDescriptor::plausible(&t.encode()), Some(t), "{t:?}");
        }
        let mut other_pitch = TextureDescriptor { kind: ImageType::D3, width: 64, height: 64, depth: 7, max_mip: 6, ..texture() }.encode();
        other_pitch[5] |= 2;
        assert!(!TextureDescriptor::decode(&other_pitch).unwrap().uav_3d, "only ARRAY_PITCH 1 is the write mode");
        for kind in 8..16 {
            assert_eq!(ImageType::from_bits(kind).map(|k| k as u32), Some(kind));
        }
    }

    #[test]
    fn a_swizzled_address_drops_its_pipe_and_bank_bits() {
        let mut d = TextureDescriptor { sw_mode: 24, address: 0x40_0000_0000, ..texture() }.encode();
        d[0] |= 0x3; // XOR bits under the 64 KiB block
        assert_eq!(TextureDescriptor::decode(&d).unwrap().address, 0x40_0000_0000);
    }

    #[test]
    fn texture_plausibility_rejects_junk() {
        let good = texture().encode();
        let with = |i: usize, v: u32| {
            let mut d = good;
            d[i] = v;
            d
        };
        assert!(TextureDescriptor::plausible(&[0; 8]).is_none(), "the null descriptor");
        assert!(TextureDescriptor::plausible(&with(3, good[3] & 0x0fff_ffff)).is_none(), "a buffer's type");
        assert!(TextureDescriptor::plausible(&with(3, (good[3] & !0x1f_00000) | 13 << 20)).is_none(), "a variable swizzle mode");
        assert!(TextureDescriptor::plausible(&with(1, (good[1] & !(0x1ff << 20)) | 300 << 20)).is_none(), "no such format");
        assert!(TextureDescriptor::plausible(&with(7, 0xff00_0000)).is_none(), "metadata bits");
        assert!(TextureDescriptor::plausible(&with(0, 0)).is_none(), "address 0");
        let cube = TextureDescriptor { kind: ImageType::Cube, width: 512, height: 256, ..texture() };
        assert!(TextureDescriptor::plausible(&cube.encode()).is_none(), "a cube that isn't square");
        let mips = TextureDescriptor { width: 4, height: 4, ..texture() };
        assert!(TextureDescriptor::plausible(&mips.encode()).is_none(), "more mips than the size has");
        let slices = TextureDescriptor { base_array: 9, ..texture() };
        assert!(TextureDescriptor::plausible(&slices.encode()).is_none(), "first slice after the last");
        assert!(TextureDescriptor::plausible(&[0x3f80_0000; 8]).is_none(), "floats");
    }

    #[test]
    fn mip_chains_cover_the_largest_side() {
        assert_eq!(max_mip_levels(1, 1, 1), 1);
        assert_eq!(max_mip_levels(1920, 1080, 1), 11);
        assert_eq!(max_mip_levels(4, 4, 256), 9);
        assert_eq!(max_mip_levels(0, 0, 0), 1);
    }

    #[test]
    fn sampler_descriptors_round_trip() {
        let s = SamplerDescriptor {
            clamp: [CLAMP_WRAP, CLAMP_MIRROR_ONCE_BORDER, CLAMP_BORDER],
            max_aniso_ratio: 4,
            depth_compare: 3,
            force_unnormalized: true,
            aniso_threshold: 2,
            aniso_bias: 5,
            filter_mode: FILTER_MAX,
            min_lod: 0x100,
            max_lod: 0xf00,
            perf_mip: 3,
            perf_z: 9,
            lod_bias: -0x1234,
            lod_bias_secondary: 7,
            xy_mag: XY_ANISO_BILINEAR,
            xy_min: XY_ANISO_POINT,
            z_filter: 1,
            mip_filter: MIP_LINEAR,
            aniso_override: true,
            border_color_ptr: 0x123,
            border_color_type: BORDER_TABLE,
        };
        assert_eq!(SamplerDescriptor::decode(&s.encode()), s);
        assert_eq!(SamplerDescriptor::plausible(&s.encode()), Some(s));
        let plain = SamplerDescriptor { lod_bias: 0x1fff, ..Default::default() };
        assert_eq!(SamplerDescriptor::decode(&plain.encode()), plain);
    }

    #[test]
    fn sampler_plausibility_rejects_junk() {
        let good = SamplerDescriptor { xy_mag: XY_BILINEAR, ..Default::default() }.encode();
        assert!(SamplerDescriptor::plausible(&good).is_some());
        assert!(SamplerDescriptor::plausible(&[good[0] | 1 << 31, good[1], good[2], good[3]]).is_none());
        assert!(SamplerDescriptor::plausible(&[good[0] | 5 << 9, good[1], good[2], good[3]]).is_none(), "32x anisotropy");
        assert!(SamplerDescriptor::plausible(&[good[0], good[1], good[2] | 1 << 31, good[3]]).is_none());
        assert!(SamplerDescriptor::plausible(&[good[0], good[1], good[2], 0x0001_0000]).is_none());
        assert!(SamplerDescriptor::plausible(&[0x3f80_0000; 4]).is_none(), "floats");
    }
}
