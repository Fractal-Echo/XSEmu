//! Shader-visible views: the descriptions a title passes to the device's view and sampler methods,
//! in the console's layouts (those of the PC's D3D12 for everything but the X sampler), and the
//! console descriptors made from them (`formats::descriptors`). Plain Rust, so the translation is
//! tested off Windows; the device methods write what these return at the title's handle.
//!
//! The mapping from a view to a T# or V# (which type, mips and slices, a raw, structured or typed
//! buffer) follows AME's `device.cpp` (public domain, see THIRD_PARTY.md).

use crate::formats::descriptors::{
    BufferDescriptor, CLAMP_BORDER, CLAMP_HALF_BORDER, CLAMP_LAST_TEXEL, CLAMP_MIRROR, CLAMP_MIRROR_ONCE_BORDER,
    CLAMP_MIRROR_ONCE_HALF_BORDER, CLAMP_MIRROR_ONCE_LAST_TEXEL, CLAMP_WRAP, DstSel, FILTER_BLEND, FILTER_MAX, FILTER_MIN, IDENTITY,
    ImageType, MIP_LINEAR, MIP_POINT, SEL_0, SEL_1, SamplerDescriptor, TextureDescriptor, XY_ANISO_POINT, constant_buffer, max_mip_levels,
};
use crate::formats::dxgi;

/// A CBV/SRV/UAV heap entry; a buffer view fills the first 16 bytes.
pub const VIEW_BYTES: usize = 32;

/// `D3D12_CONSTANT_BUFFER_VIEW_DESC`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CbvDesc {
    pub location: u64,
    pub size: u32,
    pub _pad: u32,
}

/// `D3D12_SHADER_RESOURCE_VIEW_DESC` (40 bytes): `view` is the union, by dimension.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SrvDesc {
    pub format: u32,
    pub dimension: u32,
    pub mapping: u32,
    pub _pad: u32,
    pub view: [u32; 6],
}

/// `D3D12_UNORDERED_ACCESS_VIEW_DESC` (40 bytes): `view` is the union, by dimension.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct UavDesc {
    pub format: u32,
    pub dimension: u32,
    pub view: [u32; 8],
}

/// `D3D12_SAMPLER_DESC` (52 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SamplerDesc {
    pub filter: u32,
    pub address: [u32; 3],
    pub mip_lod_bias: f32,
    pub max_anisotropy: u32,
    pub comparison: u32,
    pub border: [f32; 4],
    pub min_lod: f32,
    pub max_lod: f32,
}

/// `D3D12_SAMPLER_DESC2` (56 bytes): the border colour may be integers.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SamplerDesc2 {
    pub desc: SamplerDesc,
    pub flags: u32,
}

pub const SAMPLER_FLAG_UINT_BORDER_COLOR: u32 = 1;
pub const SAMPLER_FLAG_NON_NORMALIZED_COORDINATES: u32 = 2;

/// The console's own sampler description (108 bytes), with the hardware's filter fields
/// (`XY_*`, `MIP_*`, `FILTER_*`) in place of a D3D12 filter.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SamplerDescX {
    pub flags: u32,
    pub filter_mag: u32,
    pub filter_min: u32,
    pub filter_mip: u32,
    pub filter_z: u32,
    pub filter_mode: u32,
    pub address: [u32; 3],
    pub min_lod: f32,
    pub max_lod: f32,
    pub mip_lod_bias: f32,
    pub mip_lod_bias_secondary: f32,
    pub max_anisotropy: u32,
    pub anisotropy_bias: f32,
    pub anisotropy_threshold: u32,
    pub comparison: u32,
    pub border: [f32; 4],
    pub performance_mip: u32,
    pub performance_z: u32,
    pub min_mip_slope: [u32; 4],
}

const _: () = {
    assert!(size_of::<CbvDesc>() == 16);
    assert!(size_of::<SrvDesc>() == 40);
    assert!(size_of::<UavDesc>() == 40);
    assert!(size_of::<SamplerDesc>() == 52);
    assert!(size_of::<SamplerDesc2>() == 56);
    assert!(size_of::<SamplerDescX>() == 0x6c);
    assert!(std::mem::offset_of!(SamplerDescX, comparison) == 64);
};

