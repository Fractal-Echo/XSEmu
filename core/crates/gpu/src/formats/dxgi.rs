//! DXGI formats on the console's GPU: the GFX10 format a T# or V# names for each DXGI format, its
//! element size, and the component order the descriptor's DST_SEL gives it.
//!
//! The table follows AME's (`src/xbox/d3d12/descriptors.cpp`, `kDxgiFormats`, and `device.cpp`,
//! `gfx10FormatFromDxgi`; public domain, see THIRD_PARTY.md), with its Vulkan column dropped. The
//! GFX10 values are the ones Mesa's `gfx10-rsrc.json` lists.

use super::descriptors::{DstSel, SEL_0, SEL_1, SEL_W, SEL_X, SEL_Y, SEL_Z};

/// A depth format (or a view of a depth format's depth plane).
pub const DEPTH: u8 = 1;
/// A format with a stencil plane.
pub const STENCIL: u8 = 2;
/// Block compressed: `bytes` is per 4x4 block.
pub const BLOCK_COMPRESSED: u8 = 4;

/// One DXGI format on the console's GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    /// The GFX10 image format a T# names.
    pub gfx10: u16,
    /// Bytes per element, or per 4x4 block when block compressed.
    pub bytes: u8,
    /// Where each of the view's components comes from.
    pub dst_sel: DstSel,
    pub flags: u8,
}

const XYZW: DstSel = [SEL_X, SEL_Y, SEL_Z, SEL_W];
const BGRA: DstSel = [SEL_Z, SEL_Y, SEL_X, SEL_W];
const BGRX: DstSel = [SEL_Z, SEL_Y, SEL_X, SEL_1];
const ALPHA_ONLY: DstSel = [SEL_0, SEL_0, SEL_0, SEL_X];
const DEPTH_ONLY: DstSel = [SEL_X, SEL_0, SEL_0, SEL_1];

const NONE: Format = Format { gfx10: 0, bytes: 0, dst_sel: XYZW, flags: 0 };

const fn f(gfx10: u16, bytes: u8) -> Format {
    Format { gfx10, bytes, dst_sel: XYZW, flags: 0 }
}

const fn sel(gfx10: u16, bytes: u8, dst_sel: DstSel, flags: u8) -> Format {
    Format { gfx10, bytes, dst_sel, flags }
}

const fn bc(gfx10: u16, bytes: u8) -> Format {
    Format { gfx10, bytes, dst_sel: XYZW, flags: BLOCK_COMPRESSED }
}

