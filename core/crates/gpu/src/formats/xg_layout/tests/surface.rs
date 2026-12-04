//! `Surface` against the console: layouts and element addresses captured from the console's own
//! `xg_xs` (TuxBox's `runtime/xg/guest.cpp` at c1139ab, from the module with SHA-256 fee85ef8…),
//! the ABI's field offsets, and offsets and coordinates mapping back to each other.
use super::*;

const FNV: u64 = 0xcbf2_9ce4_8422_2325;

fn fnv(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn bytes<T>(value: &T) -> &[u8] {
    // SAFETY: the ABI records have no implicit padding (their sizes are asserted), so every byte is
    // initialised.
    unsafe { core::slice::from_raw_parts((value as *const T).cast::<u8>(), size_of::<T>()) }
}

fn desc_2d(width: u64, height: u32, slices: u16, mips: u16, format: u32, layout: u32, flags: u32) -> Desc {
    Desc { dimension: 3, alignment: 0, width, height, slices, mips, format, samples: 1, quality: 0, layout, flags }
}

const BOTH: [Hardware; 2] = [Hardware::Version3, Hardware::Lockhart];
const LINEAR: u32 = 0x100;
const STANDARD_4K: u32 = 0x105;

#[test]
fn the_consoles_reference_layouts() {
    // (width, height, mips, format, layout, size, alignment, FNV-1a of plane 0's 0x6C8 bytes)
    let samples = [
        (37, 13, 1, 28, LINEAR, 3328, 256, 0xfc44_98b1_76d2_d5d7_u64),
        (37, 13, 1, 28, STANDARD_4K, 8192, 4096, 0x4622_024b_bf0f_7ee3),
        (128, 128, 5, 28, STANDARD_4K, 90112, 4096, 0x58f8_2e9a_a984_37a7),
        (65, 33, 3, 98, STANDARD_4K, 16384, 4096, 0x5c5b_2571_3074_b21f),
    ];
    for hardware in BOTH {
        for (w, h, mips, format, layout, size, alignment, plane_hash) in samples {
            let surface = Surface::from_desc(&desc_2d(w, h, 1, mips, format, layout, 0), hardware).unwrap();
            let l = surface.layout();
            let case = format!("{w}x{h} format {format} layout {layout:#x} {hardware:?}");
            assert_eq!((l.bytes, l.alignment, l.mips, l.plane_count), (size, alignment, u32::from(mips), 1), "{case}");
            assert_eq!((surface.size(), surface.alignment()), (size, alignment), "{case}");
            assert_eq!(fnv(FNV, bytes(&l.planes[0])), plane_hash, "{case}");
        }
    }
}

/// FNV-1a of the whole layout, then of every element's offset (little-endian u64) in mip, slice,
/// row and column order, as the console answered them.
fn hashes(surface: &Surface, desc: &Desc) -> (u64, u64) {
    let layout = surface.layout();
    let block = if matches!(desc.format, 70..=84 | 94..=99) { 4 } else { 1 };
    let mut hash = FNV;
    for mip in 0..u32::from(desc.mips) {
        let w = (u32::try_from(desc.width).unwrap() >> mip).max(1).div_ceil(block);
        let h = (desc.height >> mip).max(1).div_ceil(block);
        for slice in 0..u32::from(desc.slices) {
            for y in 0..h {
                for x in 0..w {
                    let e = surface.element_offset(0, mip, u64::from(x), y, slice, 0).unwrap();
                    assert!(e.bit == 0 && e.offset < layout.bytes);
                    hash = fnv(hash, &e.offset.to_le_bytes());
                }
            }
        }
    }
    (fnv(FNV, bytes(&layout)), hash)
}

/// Width, height, mips, slices, layout hash, address hash.
type Shape = (u64, u32, u16, u16, u64, u64);

#[test]
fn the_consoles_element_addresses() {
    // (width, height, mips, slices, layout hash, address hash) per storage class, linear then 4 KiB
    // standard, and the formats each answers for.
    let pixel = [
        (513, 257, 5, 1, 0xa21a_a988_236a_8804_u64, 0x0fb6_d256_e228_228b_u64),
        (261, 183, 5, 1, 0x245d_af2a_a868_8834, 0xac27_7f5a_5410_c3ea),
    ];
    let bc1 =
        [(259, 139, 8, 1, 0xadcd_43e0_eec0_1d8a, 0x4684_3455_3d0d_f774), (259, 139, 8, 1, 0xc174_44c6_6627_cfdf, 0x2a9d_1b90_8bb3_6ae0)];
    let bc7 =
        [(128, 128, 5, 1, 0xcb61_61b6_0b4a_aca3, 0x86e3_e5ec_57ee_e485), (65, 33, 5, 1, 0xd3c7_23b2_5c93_d3f2, 0x6e05_6f26_dbe7_73ba)];
    let r8 =
        [(259, 139, 8, 1, 0x4649_f7d0_fc45_4209, 0x24d3_c1b3_f784_2cac), (259, 139, 8, 1, 0x7068_b9c5_e5f2_d291, 0x3c72_2d34_b146_d88e)];
    let rg8 =
        [(259, 139, 8, 1, 0xacbb_7750_0086_091e, 0xa13e_ed57_cdb1_e079), (259, 139, 8, 1, 0x0430_30eb_e80f_4ef9, 0x6b28_338e_a87c_09e0)];
    let rgba16 =
        [(259, 139, 8, 1, 0xa832_2146_33c6_8ee1, 0x27eb_3630_322e_38fa), (259, 139, 8, 1, 0xb461_fa87_6fc8_0756, 0x7d46_3f89_365b_f693)];
    let rgba32 =
        [(259, 139, 8, 1, 0x90dd_37a0_5cd9_c0df, 0xaa3d_fe79_e51a_39ff), (259, 139, 8, 1, 0x5df7_6e43_e09a_358b, 0x11ce_489f_babf_2a1b)];
    let pixels = [23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 41, 42, 43, 87, 88, 90, 91, 92, 93];
    let families: [(&[u32], _); 7] = [
        (&[1, 2, 3, 4], rgba32),
        (&[9, 10, 11, 12, 13, 14, 15, 16, 17, 18], rgba16),
        (&[48, 49, 50, 51, 52, 53, 54, 56, 57, 58, 59], rg8),
        (&[60, 61, 62, 63, 64, 65], r8),
        (&pixels, pixel),
        (&[70, 71, 72, 79, 80, 81], bc1),
        (&[73, 74, 75, 76, 77, 78, 82, 83, 84, 94, 95, 96, 97, 98, 99], bc7),
    ];
    let mut cases: Vec<(u32, u32, Shape)> = Vec::new();
    for (formats, [linear, tiled]) in families {
        for &format in formats {
            cases.push((format, LINEAR, linear));
            cases.push((format, STANDARD_4K, tiled));
        }
    }
    // Shapes a title asked for at startup, and a linear BC1 array.
    cases.extend([
        (70, LINEAR, (136, 37, 7, 3, 0x1227_553f_1b61_3930, 0x89f4_6509_c822_1452)),
        (28, STANDARD_4K, (1, 29, 5, 1, 0x00f4_582d_b4b8_c65d, 0xfed8_254f_f0c5_da20)),
        (70, STANDARD_4K, (128, 128, 8, 6, 0xcda1_2480_bfc1_8448, 0x1d1f_aa84_1e5c_b615)),
        (61, STANDARD_4K, (512, 256, 1, 1, 0x8c18_10f5_e071_776d, 0xbc04_8270_3c2e_fb25)),
        (10, STANDARD_4K, (256, 1792, 1, 1, 0x26c5_cba6_2128_1816, 0x7cd1_e3b5_f8f5_e725)),
        (70, STANDARD_4K, (32, 32, 6, 1, 0x0858_c6a6_3271_c580, 0x248b_06de_fc15_ebde)),
        (90, STANDARD_4K, (32, 32, 6, 1, 0xd728_c9bb_c3fe_5a7a, 0xf62c_0a92_1298_35b4)),
        (90, STANDARD_4K, (843, 5, 1, 1, 0x3d34_d55e_54e1_d625, 0x7f4f_57f9_3740_3266)),
        (76, STANDARD_4K, (512, 512, 10, 1, 0xf413_ec39_da33_c570, 0x43df_5941_0821_1cfe)),
        (83, STANDARD_4K, (256, 256, 9, 1, 0x14d2_0256_7f7b_f616, 0xeacc_c2ed_7a2c_7afe)),
    ]);
    assert_eq!(cases.len(), 2 * 78 + 10);
    for hardware in BOTH {
        for &(format, layout, (w, h, mips, slices, layout_hash, address_hash)) in &cases {
            let desc = desc_2d(w, h, slices, mips, format, layout, 0);
            let surface = Surface::from_desc(&desc, hardware).unwrap();
            let case = format!("{w}x{h}x{slices} mips {mips} format {format} layout {layout:#x} {hardware:?}");
            assert_eq!(hashes(&surface, &desc), (layout_hash, address_hash), "{case}");
        }
    }
}

#[test]
fn the_abi_records_sit_where_the_console_reads_them() {
    use core::mem::offset_of;
    assert_eq!((size_of::<Layout>(), offset_of!(Layout, planes), offset_of!(Layout, dimension)), (0x1b40, 0x18, 0x1b38));
    assert_eq!(size_of::<Plane>(), 0x6c8);
    let plane = [
        offset_of!(Plane, color_plane),
        offset_of!(Plane, size),
        offset_of!(Plane, slice_bytes),
        offset_of!(Plane, offset),
        offset_of!(Plane, alignment),
        offset_of!(Plane, element_bytes),
        offset_of!(Plane, unpacked_mips),
        offset_of!(Plane, tail_mips),
        offset_of!(Plane, mips),
    ];
    assert_eq!(plane, [0, 8, 0x10, 0x18, 0x20, 0x28, 0x2c, 0x30, 0x38]);
    assert_eq!(size_of::<Mip>(), 0x70);
    let mip = [
        offset_of!(Mip, size),
        offset_of!(Mip, offset),
        offset_of!(Mip, slice_bytes),
        offset_of!(Mip, pitch_texels),
        offset_of!(Mip, pitch_bytes),
        offset_of!(Mip, alignment),
        offset_of!(Mip, pitch_elements),
        offset_of!(Mip, padded_rows),
        offset_of!(Mip, padded_depth),
        offset_of!(Mip, width_elements),
        offset_of!(Mip, height_elements),
        offset_of!(Mip, width_texels),
        offset_of!(Mip, height_texels),
        offset_of!(Mip, depth),
        offset_of!(Mip, swizzle),
        offset_of!(Mip, reserved) + 4,
        offset_of!(Mip, reserved) + 12,
        offset_of!(Mip, packed_tail),
        offset_of!(Mip, padding),
    ];
    // ..., SwizzleMode, BankRotMask, BankRotBytesPerSlice, IsMipTail, MipTailOffsetElements.
    assert_eq!(mip, [0, 8, 0x10, 0x18, 0x1c, 0x20, 0x24, 0x28, 0x2c, 0x30, 0x34, 0x38, 0x3c, 0x40, 0x48, 0x50, 0x58, 0x64, 0x68]);
    assert_eq!((size_of::<Desc>(), offset_of!(Desc, width), offset_of!(Desc, layout)), (56, 16, 44));
    assert_eq!(size_of::<SwizzlePatternInfo>(), 16);
}

#[test]
fn linear_offsets_and_coordinates_map_back_to_each_other() {
    // The console answers GetTexelCoordinate in the first slice of a linear surface and refuses
    // the rest (TuxBox's library_control.cpp, linear 1D and 2D arrays).
    for (format, bytes) in [(61u32, 1u64), (49, 2), (28, 4), (10, 8), (2, 16), (71, 8), (98, 16)] {
        let desc = desc_2d(67, 45, 3, 1, format, LINEAR, 0);
        let surface = Surface::from_desc(&desc, Hardware::Lockhart).unwrap();
        let (w, h, _, linear) = surface.plane().mip_extent(0).unwrap();
        assert!(linear);
        let mut seen = std::collections::HashSet::new();
        for slice in 0..3 {
            for y in 0..h {
                for x in 0..u64::from(w) {
                    let e = surface.element_offset(0, 0, x, y, slice, 0).unwrap();
                    assert!(e.offset + bytes <= surface.size() && seen.insert(e.offset), "format {format}");
                    for inside in [0, bytes - 1] {
                        let expected = (slice == 0).then_some(Coordinate { plane: 0, mip: 0, x, y, slice, sample: 0 });
                        assert_eq!(surface.coordinate(e.offset + inside), expected, "format {format} slice {slice} {x},{y}");
                    }
                }
            }
        }
        assert_eq!(surface.coordinate(surface.size()), None, "past the end");
    }
    // With more mips it decodes a slice from its start in level order, at mip 0's pitch, though
    // the smallest mip sits first: offset 0 reads as mip 0's first element.
    let surface = Surface::from_desc(&desc_2d(67, 45, 1, 4, 28, LINEAR, 0), Hardware::Lockhart).unwrap();
    assert_ne!(surface.plane().mip_offset(0), Some(0));
    assert_eq!(surface.coordinate(0), Some(Coordinate { plane: 0, mip: 0, x: 0, y: 0, slice: 0, sample: 0 }));
}

#[test]
fn tiled_offsets_are_distinct_and_have_no_coordinate() {
    // The console answers GetTexelCoordinate only for linear surfaces; a tiled one gets
    // E_INVALIDARG (TuxBox's library_control.cpp measured it on 4 KiB standard surfaces).
    for format in [61u32, 49, 28, 10, 2, 71, 98] {
        let desc = desc_2d(67, 45, 3, 4, format, STANDARD_4K, 0);
        let surface = Surface::from_desc(&desc, Hardware::Lockhart).unwrap();
        let plane = surface.plane();
        let mut seen = std::collections::HashSet::new();
        for slice in 0..3 {
            for mip in 0..plane.mip_count() {
                let (w, h, _, _) = plane.mip_extent(mip).unwrap();
                for y in 0..h {
                    for x in 0..u64::from(w) {
                        let e = surface.element_offset(0, mip, x, y, slice, 0).unwrap();
                        assert!(e.offset < surface.size() && seen.insert(e.offset), "format {format}");
                        assert_eq!(surface.coordinate(e.offset), None);
                    }
                }
                assert_eq!(surface.element_offset(0, mip, u64::from(w), 0, slice, 0), None, "past the row");
            }
        }
        assert_eq!(surface.element_offset(0, 0, 0, 0, 3, 0), None, "past the last slice");
        assert_eq!(surface.element_offset(1, 0, 0, 0, 0, 0), None, "no second plane");
    }
}

#[test]
fn lockhart_rotates_the_banks_of_64k_targets_and_refuses_depth() {
    // A single-mip render target is placed in the 64 KiB profile with its colour mask plane.
    let target = desc_2d(1024, 513, 8, 1, 28, 0, 1);
    let (v3, v4) = (Surface::from_desc(&target, Hardware::Version3).unwrap(), Surface::from_desc(&target, Hardware::Lockhart).unwrap());
    let (l3, l4) = (v3.layout(), v4.layout());
    assert_eq!((l3.plane_count, l4.plane_count), (2, 2));
    assert_eq!((l3.planes[0].mips[0].swizzle, l4.planes[0].mips[0].swizzle), (27, 27));
    assert_eq!((l3.planes[0].mips[0].reserved[1], l3.planes[0].mips[0].reserved[3]), (0x8000, 0x8000));
    assert_eq!((l4.planes[0].mips[0].reserved[1], l4.planes[0].mips[0].reserved[3]), (0xe000, 0x2000), "bank mask and stride");
    assert_eq!(l4.planes[1].color_plane, 2, "the colour mask follows the data");
    assert_eq!(v4.mip_offset(1, 0), Some(l4.planes[0].size));
    assert_eq!(v4.size(), l4.bytes);
    assert_ne!(
        (1..8).map(|s| v3.element_offset(0, 0, 5, 7, s, 0).unwrap().offset % 65536).collect::<Vec<_>>(),
        (1..8).map(|s| v4.element_offset(0, 0, 5, 7, s, 0).unwrap().offset % 65536).collect::<Vec<_>>(),
        "slices rotate different bank bits"
    );

    // D32S8 with HTILE: placed under version 3, not checked under Lockhart.
    let depth = Desc { flags: 0x0100_0002, ..desc_2d(1920, 1080, 2, 1, 19, 0, 0) };
    let placed = Surface::from_desc(&depth, Hardware::Version3).unwrap();
    assert_eq!(placed.layout().plane_count, 3, "HTILE, depth, stencil");
    assert_eq!(placed.coordinate(0), Some(Coordinate { plane: 0, mip: 0, x: 0, y: 0, slice: 0, sample: 0 }), "HTILE");
    assert_eq!(Surface::from_desc(&depth, Hardware::Lockhart).err(), Some(E_NOTIMPL));
}

#[test]
fn unchecked_families_are_refused() {
    let refused = [
        (desc_2d(64, 64, 1, 1, 28, STANDARD_4K, 0), E_INVALIDARG, "a 2D surface with zero mips is out of range"),
        (desc_2d(64, 64, 1, 1, 0, LINEAR, 0), E_NOTIMPL, "an unknown format"),
        (desc_2d(64, 64, 1, 1, 28, 0x11f, 0), E_NOTIMPL, "a swizzle mode nobody checked"),
        (Desc { samples: 2, ..desc_2d(64, 64, 1, 1, 28, LINEAR, 0) }, E_NOTIMPL, "linear MSAA"),
        (desc_2d(32768, 64, 1, 1, 28, LINEAR, 0), E_INVALIDARG, "wider than 16384"),
        (Desc { dimension: 4, ..desc_2d(64, 64, 4, 1, 28, 0x109, 0) }, E_NOTIMPL, "a 64 KiB volume"),
    ];
    for (mut desc, hr, why) in refused {
        if why.contains("zero mips") {
            desc.mips = 0;
        }
        assert_eq!(Surface::from_desc(&desc, Hardware::Lockhart).err(), Some(hr), "{why}");
    }
}

/// xorshift64*, for a fixed stream of descriptions.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn pick<T: Copy>(&mut self, values: &[T]) -> T {
        values[(self.next() % values.len() as u64) as usize]
    }
}

