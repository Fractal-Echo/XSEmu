//! Console descriptors as host views: what goes in the two host descriptors that mirror one slot
//! of a shader-visible console heap (the binding contract's read view at `tables[k] + slot` and its
//! write twin at `+ uav_offset`), and the host sampler an S# becomes. Plain data, so the rules are
//! tested on Linux; `heaps.rs` turns the plans into D3D12 descriptors.
//!
//! A slot is translated from its bytes alone, since titles write descriptors inline: a T# is a
//! typed texture view, a V# with a format a typed buffer view, any other V# (constant buffers
//! included) a raw view over its range. A cube T# is a cube-array view, one cube an array of one, so a
//! translated shader samples every cube through the one shape. That binds any future path that runs a title's own DXIL:
//! its `TextureCube` declarations would meet cube-array views, so it has to declare them as cube arrays too, or get
//! views of its own. A descriptor that names memory no live resource holds, or
//! that the host can't view the way the console would, mirrors as a null view.

use crate::formats::descriptors::{
    BORDER_OPAQUE_BLACK, BORDER_OPAQUE_WHITE, BufferDescriptor, CLAMP_BORDER, CLAMP_HALF_BORDER, CLAMP_LAST_TEXEL, CLAMP_MIRROR,
    CLAMP_MIRROR_ONCE_BORDER, CLAMP_MIRROR_ONCE_HALF_BORDER, CLAMP_MIRROR_ONCE_LAST_TEXEL, DstSel, FILTER_MAX, FILTER_MIN, ImageType,
    MIP_LINEAR, SEL_0, SEL_1, SamplerDescriptor, TextureDescriptor, XY_ANISO_POINT,
};
use crate::formats::dxgi;

use super::views::{DIMENSION_BUFFER, DIMENSION_TEXTURE1D, DIMENSION_TEXTURE3D, Viewed};

/// The live resource a descriptor's address falls in, as the mirror needs it.
#[derive(Clone, Copy, Debug)]
pub struct Target {
    /// The resource's console description, at its title address.
    pub viewed: Viewed,
    /// Where the title's resource starts in the host resource.
    pub offset: u64,
    /// The host resource's DXGI format.
    pub host_format: u32,
}

/// A host texture view's dimension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TexDim {
    D1,
    D1Array,
    D2,
    D2Array,
    D2Ms,
    D2MsArray,
    D3,
    CubeArray,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tex {
    pub dim: TexDim,
    pub format: u32,
    /// `D3D12_SHADER_COMPONENT_MAPPING` (read views only).
    pub mapping: u32,
    pub first_mip: u32,
    pub mips: u32,
    /// Slices (cube faces count one each) or, for a volume's write view, W slices.
    pub first_slice: u32,
    pub slices: u32,
    pub min_lod: f32,
    /// 1 for a view of a depth-stencil format's stencil plane.
    pub plane: u32,
}

/// One host descriptor. Buffer ranges are in bytes from the host resource's start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum View {
    Null,
    /// A `ByteAddressBuffer`: `first_byte` is a multiple of 16, `bytes` of 4.
    Raw {
        first_byte: u64,
        bytes: u64,
    },
    /// A typed `Buffer` of `count` elements of `format` from element `first`.
    Typed {
        format: u32,
        first: u64,
        count: u32,
        mapping: u32,
    },
    Texture(Tex),
}

/// The host descriptors that mirror one console slot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Twins {
    pub read: View,
    /// The same view for stores and atomics; the host side makes it null where its resource or
    /// format can't take unordered access.
    pub write: View,
}

impl Twins {
    pub const NULL: Twins = Twins { read: View::Null, write: View::Null };
}

/// `D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING`.
pub const DEFAULT_MAPPING: u32 = 0x1688;
/// D3D12's alignment of a raw view's start.
const RAW_ALIGNMENT: u64 = 16;