/// Indexed by DXGI format. A typeless format takes its family's UNORM or UINT member: every view of
/// the same size reads the same memory.
const TABLE: [Format; 121] = {
    let mut t = [NONE; 121];
    t[1] = f(75, 16);
    t[2] = f(77, 16);
    t[3] = f(75, 16);
    t[4] = f(76, 16);
    t[5] = f(72, 12);
    t[6] = f(74, 12);
    t[7] = f(72, 12);
    t[8] = f(73, 12);
    t[9] = f(65, 8);
    t[10] = f(71, 8);
    t[11] = f(65, 8);
    t[12] = f(69, 8);
    t[13] = f(66, 8);
    t[14] = f(70, 8);
    t[15] = f(62, 8);
    t[16] = f(64, 8);
    t[17] = f(62, 8);
    t[18] = f(63, 8);
    t[19] = sel(22, 8, XYZW, DEPTH | STENCIL);
    t[20] = t[19];
    t[21] = sel(22, 8, DEPTH_ONLY, DEPTH | STENCIL);
    t[22] = sel(5, 8, [SEL_0, SEL_X, SEL_0, SEL_1], DEPTH | STENCIL);
    t[23] = f(50, 4);
    t[24] = f(50, 4);
    t[25] = f(54, 4);
    t[26] = f(36, 4);
    t[27] = f(56, 4);
    t[28] = f(56, 4);
    t[29] = f(130, 4);
    t[30] = f(60, 4);
    t[31] = f(57, 4);
    t[32] = f(61, 4);
    t[33] = f(23, 4);
    t[34] = f(29, 4);
    t[35] = f(23, 4);
    t[36] = f(27, 4);
    t[37] = f(24, 4);
    t[38] = f(28, 4);
    t[39] = f(20, 4);
    t[40] = sel(22, 4, XYZW, DEPTH);
    t[41] = f(22, 4);
    t[42] = f(20, 4);
    t[43] = f(21, 4);
    t[44] = sel(141, 4, XYZW, DEPTH | STENCIL);
    t[45] = t[44];
    t[46] = sel(141, 4, DEPTH_ONLY, DEPTH | STENCIL);
    t[47] = sel(142, 4, [SEL_0, SEL_Y, SEL_0, SEL_1], DEPTH | STENCIL);
    t[48] = f(14, 2);
    t[49] = f(14, 2);
    t[50] = f(18, 2);
    t[51] = f(15, 2);
    t[52] = f(19, 2);
    t[53] = f(7, 2);
    t[54] = f(13, 2);
    t[55] = sel(7, 2, XYZW, DEPTH);
    t[56] = f(7, 2);
    t[57] = f(11, 2);
    t[58] = f(8, 2);
    t[59] = f(12, 2);
    t[60] = f(1, 1);
    t[61] = f(1, 1);
    t[62] = f(5, 1);
    t[63] = f(2, 1);
    t[64] = f(6, 1);
    t[65] = sel(1, 1, ALPHA_ONLY, 0);
    t[67] = f(132, 4);
    t[70] = bc(169, 8);
    t[71] = t[70];
    t[72] = bc(170, 8);
    t[73] = bc(171, 16);
    t[74] = t[73];
    t[75] = bc(172, 16);
    t[76] = bc(173, 16);
    t[77] = t[76];
    t[78] = bc(174, 16);
    t[79] = bc(175, 8);
    t[80] = t[79];
    t[81] = bc(176, 8);
    t[82] = bc(177, 16);
    t[83] = t[82];
    t[84] = bc(178, 16);
    t[85] = sel(133, 2, [SEL_Z, SEL_Y, SEL_X, SEL_1], 0);
    t[86] = sel(134, 2, BGRA, 0);
    t[87] = sel(56, 4, BGRA, 0);
    t[88] = sel(56, 4, BGRX, 0);
    t[90] = sel(56, 4, BGRA, 0);
    t[91] = sel(130, 4, BGRA, 0);
    t[92] = sel(56, 4, BGRX, 0);
    t[93] = sel(130, 4, BGRX, 0);
    t[94] = bc(179, 16);
    t[95] = t[94];
    t[96] = bc(180, 16);
    t[97] = bc(181, 16);
    t[98] = t[97];
    t[99] = bc(182, 16);
    t[115] = sel(136, 2, BGRA, 0);
    t[118] = sel(7, 2, XYZW, DEPTH | STENCIL);
    t[119] = sel(7, 2, DEPTH_ONLY, DEPTH | STENCIL);
    t[120] = sel(5, 2, [SEL_0, SEL_X, SEL_0, SEL_1], DEPTH | STENCIL);
    t
};

/// The console's view of DXGI format `dxgi`; none for a format the GPU can't sample.
pub fn format(dxgi: u32) -> Option<&'static Format> {
    TABLE.get(dxgi as usize).filter(|f| f.gfx10 != 0)
}

/// The GFX10 buffer format of a typed buffer view of `dxgi`; 0 (invalid) for a format no typed
/// buffer reads: typeless, depth, packed 16-bit, block compressed, sRGB and BGRA formats.
pub fn buffer_format(dxgi: u32) -> u32 {
    match dxgi {
        2 | 3 | 4 | 6 | 7 | 8 | 10 | 11 | 12 | 13 | 14 | 16 | 17 | 18 | 24 | 25 | 26 | 28 | 30 | 31 | 32 | 34 | 35 | 36 | 37 | 38 | 41
        | 42 | 43 | 49 | 50 | 51 | 52 | 54 | 56 | 57 | 58 | 59 | 61 | 62 | 63 | 64 => format(dxgi).map_or(0, |f| u32::from(f.gfx10)),
        _ => 0,
    }
}

/// The first colour DXGI format whose T# format is `gfx10`, for a T# no resource describes; 0 for
/// none.
pub fn dxgi_for_gfx10(gfx10: u32) -> u32 {
    (1..TABLE.len() as u32).find(|&i| format(i).is_some_and(|f| u32::from(f.gfx10) == gfx10 && f.flags & DEPTH == 0)).unwrap_or(0)
}