#[test]
fn no_description_a_title_passes_panics() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let sides = [0u64, 1, 2, 3, 4, 5, 7, 31, 32, 33, 64, 65, 129, 255, 256, 257, 1000, 2048, 2049, 4096, 16384, 16385, 1 << 32, u64::MAX];
    let flags =
        [0u32, 1, 2, 4, 5, 8, 0x0010_0001, 0x0030_0005, 0x00c0_0001, 0x00c0_0005, 0x0100_0002, 0x0100_0006, 0x0100_000a, 0x8130_0002];
    let mut placed = 0;
    for _ in 0..200_000 {
        let random_layout = 256 + (rng.next() % 40) as u32;
        let mut desc = Desc {
            dimension: (rng.next() % 6) as u32,
            alignment: rng.pick(&[0, 1, 256, 4096, 65536, 1 << 40]),
            width: rng.pick(&sides),
            height: rng.pick(&sides) as u32,
            slices: rng.pick(&[0, 1, 2, 3, 6, 8, 9, 2048, 2049, u16::MAX]),
            mips: rng.pick(&[0, 1, 2, 3, 5, 8, 12, 13, 14, 15, 16, 17, u16::MAX]),
            format: if rng.next().is_multiple_of(4) {
                (rng.next() % 200) as u32
            } else {
                rng.pick(&[1, 2, 10, 19, 20, 28, 40, 45, 49, 55, 61, 71, 87, 98, u32::MAX])
            },
            samples: rng.pick(&[0, 1, 1, 1, 2, 4, 8, 16]),
            quality: rng.pick(&[0, 0, 0, 1]),
            layout: rng.pick(&[0, 1, 2, 3, 0x100, 0x101, 0x102, 0x105, 0x109, 0x10a, 0x111, 0x112, 0x11b, 0x11f, u32::MAX, random_layout]),
            flags: if rng.next().is_multiple_of(8) { rng.next() as u32 } else { rng.pick(&flags) },
        };
        // Half the stream is shaped like what titles ask for, so that most of it is placed.
        if rng.next().is_multiple_of(2) {
            desc.dimension = rng.pick(&[2, 3, 3, 3, 4]);
            desc.alignment = 0;
            desc.width = 1 + rng.next() % 3000;
            desc.height = if desc.dimension == 2 { 1 } else { 1 + (rng.next() % 3000) as u32 };
            desc.slices = 1 + (rng.next() % 9) as u16;
            desc.mips = 1 + (rng.next() % u64::from(1 + desc.width.max(u64::from(desc.height)).ilog2())) as u16;
            desc.samples = rng.pick(&[1, 1, 1, 2, 4, 8]);
            desc.quality = 0;
        }
        for hardware in BOTH {
            let Ok(surface) = Surface::from_desc(&desc, hardware) else { continue };
            placed += 1;
            let layout = surface.layout();
            assert!(surface.size() >= layout.planes[0].size && surface.alignment().is_power_of_two());
            let _ = surface.swizzle_pattern(0);
            for plane in 0..4 {
                for mip in [0, 1, layout.mips.saturating_sub(1), layout.mips, 15, 16] {
                    let _ = surface.mip_offset(plane, mip);
                    for (x, y) in
                        [(0, 0), (desc.width.saturating_sub(1), desc.height.saturating_sub(1)), (desc.width, 0), (u64::MAX, u32::MAX)]
                    {
                        for (slice, sample) in [(0, 0), (1, 1), (u32::from(desc.slices), 0), (0, desc.samples), (u32::MAX, u32::MAX)] {
                            if let Some(e) = surface.element_offset(plane, mip, x, y, slice, sample) {
                                // The console answers multisampled colour outside the visible rectangle too.
                                let msaa = surface.plane().color_samples() > 1;
                                assert!((e.offset < surface.size() || msaa) && e.bit < 8, "{desc:?}");
                            }
                        }
                    }
                }
            }
            for offset in [0, 1, surface.size() / 3, surface.size().saturating_sub(1), surface.size(), u64::MAX] {
                let _ = surface.coordinate(offset);
            }
        }
    }
    assert!(placed > 2000, "the stream places enough surfaces to mean something: {placed}");
}