/// The mapping that reads, through a view in a format whose components sit at `source`, the
/// channels `dst_sel` picks.
fn mapping_for(dst_sel: DstSel, source: DstSel) -> u32 {
    let component = |sel: u8| match sel {
        SEL_0 => 4,
        SEL_1 => 5,
        s => source.iter().position(|&c| c == s).map_or(4, |m| m as u32),
    };
    0x1000 | (0..4).fold(0, |m, i| m | component(dst_sel[i]) << (3 * i))
}

/// Whether the 32-byte console slot `words` holds a T#: the only slots shaders read host views of, through the
/// resource remap. A V# is read from title memory through the directory by address.
pub fn holds_image(words: &[u32; 8]) -> bool {
    TextureDescriptor::plausible(words).is_some()
}

/// The mirror of the 32-byte console slot `words`; `find(address, buffer)` gives the live buffer
/// holding an address, or the texture starting at it.
pub fn slot(words: &[u32; 8], find: impl Fn(u64, bool) -> Option<Target>) -> Twins {
    if let Some(t) = TextureDescriptor::plausible(words) {
        return texture(&t, find(t.address, false).filter(|r| r.viewed.address == t.address && r.viewed.dimension != DIMENSION_BUFFER));
    }
    let v: [u32; 4] = words[..4].try_into().expect("four words");
    match BufferDescriptor::plausible(&v) {
        Some(b) => buffer(&b, find(b.address, true)),
        None => Twins::NULL,
    }
}

fn buffer(b: &BufferDescriptor, target: Option<Target>) -> Twins {
    let Some(r) = target.filter(|r| r.viewed.dimension == DIMENSION_BUFFER) else { return Twins::NULL };
    let into = b.address - r.viewed.address;
    let bytes = b.size().min(r.viewed.width.saturating_sub(into));
    let first_byte = r.offset + into;
    let view = match typed(b, first_byte, bytes) {
        Some(v) => v,
        None if first_byte.is_multiple_of(RAW_ALIGNMENT) && bytes >= 4 => View::Raw { first_byte, bytes: bytes & !3 },
        None => View::Null,
    };
    Twins { read: view, write: view }
}

/// The typed view of a V# whose format a typed buffer view can read, with records of that format's
/// size; none for the rest, constant buffers among them, which are read raw.
fn typed(b: &BufferDescriptor, first_byte: u64, bytes: u64) -> Option<View> {
    let format = dxgi::typed_buffer_format(b.format)?;
    let f = dxgi::format(format).expect("a typed buffer format is in the table");
    let element = u64::from(f.bytes);
    if (b.stride != 0 && u64::from(b.stride) != element) || !first_byte.is_multiple_of(element) || bytes < element {
        return None;
    }
    let count = (bytes / element).min(u64::from(u32::MAX)) as u32;
    Some(View::Typed { format, first: first_byte / element, count, mapping: mapping_for(b.dst_sel, f.dst_sel) })
}

fn texture(t: &TextureDescriptor, target: Option<Target>) -> Twins {
    let Some(r) = target else { return Twins::NULL };
    let v = &r.viewed;
    let Some(format) = dxgi::view_format(t.format, r.host_format) else { return Twins::NULL };
    let source = dxgi::view_source(t.format, format);
    let total_mips = v.mips().max(1);
    let first_mip = t.base_level.min(total_mips - 1);
    let mips = t.last_level.min(total_mips - 1).saturating_sub(first_mip) + 1;
    let res_slices = if v.dimension == DIMENSION_TEXTURE3D { 1 } else { v.depth_or_array.max(1) };
    let (first_slice, slices) = if t.kind.is_layered() {
        let first = t.base_array.min(res_slices - 1);
        (first, t.depth.min(res_slices - 1).saturating_sub(first) + 1)
    } else {
        (t.base_array.min(res_slices - 1), 1)
    };
    let array = matches!(t.kind, ImageType::D1Array | ImageType::D2Array | ImageType::D2MsaaArray) || first_slice > 0;
    let msaa = v.samples > 1;
    let dim = match (v.dimension, t.kind) {
        (DIMENSION_TEXTURE3D, ImageType::D3) => TexDim::D3,
        (DIMENSION_TEXTURE3D, _) | (_, ImageType::D3) => return Twins::NULL,
        (DIMENSION_TEXTURE1D, ImageType::D1 | ImageType::D1Array) => {
            if array {
                TexDim::D1Array
            } else {
                TexDim::D1
            }
        }
        (DIMENSION_TEXTURE1D, _) | (_, ImageType::D1 | ImageType::D1Array) => return Twins::NULL,
        (_, ImageType::Cube) if !msaa && slices >= 6 && slices.is_multiple_of(6) => TexDim::CubeArray,
        _ if msaa => {
            if array {
                TexDim::D2MsArray
            } else {
                TexDim::D2Ms
            }
        }
        _ if array => TexDim::D2Array,
        _ => TexDim::D2,
    };
    let read = Tex {
        dim,
        format,
        mapping: mapping_for(dxgi::view_selects(t.format, format, t.dst_sel), source),
        first_mip: if msaa { 0 } else { first_mip },
        mips: if msaa { 1 } else { mips },
        first_slice,
        slices,
        min_lod: t.min_lod as f32 / 256.0,
        plane: u32::from(dxgi::is_stencil_view(format)),
    };
    Twins { read: View::Texture(read), write: write_texture(t, read, v) }
}