/// The typeless formats that head a family, with the members a resource of that format can be viewed
/// as. A resource made in a typed format is viewed in that format only.
const FAMILIES: &[(u32, &[u32])] = &[
    (1, &[2, 3, 4]),
    (5, &[6, 7, 8]),
    (9, &[10, 11, 12, 13, 14]),
    (15, &[16, 17, 18]),
    (19, &[20, 21, 22]),
    (23, &[24, 25]),
    (27, &[28, 29, 30, 31, 32]),
    (33, &[34, 35, 36, 37, 38]),
    (39, &[40, 41, 42, 43]),
    (44, &[45, 46, 47]),
    (48, &[49, 50, 51, 52]),
    (53, &[54, 55, 56, 57, 58, 59]),
    (60, &[61, 62, 63, 64]),
    (70, &[71, 72]),
    (73, &[74, 75]),
    (76, &[77, 78]),
    (79, &[80, 81]),
    (82, &[83, 84]),
    (90, &[87, 91]),
    (92, &[88, 93]),
    (94, &[95, 96]),
    (97, &[98, 99]),
];

/// Depth formats only a depth-stencil view takes.
fn depth_target_only(dxgi: u32) -> bool {
    matches!(dxgi, 20 | 40 | 45 | 55)
}

/// The typeless family of a depth format, which the host makes depth resources in so shaders can
/// read them as the console's do; none for any other format.
pub fn typeless_depth(dxgi: u32) -> Option<u32> {
    match dxgi {
        20 => Some(19),
        40 => Some(39),
        45 | 118 => Some(44),
        55 => Some(53),
        _ => None,
    }
}

/// The host depth format a depth-stencil view or pipeline of the console's depth format `dxgi` names: the console's
/// own `D16_UNORM_S8_UINT`, which the host lacks, is stored as `D24_UNORM_S8_UINT` ([`typeless_depth`]); every other
/// format is its own.
pub fn host_depth(dxgi: u32) -> u32 {
    if dxgi == D16_UNORM_S8_UINT { 45 } else { dxgi }
}

/// The console's 16-bit depth format with a stencil plane, and its views of the depth and the stencil plane.
pub const D16_UNORM_S8_UINT: u32 = 118;
const R16_UNORM_X8_TYPELESS: u32 = 119;
const X16_TYPELESS_G8_UINT: u32 = 120;

/// The console's views of a [`D16_UNORM_S8_UINT`] texture's depth and stencil planes, by the member of the host's
/// `R24G8_TYPELESS` family, where the texture is stored, that reads each.
const STORED_DEPTH_VIEWS: [(u32, u32); 2] = [(R16_UNORM_X8_TYPELESS, 46), (X16_TYPELESS_G8_UINT, 47)];

/// The member of the host's `R24G8_TYPELESS` family a view of a [`D16_UNORM_S8_UINT`] texture stored in it reads as,
/// for the GFX10 format `gfx10` of the console's view of its depth or its stencil plane. The host's own D24S8
/// textures take these views too, which the console never asks of them.
fn stored_depth_view(gfx10: u32, resource: u32) -> Option<u32> {
    if resource != 44 {
        return None;
    }
    STORED_DEPTH_VIEWS.into_iter().find(|&(console, _)| reads_as(console, gfx10)).map(|(_, host)| host)
}

/// The console view of a [`D16_UNORM_S8_UINT`] plane a host view in `view` reads for the GFX10 format `gfx10`; none
/// where the view reads `gfx10` itself.
fn stored_depth_console(gfx10: u32, view: u32) -> Option<u32> {
    STORED_DEPTH_VIEWS
        .into_iter()
        .find(|&(console, host)| host == view && reads_as(console, gfx10) && !reads_as(view, gfx10))
        .map(|(console, _)| console)
}

/// Formats the console renders to and writes through UAVs that the host doesn't take for both, by the host format
/// a texture of one is stored in when the title renders to or writes it: a wider format holding the same colour
/// channels, and whether the console's format has alpha too. The host has no typed UAVs of the shared exponent or
/// of the 16-bit BGR formats, and renders to the 16-bit ones only where the adapter says so. The store keeps more
/// precision than the console's format: a pass blending against it sees unquantised values (a 1-bit alpha too).
const RENDERED_AS: &[(u32, u32, bool)] = &[(67, 10, false), (85, 28, false), (86, 28, true), (115, 28, true)];

/// The host format a texture of `dxgi` the title renders to or writes through UAVs is stored in, where the host
/// can do neither with `dxgi` itself; none for every other format.
pub fn rendered_as(dxgi: u32) -> Option<u32> {
    RENDERED_AS.iter().find(|&&(console, ..)| console == dxgi).map(|&(_, host, _)| host)
}