#[test]
fn address_tables_agree_with_element_offsets_on_both_hardware_versions() {
    // Every 2D swizzle with a table, the 64 KiB T-swizzles and the render-target profile among them,
    // whose bank folds differ between the versions.
    for (layout, flags) in
        [(LINEAR, 0), (0x101, 0), (0x102, 0), (STANDARD_4K, 0), (0, 4), (0x109, 0), (0x10a, 0), (0x111, 0), (0x112, 0), (0, 1)]
    {
        for format in [61u32, 49, 28, 10, 2] {
            for hardware in BOTH {
                let desc = desc_2d(300, 200, 3, 1, format, layout, flags);
                let Ok(surface) = Surface::from_desc(&desc, hardware) else { continue };
                let case = format!("format {format} layout {layout:#x} flags {flags} {hardware:?}");
                let (w, h, _, _) = surface.plane().mip_extent(0).unwrap();
                for slice in 0..3 {
                    let table = surface.mip_addresses(slice, 0, w, h).unwrap_or_else(|| panic!("{case}"));
                    let element = u64::from(surface.plane().element_bytes());
                    table
                        .try_for_each_run(|offset, y, x, bytes| {
                            for k in 0..bytes as u64 / element {
                                let expected = surface.element_offset(0, 0, u64::from(x) + k, y, slice, 0).unwrap().offset;
                                assert_eq!(offset + k * element, expected, "{case} slice {slice} {x}+{k},{y}");
                            }
                            Ok::<(), ()>(())
                        })
                        .unwrap();
                }
            }
        }
    }
}