/// The write twin of a texture read view: one mip, cubes as 2D arrays, a volume's W range at
/// that mip; MSAA images have none.
fn write_texture(t: &TextureDescriptor, read: Tex, v: &Viewed) -> View {
    let one = Tex { mapping: DEFAULT_MAPPING, mips: 1, min_lod: 0.0, ..read };
    View::Texture(match read.dim {
        TexDim::D2Ms | TexDim::D2MsArray => return View::Null,
        _ if read.plane != 0 => return View::Null,
        TexDim::CubeArray => Tex { dim: TexDim::D2Array, ..one },
        TexDim::D3 => {
            let at_mip = (v.depth_or_array >> read.first_mip).max(1);
            let (first, last) = if t.uav_3d { (t.base_array.min(at_mip - 1), t.depth.min(at_mip - 1)) } else { (0, at_mip - 1) };
            Tex { first_slice: first, slices: last.saturating_sub(first) + 1, ..one }
        }
        _ => one,
    })
}

/// A host sampler (`D3D12_SAMPLER_DESC`'s fields).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sampler {
    pub filter: u32,
    pub address: [u32; 3],
    pub mip_lod_bias: f32,
    pub max_anisotropy: u32,
    pub comparison: u32,
    pub border: [f32; 4],
    pub min_lod: f32,
    pub max_lod: f32,
}

/// `D3D12_TEXTURE_ADDRESS_MODE` for SQ_TEX_CLAMP. The half-border modes have no host mode and
/// take the nearest one.
fn address_mode(clamp: u32) -> u32 {
    match clamp {
        CLAMP_MIRROR => 2,
        CLAMP_LAST_TEXEL => 3,
        CLAMP_BORDER | CLAMP_HALF_BORDER => 4,
        CLAMP_MIRROR_ONCE_LAST_TEXEL | CLAMP_MIRROR_ONCE_HALF_BORDER | CLAMP_MIRROR_ONCE_BORDER => 5,
        _ => 1,
    }
}

/// `s` without its depth comparison: what a sample with no comparison reads, since the console applies an S#'s
/// comparison only to the `_c` samples and a host comparison sampler takes only comparison samples.
pub fn without_comparison(s: Sampler) -> Sampler {
    let reduction = s.filter >> 7 & 3;
    let filter = if reduction == 1 { s.filter & !(3 << 7) } else { s.filter };
    Sampler { filter, comparison: 1, ..s }
}