/// Whether a texture of `dxgi` the title renders to is stored in a [`rendered_as`] format with an alpha its own
/// format lacks, which the console reads as 1.
pub fn stored_without_alpha(dxgi: u32) -> bool {
    RENDERED_AS.iter().any(|&(console, _, alpha)| console == dxgi && !alpha)
}

/// The console format a view in `view`, the format [`view_format`] gave for the GFX10 format `gfx10`, reads a
/// texture stored in a [`rendered_as`] format as; none for a view of a texture in its own format.
fn stored_as(gfx10: u32, view: u32) -> Option<(u32, bool)> {
    RENDERED_AS
        .iter()
        .find(|&&(console, host, _)| host == view && reads_as(console, gfx10) && !reads_as(view, gfx10))
        .map(|&(console, _, alpha)| (console, alpha))
}

/// The channels a T# selects (`dst_sel`) as a view of `view`, the format [`view_format`] gave for the GFX10 format
/// `gfx10`, reads them: as selected, or for a texture stored as a [`rendered_as`] format with alpha, which the
/// console's format lacks, read as 1.
pub fn view_selects(gfx10: u32, view: u32, dst_sel: DstSel) -> DstSel {
    let no_alpha = stored_as(gfx10, view).is_some_and(|(_, alpha)| !alpha);
    if no_alpha { dst_sel.map(|s| if s == SEL_W { SEL_1 } else { s }) } else { dst_sel }
}

/// Where each channel a view in `view` returns sits in the GFX10 format `gfx10`'s components, the order a T#'s
/// `dst_sel` selects from: the view format's own, or for a texture stored as a [`rendered_as`] format (or a
/// [`D16_UNORM_S8_UINT`] plane) the console format's, since the host returns the stored texture's channels where the
/// console format's view does.
pub fn view_source(gfx10: u32, view: u32) -> DstSel {
    let own = stored_as(gfx10, view).map(|(console, _)| console).or_else(|| stored_depth_console(gfx10, view)).unwrap_or(view);
    format(own).map_or(XYZW, |f| f.dst_sel)
}

fn reads_as(dxgi: u32, gfx10: u32) -> bool {
    format(dxgi).is_some_and(|f| u32::from(f.gfx10) == gfx10)
}

/// A view format that reads a depth-stencil format's stencil plane (plane 1).
pub fn is_stencil_view(dxgi: u32) -> bool {
    matches!(dxgi, 22 | 47)
}

/// The format a shader view of a host resource in `resource` (a DXGI format) takes to read the
/// GFX10 format `gfx10`: the resource's own, for a typeless resource the member of its family
/// that reads as `gfx10` (for a [`D16_UNORM_S8_UINT`] texture stored as `R24G8_TYPELESS`, the member reading its
/// depth or stencil plane), or for a resource in a [`rendered_as`] format of a format that reads as `gfx10` the
/// resource's own. None when the host can't view the resource that way.
pub fn view_format(gfx10: u32, resource: u32) -> Option<u32> {
    let reads = |v: u32| reads_as(v, gfx10) && !depth_target_only(v);
    if FAMILIES.iter().all(|&(head, _)| head != resource) {
        let stored = RENDERED_AS.iter().any(|&(console, host, _)| host == resource && reads(console));
        return (reads(resource) || stored).then_some(resource);
    }
    let member = FAMILIES.iter().find(|&&(head, _)| head == resource)?.1.iter().copied().find(|&v| reads(v));
    member.or_else(|| stored_depth_view(gfx10, resource))
}

/// The typed members of typeless family `head`, which its views name; none for a typed format.
pub fn family_members(head: u32) -> Option<&'static [u32]> {
    FAMILIES.iter().find(|&&(h, _)| h == head).map(|f| f.1)
}

/// The DXGI format of a typed buffer view whose V# names GFX10 buffer format `gfx10`.
pub fn typed_buffer_format(gfx10: u32) -> Option<u32> {
    (1..TABLE.len() as u32).find(|&v| gfx10 != 0 && buffer_format(v) == gfx10)
}

/// Whether `gfx10` is an image format some DXGI format maps to.
pub fn is_known_image_format(gfx10: u32) -> bool {
    gfx10 != 0 && TABLE.iter().any(|f| u32::from(f.gfx10) == gfx10)
}

#[cfg(test)]
mod tests {
    use super::*;