/// The packed 16-bit BGR formats (B5G6R5, B5G5R5A1, B4G4R4A4) are two-byte elements, placed as the console's library
/// places every other two-byte colour format: the same size, alignment and element addresses as `R16_UNORM` in each
/// layout family, a render target and UAV such as a title's 1280x720 B5G5R5A1 among them.
#[test]
fn packed_16_bit_formats_place_as_the_other_two_byte_formats() {
    const R16_UNORM: u32 = 56;
    let descs = [
        desc_2d(37, 13, 1, 1, R16_UNORM, LINEAR, 0),
        desc_2d(37, 13, 1, 1, R16_UNORM, STANDARD_4K, 0),
        desc_2d(128, 128, 3, 5, R16_UNORM, STANDARD_4K, 0),
        desc_2d(1280, 720, 1, 1, R16_UNORM, 0, 0x30_0005),
        desc_2d(1280, 720, 1, 1, R16_UNORM, 0, 0x1),
        desc_2d(512, 512, 1, 6, R16_UNORM, 0, 0x5),
        desc_2d(1024, 512, 1, 1, R16_UNORM, 0, 0x4),
        desc_2d(300, 200, 2, 1, R16_UNORM, 0, 0),
        Desc { dimension: 4, slices: 16, ..desc_2d(64, 32, 16, 3, R16_UNORM, STANDARD_4K, 0) },
        Desc { dimension: 2, ..desc_2d(500, 1, 1, 1, R16_UNORM, 0, 0) },
    ];
    for hardware in BOTH {
        for d in descs {
            let r16 = Surface::from_desc(&d, hardware).unwrap_or_else(|e| panic!("{d:?}: {e:#x}"));
            for format in [85, 86, 115] {
                let packed =
                    Surface::from_desc(&Desc { format, ..d }, hardware).unwrap_or_else(|e| panic!("format {format}, {d:?}: {e:#x}"));
                assert_eq!((packed.size(), packed.alignment()), (r16.size(), r16.alignment()), "format {format}, {d:?}");
                for (x, y) in [(0, 0), (1, 0), (7, 3), (u64::from(d.height).min(d.width) - 1, d.height - 1)] {
                    let at = |s: &Surface| s.element_offset(0, 0, x, y, 0, 0).map(|e| (e.offset, e.bit));
                    assert_eq!(at(&packed), at(&r16), "format {format}, {d:?} at ({x}, {y})");
                }
            }
        }
    }
}