/// `D3D12_RESOURCE_DIMENSION`.
pub const DIMENSION_BUFFER: u32 = 1;
pub const DIMENSION_TEXTURE1D: u32 = 2;
pub const DIMENSION_TEXTURE2D: u32 = 3;
pub const DIMENSION_TEXTURE3D: u32 = 4;

/// What a view needs of the resource it views: its title GPU address and its description.
#[derive(Clone, Copy, Debug)]
pub struct Viewed {
    pub address: u64,
    pub dimension: u32,
    pub width: u64,
    pub height: u32,
    pub depth_or_array: u32,
    /// 0 is a full chain.
    pub mips: u32,
    pub format: u32,
    pub samples: u32,
    /// The swizzle mode the resource is laid out in.
    pub sw_mode: u32,
}

impl Viewed {
    pub(crate) fn mips(&self) -> u32 {
        if self.mips != 0 {
            return self.mips;
        }
        let depth = if self.dimension == DIMENSION_TEXTURE3D { self.depth_or_array } else { 1 };
        max_mip_levels(self.width.min(u64::from(u32::MAX)) as u32, self.height, depth)
    }

    fn default_type(&self) -> ImageType {
        let array = self.depth_or_array > 1;
        match self.dimension {
            DIMENSION_TEXTURE3D => ImageType::D3,
            DIMENSION_TEXTURE1D if array => ImageType::D1Array,
            DIMENSION_TEXTURE1D => ImageType::D1,
            _ if self.samples > 1 && array => ImageType::D2MsaaArray,
            _ if self.samples > 1 => ImageType::D2Msaa,
            _ if array => ImageType::D2Array,
            _ => ImageType::D2,
        }
    }
}

const ALL: u32 = u32::MAX;
/// `D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING`.
const DEFAULT_MAPPING: u32 = 0x1688;

/// The part of a resource a texture view sees.
struct Range {
    kind: ImageType,
    first_mip: u32,
    mips: u32,
    first_slice: u32,
    slices: u32,
    min_lod: f32,
    /// A volume bound for writes: \`first_slice\` and \`slices\` are W slices of the bound mip.
    uav_3d: bool,
}

impl Range {
    fn whole(kind: ImageType) -> Range {
        Range { kind, first_mip: 0, mips: ALL, first_slice: 0, slices: ALL, min_lod: 0.0, uav_3d: false }
    }
}

fn fixed_lod(v: f32) -> u32 {
    (v.clamp(0.0, 15.0) * 256.0).round() as u32
}

/// The components a view reads through \`mapping\` (\`D3D12_SHADER_COMPONENT_MAPPING\`: three bits
/// per component, 0-3 a memory component, 4 and 5 the constants 0 and 1), from memory whose
/// components come in \`source\` order.
fn swizzle(source: DstSel, mapping: u32) -> DstSel {
    std::array::from_fn(|i| match (mapping >> (3 * i)) & 7 {
        m @ 0..=3 => source[m as usize],
        4 => SEL_0,
        _ => SEL_1,
    })
}