    const R8G8B8A8_UNORM: u32 = 28;
    const R16G16B16A16_FLOAT: u32 = 10;
    const B8G8R8A8_UNORM: u32 = 87;
    const BC1_UNORM: u32 = 71;
    const R32_FLOAT: u32 = 41;
    const D32_FLOAT: u32 = 40;
    const R32G32B32A32_FLOAT: u32 = 2;

    #[test]
    fn depth_formats_are_members_of_their_typeless_family() {
        for depth in [20, 40, 45, 55] {
            let head = typeless_depth(depth).unwrap();
            assert!(family_members(head).unwrap().contains(&depth), "{depth} in {head}");
        }
        assert_eq!(typeless_depth(R32_FLOAT), None);
        assert_eq!(family_members(R8G8B8A8_UNORM), None);
    }

    #[test]
    fn dxgi_formats_name_their_gfx10_formats() {
        assert_eq!(format(R8G8B8A8_UNORM).unwrap().gfx10, 56);
        assert_eq!(format(R32G32B32A32_FLOAT).unwrap().gfx10, 77);
        assert_eq!(format(R32_FLOAT).unwrap().gfx10, 22);
        let bgra = format(B8G8R8A8_UNORM).unwrap();
        assert_eq!((bgra.gfx10, bgra.dst_sel), (56, BGRA));
        let bc1 = format(BC1_UNORM).unwrap();
        assert_eq!((bc1.gfx10, bc1.bytes, bc1.flags), (169, 8, BLOCK_COMPRESSED));
        assert_eq!(format(D32_FLOAT).unwrap().flags, DEPTH);
        assert_eq!(format(0), None);
        assert_eq!(format(89), None);
        assert_eq!(format(1000), None);
    }

    #[test]
    fn gfx10_formats_lead_back_to_a_colour_format() {
        assert_eq!(dxgi_for_gfx10(77), R32G32B32A32_FLOAT);
        assert_eq!(dxgi_for_gfx10(169), 70);
        assert_eq!(dxgi_for_gfx10(22), R32_FLOAT, "not the depth formats before it");
        assert_eq!(dxgi_for_gfx10(0), 0);
        assert_eq!(dxgi_for_gfx10(500), 0);
        for dxgi in 1..TABLE.len() as u32 {
            if let Some(f) = format(dxgi).filter(|f| f.flags & DEPTH == 0) {
                assert_eq!(format(dxgi_for_gfx10(u32::from(f.gfx10))).unwrap().gfx10, f.gfx10);
            }
        }
    }

    #[test]
    fn buffer_formats_are_the_image_formats_of_typed_colour_formats() {
        assert_eq!(buffer_format(R8G8B8A8_UNORM), 56);
        assert_eq!(buffer_format(R32G32B32A32_FLOAT), 77);
        assert_eq!(buffer_format(27), 0, "typeless");
        assert_eq!(buffer_format(B8G8R8A8_UNORM), 0);
        assert_eq!(buffer_format(BC1_UNORM), 0);
        for dxgi in 0..TABLE.len() as u32 {
            let b = buffer_format(dxgi);
            assert!(b <= 77, "a buffer format fits seven bits and the buffer range");
            if b != 0 {
                assert_eq!(b, u32::from(format(dxgi).unwrap().gfx10));
            }
        }
    }

    #[test]
    fn a_shared_exponent_texture_the_title_renders_is_read_from_its_wider_store() {
        assert_eq!(rendered_as(67), Some(R16G16B16A16_FLOAT));
        assert_eq!(rendered_as(R8G8B8A8_UNORM), None);
        assert_eq!(view_format(132, R16G16B16A16_FLOAT), Some(R16G16B16A16_FLOAT));
        assert_eq!(view_format(132, 67), Some(67), "a texture only read stays in its own format");
        assert_eq!(view_selects(132, R16G16B16A16_FLOAT, XYZW), [SEL_X, SEL_Y, SEL_Z, SEL_1], "no alpha: it reads as 1");
        let own = u32::from(format(R16G16B16A16_FLOAT).unwrap().gfx10);
        assert_eq!(view_selects(own, R16G16B16A16_FLOAT, XYZW), XYZW, "the wide format read as itself keeps its alpha");
        assert_eq!(view_selects(132, 67, XYZW), XYZW, "a texture only read is its own format");
        for &(console, ..) in RENDERED_AS {
            assert!(matches!(format(console).unwrap().bytes, 2 | 4), "the footprints' stand-ins, R16_UINT and R32_UINT");
        }
    }