/// The host sampler an S# describes, or none when `words` isn't one. A border colour from the
/// heap's border table reads as transparent black.
pub fn sampler(words: &[u32; 4]) -> Option<Sampler> {
    let s = SamplerDescriptor::plausible(words)?;
    let aniso = s.xy_min >= XY_ANISO_POINT || s.xy_mag >= XY_ANISO_POINT;
    let reduction = if s.depth_compare != 0 {
        1
    } else {
        match s.filter_mode {
            FILTER_MIN => 2,
            FILTER_MAX => 3,
            _ => 0,
        }
    };
    let filter = if aniso { 0x55 } else { u32::from(s.mip_filter == MIP_LINEAR) | (s.xy_mag & 1) << 2 | (s.xy_min & 1) << 4 };
    let lod = |v: u32| v as f32 / 256.0;
    Some(Sampler {
        filter: filter | reduction << 7,
        address: s.clamp.map(address_mode),
        mip_lod_bias: (s.lod_bias as f32 / 256.0).clamp(-16.0, 15.99),
        max_anisotropy: if aniso { 1 << s.max_aniso_ratio.min(4) } else { 1 },
        comparison: if reduction == 1 { s.depth_compare + 1 } else { 1 },
        border: match s.border_color_type {
            BORDER_OPAQUE_BLACK => [0.0, 0.0, 0.0, 1.0],
            BORDER_OPAQUE_WHITE => [1.0; 4],
            _ => [0.0; 4],
        },
        min_lod: lod(s.min_lod),
        max_lod: lod(s.max_lod).max(lod(s.min_lod)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::descriptors::SW_LINEAR;
    use crate::xs::views::{self, CbvDesc, DIMENSION_TEXTURE2D, SamplerDesc, SrvDesc, UavDesc};

    const R8G8B8A8_TYPELESS: u32 = 27;
    const R8G8B8A8_UNORM: u32 = 28;
    const R8G8B8A8_UNORM_SRGB: u32 = 29;
    const R32_FLOAT: u32 = 41;
    const B8G8R8A8_UNORM: u32 = 87;

    fn buffer_at(address: u64, width: u64, offset: u64) -> Target {
        let viewed = Viewed {
            address,
            dimension: DIMENSION_BUFFER,
            width,
            height: 1,
            depth_or_array: 1,
            mips: 1,
            format: 0,
            samples: 1,
            sw_mode: SW_LINEAR,
        };
        Target { viewed, offset, host_format: 0 }
    }

    fn texture_at(dimension: u32, w: u64, h: u32, slices: u32, mips: u32, format: u32) -> Target {
        let viewed =
            Viewed { dimension, width: w, height: h, depth_or_array: slices, mips, format, ..buffer_at(0x5_0000_0000, 0, 0).viewed };
        Target { viewed, offset: 0, host_format: format }
    }

    fn one(t: Target) -> impl Fn(u64, bool) -> Option<Target> {
        move |a, _| (a >= t.viewed.address && a < t.viewed.address + t.viewed.width.max(1)).then_some(t)
    }

    fn words(d: [u32; 8]) -> [u32; 8] {
        d
    }

    fn cbv_words(q: [u64; 2]) -> [u32; 8] {
        [q[0] as u32, (q[0] >> 32) as u32, q[1] as u32, (q[1] >> 32) as u32, 0, 0, 0, 0]
    }

    #[test]
    fn a_constant_buffer_is_a_raw_view_over_its_range() {
        let r = buffer_at(0x4_0000_0000, 0x1_0000, 0x40);
        let d = CbvDesc { location: r.viewed.address + 0x100, size: 200, _pad: 0 };
        let t = slot(&cbv_words(views::cbv(Some(&d), 0)), one(r));
        assert_eq!(t.read, View::Raw { first_byte: 0x140, bytes: 208 });
        assert_eq!(t.write, t.read);
        let tail = CbvDesc { location: r.viewed.address + 0xff00, size: 0x1000, _pad: 0 };
        assert_eq!(
            slot(&cbv_words(views::cbv(Some(&tail), 0)), one(r)).read,
            View::Raw { first_byte: 0xff40, bytes: 0x100 },
            "cut at its end"
        );
        let mut s = SrvDesc { format: 0, dimension: 1, mapping: DEFAULT_MAPPING, ..Default::default() };
        s.view = [1, 0, 4, 48, 0, 0];
        assert_eq!(
            slot(&views::srv(Some(&r.viewed), Some(&s)), one(r)).read,
            View::Raw { first_byte: 0x70, bytes: 192 },
            "structured reads raw"
        );
        let odd = CbvDesc { location: r.viewed.address + 0x104, size: 64, _pad: 0 };
        assert_eq!(slot(&cbv_words(views::cbv(Some(&odd), 0)), one(r)), Twins::NULL, "a raw view starts on 16 bytes");
        assert_eq!(slot(&cbv_words(views::cbv(Some(&d), 0)), |_, _| None), Twins::NULL, "no resource holds it");
    }

    #[test]
    fn typed_buffers_keep_their_format_range_and_mapping() {
        let r = buffer_at(0x4_0000_0000, 0x1_0000, 0);
        let mut d = SrvDesc { format: R32_FLOAT, dimension: 1, mapping: DEFAULT_MAPPING, ..Default::default() };
        d.view = [8, 0, 16, 0, 0, 0];
        let t = slot(&views::srv(Some(&r.viewed), Some(&d)), one(r));
        assert_eq!(t.read, View::Typed { format: R32_FLOAT, first: 8, count: 16, mapping: DEFAULT_MAPPING });
        d.format = R8G8B8A8_UNORM;
        d.mapping = 0x1000;
        let t = slot(&views::srv(Some(&r.viewed), Some(&d)), one(r));
        assert_eq!(t.read, View::Typed { format: R8G8B8A8_UNORM, first: 8, count: 16, mapping: 0x1000 }, "red in every channel");
        let u = UavDesc { format: 0, dimension: 1, view: [4, 0, 8, 0, 1, 0, 1, 0] };
        assert_eq!(slot(&views::uav(Some(&r.viewed), Some(&u)), one(r)).write, View::Raw { first_byte: 16, bytes: 32 });
    }

    #[test]
    fn a_texture_view_keeps_its_mips_slices_and_lod() {
        let r = texture_at(DIMENSION_TEXTURE2D, 256, 128, 6, 0, R8G8B8A8_UNORM);
        let mut d = SrvDesc { format: 0, dimension: 5, mapping: DEFAULT_MAPPING, ..Default::default() };
        d.view = [2, 3, 1, 2, 0, 1.5f32.to_bits()];
        let t = slot(&views::srv(Some(&r.viewed), Some(&d)), one(r));
        let read = Tex {
            dim: TexDim::D2Array,
            format: R8G8B8A8_UNORM,
            mapping: DEFAULT_MAPPING,
            first_mip: 2,
            mips: 3,
            first_slice: 1,
            slices: 2,
            min_lod: 1.5,
            plane: 0,
        };
        assert_eq!(t.read, View::Texture(read));
        assert_eq!(t.write, View::Texture(Tex { mips: 1, min_lod: 0.0, ..read }));
        let whole = slot(&views::srv(Some(&r.viewed), None), one(r));
        assert!(matches!(whole.read, View::Texture(Tex { dim: TexDim::D2Array, first_mip: 0, mips: 9, slices: 6, .. })));
        let mut cube = SrvDesc { dimension: 9, ..d };
        cube.view = [0, u32::MAX, 0, 0, 0, 0];
        let faces = texture_at(DIMENSION_TEXTURE2D, 64, 64, 6, 1, R8G8B8A8_UNORM);
        let c = slot(&views::srv(Some(&faces.viewed), Some(&cube)), one(faces));
        assert!(matches!(c.read, View::Texture(Tex { dim: TexDim::CubeArray, slices: 6, .. })), "a cube is read as an array of one");
        assert!(matches!(c.write, View::Texture(Tex { dim: TexDim::D2Array, slices: 6, mips: 1, .. })), "a cube is written as an array");
        let moved = |a: u64, b: bool| one(r)(a, b).map(|t| Target { viewed: Viewed { address: a - 0x100, ..t.viewed }, ..t });
        assert_eq!(slot(&views::srv(Some(&r.viewed), None), moved), Twins::NULL, "a T# names a resource's start");
    }

    #[test]
    fn a_shared_exponent_texture_stored_wider_reads_with_alpha_1() {
        let stored = Target { host_format: 10, ..texture_at(DIMENSION_TEXTURE2D, 16, 16, 1, 1, 67) };
        let t = slot(&views::srv(Some(&stored.viewed), None), one(stored));
        let xyz1 = 0x1000 | 5 << 9 | 2 << 6 | 1 << 3;
        assert!(matches!(t.read, View::Texture(Tex { format: 10, mapping, .. }) if mapping == xyz1), "{:?}", t.read);
    }

    #[test]
    fn a_bgr5a1_texture_stored_as_rgba8_reads_red_green_blue_and_its_alpha() {
        let stored = Target { host_format: 28, ..texture_at(DIMENSION_TEXTURE2D, 16, 16, 1, 1, 86) };
        let t = slot(&views::srv(Some(&stored.viewed), None), one(stored));
        assert!(matches!(t.read, View::Texture(Tex { format: 28, mapping: DEFAULT_MAPPING, .. })), "{:?}", t.read);
    }

    #[test]
    fn component_order_and_format_casts_follow_the_host_resource() {
        let bgra = texture_at(DIMENSION_TEXTURE2D, 16, 16, 1, 1, B8G8R8A8_UNORM);
        let t = slot(&views::srv(Some(&bgra.viewed), None), one(bgra));
        assert!(matches!(t.read, View::Texture(Tex { format: B8G8R8A8_UNORM, mapping: DEFAULT_MAPPING, dim: TexDim::D2, .. })));
        let mut d = SrvDesc { format: R8G8B8A8_UNORM_SRGB, dimension: 4, mapping: DEFAULT_MAPPING, ..Default::default() };
        d.view = [0, u32::MAX, 0, 0, 0, 0];
        let typeless = texture_at(DIMENSION_TEXTURE2D, 16, 16, 1, 1, R8G8B8A8_TYPELESS);
        let srgb = views::srv(Some(&typeless.viewed), Some(&d));
        assert!(matches!(slot(&srgb, one(typeless)).read, View::Texture(Tex { format: R8G8B8A8_UNORM_SRGB, .. })));
        let typed = texture_at(DIMENSION_TEXTURE2D, 16, 16, 1, 1, R8G8B8A8_UNORM);
        assert_eq!(slot(&srgb, one(typed)), Twins::NULL, "a typed host resource takes its own format only");
    }

    #[test]
    fn an_array_view_stays_an_array_on_one_slice_and_a_stencil_view_reads_plane_1() {
        let one_slice = texture_at(DIMENSION_TEXTURE2D, 64, 64, 1, 1, R8G8B8A8_UNORM);
        let mut d = SrvDesc { format: 0, dimension: 5, mapping: DEFAULT_MAPPING, ..Default::default() };
        d.view = [0, u32::MAX, 0, 1, 0, 0];
        let t = slot(&views::srv(Some(&one_slice.viewed), Some(&d)), one(one_slice));
        assert!(matches!(t.read, View::Texture(Tex { dim: TexDim::D2Array, first_slice: 0, slices: 1, .. })));
        assert!(matches!(
            slot(&views::srv(Some(&one_slice.viewed), None), one(one_slice)).read,
            View::Texture(Tex { dim: TexDim::D2, .. })
        ));
        let depth = texture_at(DIMENSION_TEXTURE2D, 64, 64, 1, 1, 44);
        let stencil = SrvDesc { format: 47, dimension: 4, mapping: DEFAULT_MAPPING, _pad: 0, view: [0, u32::MAX, 0, 0, 0, 0] };
        let t = slot(&views::srv(Some(&depth.viewed), Some(&stencil)), one(depth));
        assert!(matches!(t.read, View::Texture(Tex { format: 47, plane: 1, .. })), "{t:?}");
        assert_eq!(t.write, View::Null, "a stencil plane isn't written through a UAV");
        let depth_view = SrvDesc { format: 46, ..stencil };
        assert!(matches!(
            slot(&views::srv(Some(&depth.viewed), Some(&depth_view)), one(depth)).read,
            View::Texture(Tex { format: 46, plane: 0, .. })
        ));
    }

    #[test]
    fn msaa_has_no_write_view_and_a_volume_writes_its_w_range() {
        let ms = Target {
            viewed: Viewed { samples: 4, ..texture_at(DIMENSION_TEXTURE2D, 64, 64, 1, 1, R8G8B8A8_UNORM).viewed },
            ..texture_at(DIMENSION_TEXTURE2D, 64, 64, 1, 1, R8G8B8A8_UNORM)
        };
        let t = slot(&views::srv(Some(&ms.viewed), None), one(ms));
        assert!(matches!(t.read, View::Texture(Tex { dim: TexDim::D2Ms, mips: 1, .. })));
        assert_eq!(t.write, View::Null);
        let vol = texture_at(DIMENSION_TEXTURE3D, 64, 64, 32, 1, R8G8B8A8_UNORM);
        let u = UavDesc { format: R8G8B8A8_UNORM, dimension: 8, view: [0, 4, 8, 0, 0, 0, 0, 0] };
        let t = slot(&views::uav(Some(&vol.viewed), Some(&u)), one(vol));
        assert!(matches!(t.write, View::Texture(Tex { dim: TexDim::D3, first_slice: 4, slices: 8, .. })));
        let whole = slot(&views::srv(Some(&vol.viewed), None), one(vol));
        assert!(matches!(whole.write, View::Texture(Tex { dim: TexDim::D3, first_slice: 0, slices: 32, .. })));
    }

    #[test]
    fn junk_is_a_null_mirror() {
        let r = buffer_at(0x4_0000_0000, 0x1_0000, 0);
        assert_eq!(slot(&words([0; 8]), one(r)), Twins::NULL);
        assert_eq!(slot(&words([u32::MAX; 8]), one(r)), Twins::NULL);
        assert_eq!(sampler(&[u32::MAX; 4]), None);
    }

    #[test]
    fn a_samplers_twin_drops_only_its_depth_comparison() {
        let s = Sampler {
            filter: 0x95,
            address: [1, 2, 3],
            mip_lod_bias: 0.5,
            max_anisotropy: 1,
            comparison: 4,
            border: [1.0; 4],
            min_lod: 0.0,
            max_lod: 8.0,
        };
        assert_eq!(without_comparison(s), Sampler { filter: 0x15, comparison: 1, ..s });
        let min = Sampler { filter: 0x115, ..s };
        assert_eq!(without_comparison(min).filter, 0x115, "a minimum reduction isn't a comparison");
    }

    #[test]
    fn samplers_come_back_as_the_desc_they_were_made_from() {
        let d = SamplerDesc {
            filter: 0x15,
            address: [1, 3, 4],
            mip_lod_bias: -1.5,
            max_anisotropy: 1,
            comparison: 1,
            border: [0.0, 0.0, 0.0, 1.0],
            min_lod: 0.5,
            max_lod: 8.0,
        };
        let s = sampler(&views::sampler(&d)).unwrap();
        assert_eq!(
            s,
            Sampler {
                filter: 0x15,
                address: [1, 3, 4],
                mip_lod_bias: -1.5,
                max_anisotropy: 1,
                comparison: 1,
                border: [0.0, 0.0, 0.0, 1.0],
                min_lod: 0.5,
                max_lod: 8.0
            }
        );
        let compare = sampler(&views::sampler(&SamplerDesc { filter: 0x95, comparison: 2, ..d })).unwrap();
        assert_eq!((compare.filter, compare.comparison), (0x95, 2));
        let aniso = sampler(&views::sampler(&SamplerDesc { filter: 0x55, max_anisotropy: 8, ..d })).unwrap();
        assert_eq!((aniso.filter, aniso.max_anisotropy), (0x55, 8));
        let max = sampler(&views::sampler(&SamplerDesc { filter: 0x195, ..d })).unwrap();
        assert_eq!(max.filter, 0x195);
    }
}