/// The T# of a view of `r` in `format` (0: the resource's), through `mapping`.
fn texture(r: &Viewed, format: u32, v: Range, mapping: u32) -> TextureDescriptor {
    let f = dxgi::format(if format != 0 { format } else { r.format });
    let total_mips = r.mips().max(1);
    let base_level = v.first_mip.min(total_mips - 1);
    let count = if v.mips == ALL || v.mips == 0 { total_mips - base_level } else { v.mips };
    let mut last_level = (base_level + count - 1).min(total_mips - 1);
    let span = |total: u32| {
        let first = v.first_slice.min(total - 1);
        let n = if v.slices == ALL || v.slices == 0 { total - first } else { v.slices };
        (first.saturating_add(n).min(total) - 1, first)
    };
    let total = r.depth_or_array.max(1);
    let (depth, base_array) = match v.kind {
        ImageType::D3 if v.uav_3d => span((total >> base_level).max(1)),
        ImageType::D3 => (total - 1, 0),
        _ => span(total),
    };
    let mut max_mip = total_mips - 1;
    if v.kind.is_msaa() {
        last_level = r.samples.max(1).ilog2();
        max_mip = 0;
    }
    TextureDescriptor {
        address: r.address,
        min_lod: fixed_lod(v.min_lod),
        format: f.map_or(0, |f| u32::from(f.gfx10)),
        width: r.width.clamp(1, 16384) as u32,
        height: r.height.max(1),
        dst_sel: swizzle(f.map_or(IDENTITY, |f| f.dst_sel), mapping),
        base_level: if v.kind.is_msaa() { 0 } else { base_level },
        last_level,
        sw_mode: r.sw_mode,
        kind: v.kind,
        depth,
        base_array,
        max_mip,
        uav_3d: v.uav_3d,
    }
}

const BUFFER_FLAG_RAW: u32 = 1;
/// The console's typed buffer with a stride of its own.
const BUFFER_FLAG_STRIDED_TYPED: u32 = 2;

/// The V# of a buffer view: `count` elements from `first`, raw (4-byte words), structured
/// (`stride` bytes) or typed (`format`). None when it is none of these.
fn buffer(address: u64, first: u64, count: u32, stride: u32, format: u32, flags: u32) -> Option<BufferDescriptor> {
    if flags & BUFFER_FLAG_RAW != 0 {
        return Some(BufferDescriptor::raw(address + first * 4, u64::from(count) * 4));
    }
    let typed = dxgi::buffer_format(format);
    if stride != 0 {
        let format = if flags & BUFFER_FLAG_STRIDED_TYPED != 0 { typed } else { 0 };
        return Some(BufferDescriptor::strided(address + first * u64::from(stride), count, stride, format));
    }
    let bytes = u32::from(dxgi::format(format)?.bytes);
    (typed != 0).then(|| BufferDescriptor::strided(address + first * u64::from(bytes), count, bytes, typed))
}

fn view_words(b: Option<BufferDescriptor>) -> [u32; 8] {
    let mut d = [0; 8];
    if let Some(b) = b {
        d[..4].copy_from_slice(&b.encode());
    }
    d
}

/// `CreateConstantBufferView`: the console's two qwords; a null description views the device's
/// null constant buffer. Sizes that aren't a multiple of 256 are taken as they are.
pub fn cbv(desc: Option<&CbvDesc>, null_constant_buffer: u64) -> [u64; 2] {
    match desc {
        Some(d) => constant_buffer(d.location, d.size),
        None => constant_buffer(null_constant_buffer, 1),
    }
}

const SRV_BUFFER: u32 = 1;
const SRV_TEXTURE1D: u32 = 2;
const SRV_TEXTURE1DARRAY: u32 = 3;
const SRV_TEXTURE2D: u32 = 4;
const SRV_TEXTURE2DARRAY: u32 = 5;
const SRV_TEXTURE2DMS: u32 = 6;
const SRV_TEXTURE2DMSARRAY: u32 = 7;
const SRV_TEXTURE3D: u32 = 8;
const SRV_TEXTURECUBE: u32 = 9;
const SRV_TEXTURECUBEARRAY: u32 = 10;

fn qword(w: &[u32]) -> u64 {
    u64::from(w[0]) | u64::from(w[1]) << 32
}