    #[test]
    fn sixteen_bit_bgr_targets_are_stored_as_rgba8_and_read_in_the_consoles_channel_order() {
        for (console, gfx10, alpha) in [(85, 133, false), (86, 134, true), (115, 136, true)] {
            assert_eq!(rendered_as(console), Some(R8G8B8A8_UNORM));
            assert_eq!(stored_without_alpha(console), !alpha);
            assert_eq!(view_format(gfx10, R8G8B8A8_UNORM), Some(R8G8B8A8_UNORM), "{console}: read from its store");
            let own = format(console).unwrap().dst_sel;
            assert_eq!(view_source(gfx10, R8G8B8A8_UNORM), own, "{console}: the store keeps the console format's channels");
            let read = view_selects(gfx10, R8G8B8A8_UNORM, own);
            assert_eq!(read[3], if alpha { own[3] } else { SEL_1 }, "{console}: alpha");
        }
        assert_eq!(view_source(56, R8G8B8A8_UNORM), XYZW, "an RGBA8 texture read as itself");
        assert_eq!(view_source(132, R16G16B16A16_FLOAT), format(67).unwrap().dst_sel);
        assert!(stored_without_alpha(67));
        assert!(!stored_without_alpha(R8G8B8A8_UNORM));
    }

    #[test]
    fn the_consoles_d16_s8_depth_is_stored_as_d24_s8_and_its_planes_read_through_that_family() {
        assert_eq!(typeless_depth(D16_UNORM_S8_UINT), Some(44));
        assert_eq!(host_depth(D16_UNORM_S8_UINT), 45);
        assert_eq!(host_depth(40), 40);
        let depth = u32::from(format(R16_UNORM_X8_TYPELESS).unwrap().gfx10);
        let stencil = u32::from(format(X16_TYPELESS_G8_UINT).unwrap().gfx10);
        assert_eq!(view_format(depth, 44), Some(46), "the depth plane, as R24_UNORM_X8_TYPELESS");
        assert_eq!(view_format(stencil, 44), Some(47), "the stencil plane, as X24_TYPELESS_G8_UINT");
        assert!(is_stencil_view(47));
        assert_eq!(view_source(depth, 46), format(R16_UNORM_X8_TYPELESS).unwrap().dst_sel);
        let stencil_source = view_source(stencil, 47);
        assert_eq!(stencil_source[1], SEL_X, "the stencil, in the console view's X, read from the host view's green");
        assert_eq!(view_source(142, 47), format(47).unwrap().dst_sel, "the host's own stencil view keeps its order");
        assert_eq!(view_format(depth, 39), None, "only from the family the depth is stored in");
        assert_eq!(view_format(141, 44), Some(46), "the host's own D24S8 views stay as they were");
    }

    #[test]
    fn views_cast_only_within_a_typeless_family() {
        assert_eq!(view_format(56, R8G8B8A8_UNORM), Some(R8G8B8A8_UNORM));
        assert_eq!(view_format(130, R8G8B8A8_UNORM), None, "a typed resource isn't read as sRGB");
        assert_eq!(view_format(130, 27), Some(29));
        assert_eq!(view_format(56, 27), Some(R8G8B8A8_UNORM));
        assert_eq!(view_format(22, 39), Some(R32_FLOAT), "the depth format itself takes no shader view");
        assert_eq!(view_format(22, 40), None);
        assert_eq!(view_format(141, 44), Some(46));
        assert_eq!(view_format(56, 90), Some(B8G8R8A8_UNORM));
        for &(head, members) in FAMILIES {
            for &m in members {
                if let Some(f) = format(m).filter(|_| !depth_target_only(m)) {
                    assert!(view_format(u32::from(f.gfx10), head).is_some(), "{m} of {head}");
                }
            }
        }
    }

    #[test]
    fn typed_buffer_formats_lead_back_to_a_dxgi_format() {
        assert_eq!(typed_buffer_format(56), Some(R8G8B8A8_UNORM));
        assert_eq!(typed_buffer_format(22), Some(R32_FLOAT));
        assert_eq!(typed_buffer_format(0), None);
        for dxgi in 1..TABLE.len() as u32 {
            let b = buffer_format(dxgi);
            if b != 0 {
                assert_eq!(buffer_format(typed_buffer_format(b).unwrap()), b);
            }
        }
    }
}