/// `CreateShaderResourceView`: all zeros (the null descriptor) for no resource. Ray-tracing
/// acceleration structure views stay null while ray tracing has no path of its own.
pub fn srv(resource: Option<&Viewed>, desc: Option<&SrvDesc>) -> [u32; 8] {
    let Some(r) = resource else { return [0; 8] };
    if r.dimension == DIMENSION_BUFFER {
        let b = match desc {
            Some(d) if d.dimension == SRV_BUFFER => buffer(r.address, qword(&d.view), d.view[2], d.view[3], d.format, d.view[4])
                .map(|b| BufferDescriptor { dst_sel: swizzle(IDENTITY, d.mapping), ..b }),
            _ => Some(BufferDescriptor::raw(r.address, r.width)),
        };
        return view_words(b);
    }
    let Some(d) = desc else { return texture(r, 0, Range::whole(r.default_type()), DEFAULT_MAPPING).encode() };
    let w = &d.view;
    let lod = f32::from_bits;
    let range = match d.dimension {
        SRV_TEXTURE1D => Range { slices: 1, min_lod: lod(w[2]), ..mips(ImageType::D1, w) },
        SRV_TEXTURE1DARRAY => Range { first_slice: w[2], slices: w[3], min_lod: lod(w[4]), ..mips(ImageType::D1Array, w) },
        SRV_TEXTURE2D => Range { slices: 1, min_lod: lod(w[3]), ..mips(ImageType::D2, w) },
        SRV_TEXTURE2DARRAY => Range { first_slice: w[2], slices: w[3], min_lod: lod(w[5]), ..mips(ImageType::D2Array, w) },
        SRV_TEXTURE2DMS => Range { slices: 1, ..Range::whole(ImageType::D2Msaa) },
        SRV_TEXTURE2DMSARRAY => Range { first_slice: w[0], slices: w[1], ..Range::whole(ImageType::D2MsaaArray) },
        SRV_TEXTURE3D => Range { min_lod: lod(w[2]), ..mips(ImageType::D3, w) },
        SRV_TEXTURECUBE => Range { slices: 6, min_lod: lod(w[2]), ..mips(ImageType::Cube, w) },
        SRV_TEXTURECUBEARRAY => {
            Range { first_slice: w[2], slices: if w[3] == ALL { ALL } else { w[3] * 6 }, min_lod: lod(w[4]), ..mips(ImageType::Cube, w) }
        }
        _ => Range::whole(r.default_type()),
    };
    texture(r, d.format, range, d.mapping).encode()
}

/// A view's first mip and mip count, the first two words of every mipped texture view.
fn mips(kind: ImageType, w: &[u32]) -> Range {
    Range { first_mip: w[0], mips: w[1], ..Range::whole(kind) }
}

const UAV_BUFFER: u32 = 1;
const UAV_TEXTURE1D: u32 = 2;
const UAV_TEXTURE1DARRAY: u32 = 3;
const UAV_TEXTURE2D: u32 = 4;
const UAV_TEXTURE2DARRAY: u32 = 5;
const UAV_TEXTURE3D: u32 = 8;

/// `CreateUnorderedAccessView`: one mip of a texture, or a buffer range. The counter resource
/// has no place in the descriptor; it is the title's own memory.
pub fn uav(resource: Option<&Viewed>, desc: Option<&UavDesc>) -> [u32; 8] {
    let Some(r) = resource else { return [0; 8] };
    if r.dimension == DIMENSION_BUFFER {
        let b = match desc {
            Some(d) if d.dimension == UAV_BUFFER => buffer(r.address, qword(&d.view), d.view[2], d.view[3], d.format, d.view[6]),
            _ => Some(BufferDescriptor::raw(r.address, r.width)),
        };
        return view_words(b);
    }
    let (format, w) = desc.map_or((0, [0; 8]), |d| (d.format, d.view));
    let one = |kind| Range { first_mip: w[0], mips: 1, ..Range::whole(kind) };
    let range = match desc.map_or(0, |d| d.dimension) {
        UAV_TEXTURE1D => Range { slices: 1, ..one(ImageType::D1) },
        UAV_TEXTURE1DARRAY => Range { first_slice: w[1], slices: w[2], ..one(ImageType::D1Array) },
        UAV_TEXTURE2D => Range { slices: 1, ..one(ImageType::D2) },
        UAV_TEXTURE2DARRAY => Range { first_slice: w[1], slices: w[2], ..one(ImageType::D2Array) },
        UAV_TEXTURE3D => Range { first_slice: w[1], slices: w[2], uav_3d: true, ..one(ImageType::D3) },
        _ => {
            let kind = r.default_type();
            Range { mips: 1, uav_3d: kind == ImageType::D3, ..Range::whole(kind) }
        }
    };
    texture(r, format, range, DEFAULT_MAPPING).encode()
}

/// `D3D12_TEXTURE_ADDRESS_MODE` (with the console's half-border modes, 6 to 8) to SQ_TEX_CLAMP.
fn clamp(mode: u32) -> u32 {
    match mode {
        2 => CLAMP_MIRROR,
        3 => CLAMP_LAST_TEXEL,
        4 => CLAMP_BORDER,
        5 => CLAMP_MIRROR_ONCE_LAST_TEXEL,
        6 => CLAMP_HALF_BORDER,
        7 => CLAMP_MIRROR_ONCE_BORDER,
        8 => CLAMP_MIRROR_ONCE_HALF_BORDER,
        _ => CLAMP_WRAP,
    }
}

/// log2 of the anisotropy, rounded down, at most 16x.
fn aniso_ratio(max_anisotropy: u32) -> u32 {
    max_anisotropy.clamp(1, 16).ilog2()
}

/// The standard border colour `c` is, if any; other colours need the heap's border table, which
/// the Core's heaps don't have yet, so they read as transparent black.
fn border<T: PartialEq + Copy>(c: [T; 4], zero: T, one: T) -> u32 {
    use crate::formats::descriptors::{BORDER_OPAQUE_BLACK, BORDER_OPAQUE_WHITE, BORDER_TRANSPARENT_BLACK};
    if c == [zero, zero, zero, one] {
        BORDER_OPAQUE_BLACK
    } else if c == [one; 4] {
        BORDER_OPAQUE_WHITE
    } else {
        BORDER_TRANSPARENT_BLACK
    }
}

fn common(address: [u32; 3], mip_lod_bias: f32, min_lod: f32, max_lod: f32) -> SamplerDescriptor {
    SamplerDescriptor {
        clamp: address.map(clamp),
        min_lod: fixed_lod(min_lod),
        max_lod: fixed_lod(max_lod),
        lod_bias: (mip_lod_bias.clamp(-32.0, 31.0) * 256.0).round() as i32,
        aniso_override: true,
        ..Default::default()
    }
}

/// `CreateSampler`. A `D3D12_FILTER` holds the mip (bit 0), mag (bit 2) and min (bit 4) filters,
/// anisotropy (0x40) and the reduction (bits 7-8: comparison, minimum, maximum).
pub fn sampler(d: &SamplerDesc) -> [u32; 4] {
    let aniso = d.filter & 0x40 != 0;
    let reduction = (d.filter >> 7) & 3;
    let ratio = if aniso { aniso_ratio(d.max_anisotropy) } else { 0 };
    let xy = |linear: u32| if aniso { XY_ANISO_POINT + linear } else { linear };
    SamplerDescriptor {
        max_aniso_ratio: ratio,
        aniso_threshold: ratio >> 1,
        depth_compare: if reduction == 1 { d.comparison.max(1) - 1 } else { 0 },
        filter_mode: match reduction {
            2 => FILTER_MIN,
            3 => FILTER_MAX,
            _ => FILTER_BLEND,
        },
        xy_mag: xy((d.filter >> 2) & 1),
        xy_min: xy((d.filter >> 4) & 1),
        mip_filter: if d.filter & 1 != 0 { MIP_LINEAR } else { MIP_POINT },
        border_color_type: border(d.border, 0.0, 1.0),
        ..common(d.address, d.mip_lod_bias, d.min_lod, d.max_lod)
    }
    .encode()
}

/// `CreateSampler2`: a sampler with an integer border colour or unnormalised coordinates.
pub fn sampler2(d: &SamplerDesc2) -> [u32; 4] {
    let mut s = SamplerDescriptor::decode(&sampler(&d.desc));
    if d.flags & SAMPLER_FLAG_UINT_BORDER_COLOR != 0 {
        s.border_color_type = border(d.desc.border.map(f32::to_bits), 0, 1);
    }
    s.force_unnormalized = d.flags & SAMPLER_FLAG_NON_NORMALIZED_COORDINATES != 0;
    s.encode()
}

/// `CreateSamplerX`: the filters are the hardware's already.
pub fn sampler_x(d: &SamplerDescX) -> [u32; 4] {
    let aniso = d.filter_mag >= XY_ANISO_POINT || d.filter_min >= XY_ANISO_POINT;
    let ratio = if aniso { aniso_ratio(d.max_anisotropy) } else { 0 };
    SamplerDescriptor {
        max_aniso_ratio: ratio,
        aniso_threshold: ratio >> 1,
        depth_compare: d.comparison.max(1) - 1,
        filter_mode: d.filter_mode & 3,
        xy_mag: d.filter_mag & 3,
        xy_min: d.filter_min & 3,
        z_filter: d.filter_z & 3,
        mip_filter: d.filter_mip & 3,
        border_color_type: border(d.border, 0.0, 1.0),
        ..common(d.address, d.mip_lod_bias, d.min_lod, d.max_lod)
    }
    .encode()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::descriptors::{BORDER_OPAQUE_WHITE, CLAMP_MIRROR_ONCE_HALF_BORDER, OOB_RAW, OOB_STRUCTURED, SEL_X, SW_LINEAR};

    const R8G8B8A8_UNORM: u32 = 28;
    const R32_FLOAT: u32 = 41;

    fn buf(bytes: u64) -> Viewed {
        Viewed {
            address: 0x2_0000_0000,
            dimension: DIMENSION_BUFFER,
            width: bytes,
            height: 1,
            depth_or_array: 1,
            mips: 1,
            format: 0,
            samples: 1,
            sw_mode: SW_LINEAR,
        }
    }

    fn tex(w: u64, h: u32, array: u32, mips: u32) -> Viewed {
        Viewed { dimension: DIMENSION_TEXTURE2D, width: w, height: h, depth_or_array: array, mips, format: R8G8B8A8_UNORM, ..buf(0) }
    }

    fn v4(d: [u32; 8]) -> BufferDescriptor {
        BufferDescriptor::decode(&d[..4].try_into().unwrap())
    }

    #[test]
    fn buffer_views_are_raw_structured_or_typed() {
        let r = buf(0x1_0000);
        let whole = v4(srv(Some(&r), None));
        assert_eq!((whole.address, whole.size(), whole.oob), (r.address, 0x1_0000, OOB_RAW));
        let mut d = SrvDesc { dimension: SRV_BUFFER, mapping: DEFAULT_MAPPING, ..Default::default() };
        d.view = [4, 0, 100, 0, BUFFER_FLAG_RAW, 0];
        let raw = v4(srv(Some(&r), Some(&d)));
        assert_eq!((raw.address, raw.size(), raw.format), (r.address + 16, 400, 0));
        d.view = [2, 0, 10, 48, 0, 0];
        let structured = v4(srv(Some(&r), Some(&d)));
        assert_eq!((structured.address, structured.stride, structured.records, structured.oob), (r.address + 96, 48, 10, OOB_STRUCTURED));
        d.format = R32_FLOAT;
        d.view = [8, 0, 16, 0, 0, 0];
        let typed = v4(srv(Some(&r), Some(&d)));
        assert_eq!((typed.address, typed.stride, typed.records, typed.format), (r.address + 32, 4, 16, 22));
        d.view = [0, 0, 16, 12, BUFFER_FLAG_STRIDED_TYPED, 0];
        let strided = v4(srv(Some(&r), Some(&d)));
        assert_eq!((strided.stride, strided.format), (12, 22));
        assert_eq!(srv(Some(&r), Some(&d))[4..], [0; 4], "the entry's second half stays zero");
        d.mapping = 0x1000 | 4 << 3 | 5 << 6 | 5 << 9;
        let red = v4(srv(Some(&r), Some(&d)));
        assert_eq!(red.dst_sel, [SEL_X, SEL_0, SEL_1, SEL_1], "a buffer view's mapping reaches its V#");
        let mut u = UavDesc { format: 0, dimension: UAV_BUFFER, view: [1, 0, 8, 16, 0, 0, 0, 0] };
        let uav_s = v4(uav(Some(&r), Some(&u)));
        assert_eq!((uav_s.address, uav_s.records, uav_s.stride), (r.address + 16, 8, 16));
        u.view = [0, 0, 8, 0, 0, 0, BUFFER_FLAG_RAW, 0];
        assert_eq!(v4(uav(Some(&r), Some(&u))).oob, OOB_RAW);
    }

    #[test]
    fn null_views_are_zero_and_a_null_cbv_reads_the_null_buffer() {
        assert_eq!(srv(None, Some(&SrvDesc::default())), [0; 8]);
        assert_eq!(uav(None, None), [0; 8]);
        assert_eq!(cbv(None, 0x3_0000_0000), constant_buffer(0x3_0000_0000, 1));
        let d = CbvDesc { location: 0x4_0000_0100, size: 200, _pad: 0 };
        assert_eq!(cbv(Some(&d), 0), [0x0010_0004_0000_0100, 0x0002_403c_0000_000d]);
    }

    fn t(d: [u32; 8]) -> TextureDescriptor {
        TextureDescriptor::plausible(&d).expect("a plausible T#")
    }

    #[test]
    fn texture_views_carry_the_resource_and_the_views_range() {
        let r = tex(256, 128, 6, 0);
        let whole = t(srv(Some(&r), None));
        assert_eq!((whole.address, whole.format, whole.width, whole.height), (r.address, 56, 256, 128));
        assert_eq!((whole.kind, whole.base_level, whole.last_level, whole.max_mip), (ImageType::D2Array, 0, 8, 8));
        assert_eq!((whole.base_array, whole.depth, whole.sw_mode, whole.dst_sel), (0, 5, SW_LINEAR, IDENTITY));
        let mut d = SrvDesc { format: 0, dimension: SRV_TEXTURE2DARRAY, mapping: DEFAULT_MAPPING, ..Default::default() };
        d.view = [2, 3, 1, 2, 0, 1.5f32.to_bits()];
        let part = t(srv(Some(&r), Some(&d)));
        assert_eq!((part.base_level, part.last_level, part.base_array, part.depth, part.min_lod), (2, 4, 1, 2, 0x180));
        d.dimension = SRV_TEXTURECUBE;
        d.view = [0, ALL, 0, 0, 0, 0];
        let cube = t(srv(Some(&tex(64, 64, 6, 1)), Some(&d)));
        assert_eq!((cube.kind, cube.depth, cube.last_level), (ImageType::Cube, 5, 0));
        d.dimension = SRV_TEXTURE2D;
        d.view = [0, ALL, 0, 0, 0, 0];
        d.mapping = 0x1000 | 2 | 1 << 3 | 4 << 6 | 5 << 9;
        let swizzled = t(srv(Some(&r), Some(&d)));
        assert_eq!(swizzled.dst_sel, [6, 5, SEL_0, SEL_1]);
        let msaa = t(srv(Some(&Viewed { samples: 4, ..tex(64, 64, 1, 1) }), None));
        assert_eq!((msaa.kind, msaa.last_level, msaa.max_mip), (ImageType::D2Msaa, 2, 0));
    }

    #[test]
    fn a_bgra_view_reads_its_components_swapped() {
        let r = Viewed { format: 87, ..tex(16, 16, 1, 1) };
        let v = t(srv(Some(&r), None));
        assert_eq!((v.format, v.dst_sel), (56, [6, 5, 4, 7]));
    }

    #[test]
    fn texture_uavs_see_one_mip() {
        let r = tex(256, 256, 1, 9);
        let mut d = UavDesc { format: R8G8B8A8_UNORM, dimension: UAV_TEXTURE2D, view: [3, 0, 0, 0, 0, 0, 0, 0] };
        let v = t(uav(Some(&r), Some(&d)));
        assert_eq!((v.kind, v.base_level, v.last_level, v.max_mip), (ImageType::D2, 3, 3, 8));
        let vol = Viewed { dimension: DIMENSION_TEXTURE3D, depth_or_array: 32, ..tex(64, 64, 1, 1) };
        d.dimension = UAV_TEXTURE3D;
        d.view = [0; 8];
        let v = t(uav(Some(&vol), Some(&d)));
        assert_eq!((v.kind, v.base_array, v.depth, v.uav_3d), (ImageType::D3, 0, 31, true));
        d.view = [0, 4, 8, 0, 0, 0, 0, 0];
        let part = t(uav(Some(&vol), Some(&d)));
        assert_eq!((part.base_array, part.depth, part.uav_3d), (4, 11, true), "W slices 4 to 11");
        d.view = [2, 3, ALL, 0, 0, 0, 0, 0];
        let mip = t(uav(Some(&Viewed { mips: 0, ..vol }), Some(&d)));
        assert_eq!((mip.base_level, mip.base_array, mip.depth), (2, 3, 7), "the rest of mip 2's 8 slices");
        let read = t(srv(Some(&vol), None));
        assert_eq!((read.base_array, read.depth, read.uav_3d), (0, 31, false), "a read view sees the whole volume");
    }

    #[test]
    fn samplers_translate_the_d3d12_filter() {
        let mut d = SamplerDesc {
            filter: 0x15,
            address: [1, 3, 4],
            mip_lod_bias: -1.5,
            max_anisotropy: 1,
            comparison: 0,
            border: [1.0; 4],
            min_lod: 0.0,
            max_lod: f32::MAX,
        };
        let s = SamplerDescriptor::plausible(&sampler(&d)).unwrap();
        assert_eq!(s.clamp, [CLAMP_WRAP, CLAMP_LAST_TEXEL, CLAMP_BORDER]);
        assert_eq!((s.xy_mag, s.xy_min, s.mip_filter, s.max_aniso_ratio), (1, 1, MIP_LINEAR, 0));
        assert_eq!((s.lod_bias, s.min_lod, s.max_lod, s.border_color_type), (-384, 0, 0xf00, BORDER_OPAQUE_WHITE));
        d.filter = 0x55;
        d.max_anisotropy = 8;
        let s = SamplerDescriptor::decode(&sampler(&d));
        assert_eq!((s.xy_mag, s.xy_min, s.max_aniso_ratio, s.aniso_threshold), (3, 3, 3, 1));
        d.filter = 0x80 | 0x15;
        d.comparison = 2;
        let s = SamplerDescriptor::decode(&sampler(&d));
        assert_eq!((s.depth_compare, s.filter_mode), (1, FILTER_BLEND));
        d.filter = 0x180;
        assert_eq!(SamplerDescriptor::decode(&sampler(&d)).filter_mode, FILTER_MAX);
        let d2 = SamplerDesc2 { desc: SamplerDesc { border: [0, 0, 0, 1].map(f32::from_bits), ..d }, flags: 3 };
        let s = SamplerDescriptor::decode(&sampler2(&d2));
        assert!(s.force_unnormalized);
        assert_eq!(s.border_color_type, crate::formats::descriptors::BORDER_OPAQUE_BLACK);
    }

    #[test]
    fn console_samplers_carry_their_hardware_filters() {
        let d = SamplerDescX {
            filter_mag: 3,
            filter_min: 2,
            filter_mip: 2,
            filter_z: 1,
            filter_mode: FILTER_MIN,
            address: [8, 6, 2],
            max_lod: 4.0,
            max_anisotropy: 16,
            comparison: 4,
            ..Default::default()
        };
        let s = SamplerDescriptor::plausible(&sampler_x(&d)).unwrap();
        assert_eq!((s.xy_mag, s.xy_min, s.mip_filter, s.z_filter, s.filter_mode), (3, 2, 2, 1, FILTER_MIN));
        assert_eq!(s.clamp, [CLAMP_MIRROR_ONCE_HALF_BORDER, CLAMP_HALF_BORDER, CLAMP_MIRROR]);
        assert_eq!((s.max_aniso_ratio, s.depth_compare, s.max_lod), (4, 3, 0x400));
    }
}
