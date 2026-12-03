//! The exports and the computer as a title reaches them: by name from [`exports`], and through
//! the computer's table, slot by slot.
use super::*;
use crate::formats::xg_layout::Hardware;

const CONSOLE_EXPORTS: [&str; 27] = [
    "XGComputeBufferLayout",
    "XGComputeOptimalDepthStencilSwizzleMode",
    "XGComputeOptimalSwizzleMode",
    "XGComputeTexture1DLayout",
    "XGComputeTexture2DLayout",
    "XGComputeTexture3DLayout",
    "XGComputeTileShape",
    "XGCreateBVHComputer2",
    "XGCreateBVHComputer",
    "XGCreateTexture1DComputer",
    "XGCreateTexture2DComputer",
    "XGCreateTexture3DComputer",
    "XGCreateTextureComputer",
    "XGCreateTextureComputerFromDescriptor",
    "XGDecodeDCC",
    "XGDecodeDCCSurface",
    "XGEnableExclusiveLocking",
    "XGEncodeDCC",
    "XGEnterExclusiveLock",
    "XGInitializeLibrary",
    "XGLeaveExclusiveLock",
    "XGSetHardwareVersion",
    "XGShuffleTextureBufferForDirectStorage",
    "XGSuggestSwizzleMode",
    "XGTerminateLibrary",
    "XGValidateDepthStencilSwizzleMode",
    "XGValidateDescriptor",
];

/// The export `name` as the title's import gets it.
fn export<F: Copy>(name: &str) -> F {
    assert_eq!(size_of::<F>(), size_of::<usize>());
    let address = exports().iter().find(|e| e.name == name).unwrap().address as usize;
    // SAFETY: `F` is the export's function pointer type and the address its entry point.
    unsafe { core::mem::transmute_copy(&address) }
}

/// A computer the title holds, called through its table.
struct Title(*mut Computer);

impl Title {
    fn create(desc: &Desc) -> Result<Self, i32> {
        let create: unsafe extern "system" fn(*const Desc, *mut *mut Computer) -> i32 = export("XGCreateTextureComputer");
        let mut out = 0x5a5a as *mut Computer;
        // SAFETY: a readable description and a writable output.
        let hr = unsafe { create(desc, &mut out) };
        if hr < 0 {
            assert!(out.is_null(), "a refused description clears the output");
            return Err(hr);
        }
        Ok(Self(out))
    }

    fn slot<F: Copy>(&self, index: usize) -> F {
        assert_eq!(size_of::<F>(), size_of::<usize>());
        // SAFETY: the object starts with its table pointer; the table has 14 entries.
        unsafe {
            let table = *self.0.cast::<*const usize>();
            core::mem::transmute_copy(&*table.add(index))
        }
    }

    fn this(&self) -> *mut Computer {
        self.0
    }

    fn release(self) -> u32 {
        let release: unsafe extern "system" fn(*mut Computer) -> u32 = self.slot(1);
        // SAFETY: the title's reference.
        unsafe { release(self.0) }
    }
}

type Layout2 = unsafe extern "system" fn(*mut Computer, *mut Layout) -> i32;
type Bytes = extern "system" fn(*mut Computer) -> u64;
type MipOffset = extern "system" fn(*mut Computer, u32, u32) -> u64;
type Offset = unsafe extern "system" fn(*mut Computer, u32, u32, u64, u32, u32, u32, *mut u32) -> u64;
type Coordinate = unsafe extern "system" fn(*mut Computer, u64, *mut u32, *mut u32, *mut u64, *mut u32, *mut u32, *mut u32) -> i32;
type CopyInto = unsafe extern "system" fn(*mut Computer, *mut u8, u32, u32, *const u8, u32, u32) -> i32;
type CopyFrom = unsafe extern "system" fn(*mut Computer, *mut u8, u32, u32, u32, *const u8, u32, u32) -> i32;
type Tiling = unsafe extern "system" fn(*mut Computer, *mut u32, *mut u8, *mut u32, *mut u32, u32, *mut u8) -> i32;
type View = unsafe extern "system" fn(*mut Computer, u32, *mut [u32; 8]) -> i32;
type Sparse = extern "system" fn(*mut Computer) -> u8;
type Pattern = unsafe extern "system" fn(*mut Computer, u32, *mut SwizzlePatternInfo) -> i32;

fn desc(width: u64, height: u32, slices: u16, mips: u16, format: u32, layout: u32, flags: u32) -> Desc {
    Desc { dimension: 3, alignment: 0, width, height, slices, mips, format, samples: 1, quality: 0, layout, flags }
}

#[test]
fn the_27_exports_of_the_consoles_library() {
    let e = exports();
    let mut names: Vec<_> = e.iter().map(|x| x.name).collect();
    names.sort_unstable();
    let mut console = CONSOLE_EXPORTS.to_vec();
    console.sort_unstable();
    assert_eq!(names, console);
    assert!(e.iter().all(|x| x.module == "xg_xs" && x.address != 0));
    let addresses: std::collections::HashSet<_> = e.iter().map(|x| x.address).collect();
    assert_eq!(addresses.len(), 27, "each its own function");
    assert_eq!(size_of::<Methods>(), 14 * size_of::<usize>(), "AddRef, Release and 12 methods; no QueryInterface");
}

#[test]
fn the_consoles_reference_textures_through_the_table() {
    // TuxBox's guest.cpp, from the console's own xg_xs: (width, height, mips, format, layout,
    // size, alignment).
    for (w, h, mips, format, layout, size, alignment) in [
        (37, 13, 1, 28, 0x100, 3328, 256),
        (37, 13, 1, 28, 0x105, 8192, 4096),
        (128, 128, 5, 28, 0x105, 90112, 4096),
        (65, 33, 3, 98, 0x105, 16384, 4096),
    ] {
        let c = Title::create(&desc(w, h, 1, mips, format, layout, 0)).unwrap();
        let case = format!("{w}x{h} format {format} layout {layout:#x}");
        let add_ref: unsafe extern "system" fn(*mut Computer) -> u32 = c.slot(0);
        let release: unsafe extern "system" fn(*mut Computer) -> u32 = c.slot(1);
        // SAFETY: the title's reference, taken and given back.
        unsafe { assert_eq!((add_ref(c.this()), release(c.this())), (2, 1)) };
        let mut layout_out = core::mem::MaybeUninit::<Layout>::uninit();
        // SAFETY: a writable layout.
        assert_eq!(unsafe { c.slot::<Layout2>(2)(c.this(), layout_out.as_mut_ptr()) }, S_OK);
        // SAFETY: slot 2 wrote all of it.
        let l = unsafe { layout_out.assume_init() };
        assert_eq!((l.bytes, l.alignment, l.mips, l.plane_count, l.dimension), (size, alignment, u32::from(mips), 1, 3), "{case}");
        assert_eq!((c.slot::<Bytes>(3)(c.this()), c.slot::<Bytes>(4)(c.this())), (size, alignment), "{case}");
        let plane = &l.planes[0];
        for mip in 0..u32::from(mips) {
            assert_eq!(Some(c.slot::<MipOffset>(5)(c.this(), 0, mip)), plane.mip_offset(mip), "{case}");
        }
        assert_eq!(c.slot::<MipOffset>(5)(c.this(), 0, u32::from(mips)), u64::MAX, "past the last mip");
        let mut bit = 7;
        // SAFETY: a writable bit.
        let first = unsafe { c.slot::<Offset>(6)(c.this(), 0, 0, 0, 0, 0, 0, &mut bit) };
        assert_eq!((first, bit), (plane.mip_offset(0).unwrap(), 0), "{case}");
        // SAFETY: as above.
        assert_eq!(unsafe { c.slot::<Offset>(6)(c.this(), 0, 0, w, 0, 0, 0, &mut bit) }, u64::MAX, "past the row");
        let (mut p, mut m, mut x, mut y, mut s, mut sample) = (9, 9, 9, 9, 9, 9);
        // SAFETY: writable outputs.
        let hr = unsafe { c.slot::<Coordinate>(7)(c.this(), first, &mut p, &mut m, &mut x, &mut y, &mut s, &mut sample) };
        if layout == 0x100 {
            assert_eq!((hr, p, m, x, y, s, sample), (S_OK, 0, 0, 0, 0, 0, 0), "{case}");
        } else {
            assert_eq!(hr, E_INVALIDARG, "the console answers coordinates of linear surfaces only");
        }
        // SAFETY: null outputs are skipped.
        let hr = unsafe {
            c.slot::<Tiling>(10)(c.this(), ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), 0, ptr::null_mut())
        };
        assert_eq!(hr, E_FAIL, "only 64 KiB layouts are tiled resources");
        let mut words = [0u32; 8];
        // SAFETY: eight writable words.
        assert_eq!(unsafe { c.slot::<View>(11)(c.this(), 0, &mut words) }, S_OK, "{case}");
        assert_ne!(words, [0; 8]);
        assert_eq!(c.slot::<Sparse>(12)(c.this()), 0);
        let mut info = SwizzlePatternInfo { equation: 0, block_width: 0, block_height: 0, block_slices: 0 };
        // SAFETY: a writable record.
        assert_eq!(unsafe { c.slot::<Pattern>(13)(c.this(), 0, &mut info) }, S_OK, "{case}");
        let bytes = plane.element_bytes();
        if layout == 0x100 {
            assert_eq!((info.equation, info.block_width, info.block_height), (u32::MAX, 256 / bytes, 1));
        } else {
            assert_eq!(
                (info.equation, info.block_width * info.block_height * bytes, info.block_slices),
                (10 + bytes.trailing_zeros(), 4096, 1)
            );
        }
        assert_eq!(c.release(), 0, "{case}");
    }
}

/// Copies every subresource of `c` in through slot 8 and back out through slot 9, checking each
/// element landed where slot 6 says.
fn round_trip(c: &Title, volume: bool) {
    let surface = &c.0;
    // SAFETY: the computer is alive while the title holds it.
    let surface = unsafe { &(**surface).surface };
    let plane = surface.plane();
    let bytes = plane.element_bytes() as usize;
    let mut tiled = vec![0u8; usize::try_from(surface.size()).unwrap()];
    let mips = plane.mip_count();
    let layers = if volume { 1 } else { plane.array_size() };
    for layer in 0..layers {
        for mip in 0..mips {
            let (w, h, d, _) = plane.mip_extent(mip).unwrap();
            let depth = if volume { d } else { 1 };
            let row = w as usize * bytes + 24;
            let slice = row * h as usize + 8;
            let source: Vec<u8> = (0..slice * depth as usize).map(|i| (i * 7 + 13 + (mip * 31 + layer * 17) as usize) as u8).collect();
            let subresource = mip + layer * mips;
            let (row32, slice32) = (u32::try_from(row).unwrap(), u32::try_from(slice).unwrap());
            // SAFETY: `tiled` covers the layout and `source` the pitched subresource.
            let hr = unsafe { c.slot::<CopyInto>(8)(c.this(), tiled.as_mut_ptr(), 0, subresource, source.as_ptr(), row32, slice32) };
            assert_eq!(hr, S_OK, "into mip {mip} layer {layer}");
            for z in 0..depth {
                for y in 0..h {
                    for x in 0..w {
                        let element = if volume { z } else { layer };
                        // SAFETY: a null bit output is skipped.
                        let at = unsafe { c.slot::<Offset>(6)(c.this(), 0, mip, u64::from(x), y, element, 0, ptr::null_mut()) };
                        let at = usize::try_from(at).unwrap();
                        let from = z as usize * slice + y as usize * row + x as usize * bytes;
                        assert_eq!(tiled[at..at + bytes], source[from..from + bytes], "mip {mip} layer {layer} {x},{y},{z}");
                    }
                }
            }
            let mut back = vec![0u8; source.len()];
            // SAFETY: `back` covers the pitched subresource and `tiled` the layout.
            let hr = unsafe { c.slot::<CopyFrom>(9)(c.this(), back.as_mut_ptr(), 0, subresource, 0, tiled.as_ptr(), row32, slice32) };
            assert_eq!(hr, S_OK, "from mip {mip} layer {layer}");
            for z in 0..depth as usize {
                for y in 0..h as usize {
                    let start = z * slice + y * row;
                    let end = start + w as usize * bytes;
                    assert_eq!(back[start..end], source[start..end], "row {y} of mip {mip} layer {layer}");
                }
            }
        }
    }
}

#[test]
fn copies_round_trip_through_the_table() {
    for format in [61u32, 49, 28, 10, 2, 71, 98] {
        for layout in [0x100, 0x105] {
            let c = Title::create(&desc(67, 45, 2, 4, format, layout, 0)).unwrap();
            round_trip(&c, false);
            assert_eq!(c.release(), 0);
        }
    }
    // A 64 KiB render target, a 4 KiB UAV in the X variant, a microtiled texture and a 4 KiB volume.
    for d in [
        desc(300, 200, 3, 1, 28, 0, 1),
        desc(100, 60, 2, 3, 28, 0, 4),
        desc(40, 24, 1, 1, 28, 0x101, 0),
        Desc { dimension: 4, ..desc(40, 36, 20, 1, 28, 0x105, 0) },
    ] {
        let c = Title::create(&d).unwrap();
        round_trip(&c, d.dimension == 4);
        assert_eq!(c.release(), 0);
    }
}

#[test]
fn copies_refuse_what_they_cannot_place() {
    let c = Title::create(&desc(64, 64, 1, 2, 28, 0x105, 0)).unwrap();
    let mut tiled = vec![0u8; 1 << 20];
    let linear = vec![0u8; 1 << 16];
    // SAFETY: both buffers cover what the calls could touch.
    unsafe {
        let into = c.slot::<CopyInto>(8);
        assert_eq!(into(c.this(), tiled.as_mut_ptr(), 1, 0, linear.as_ptr(), 256, 0), E_INVALIDARG, "no second plane");
        assert_eq!(into(c.this(), tiled.as_mut_ptr(), 0, 2, linear.as_ptr(), 256, 0), E_INVALIDARG, "no second slice");
        assert_eq!(into(c.this(), tiled.as_mut_ptr(), 0, 0, linear.as_ptr(), 16, 0), E_INVALIDARG, "a row pitch under the row");
        assert_eq!(into(c.this(), ptr::null_mut(), 0, 0, linear.as_ptr(), 256, 0), E_INVALIDARG);
        let from = c.slot::<CopyFrom>(9);
        assert_eq!(from(c.this(), tiled.as_mut_ptr(), 0, 0, 1, linear.as_ptr(), 256, 0), E_INVALIDARG, "no second sample");
    }
    assert_eq!(c.release(), 0);
}

#[test]
fn lockhart_by_default_and_unmodelled_versions_refused() {
    let set: extern "system" fn(u32) -> i32 = export("XGSetHardwareVersion");
    assert_eq!(library::hardware(), Hardware::Lockhart);
    for version in [0, 1, 2, 5, 6, u32::MAX] {
        assert_eq!(set(version), E_INVALIDARG, "version {version}");
        assert_eq!(library::hardware(), Hardware::Lockhart, "unchanged by version {version}");
    }
    assert!(set(4) >= 0);
    assert_eq!(library::hardware(), Hardware::Lockhart);
    // Depth targets have no layouts checked under Lockhart.
    let depth = Desc { flags: 0x0100_0002, ..desc(1920, 1080, 1, 1, 19, 0, 0) };
    assert_eq!(Title::create(&depth).err(), Some(E_NOTIMPL));
}

#[test]
fn entry_points_refuse_bad_inputs_and_unbuilt_families() {
    let create: unsafe extern "system" fn(*const Desc, *mut *mut Computer) -> i32 = export("XGCreateTextureComputer");
    let mut out = ptr::null_mut();
    // SAFETY: null pointers are what is tested.
    unsafe {
        assert_eq!(create(ptr::null(), &mut out), E_INVALIDARG);
        assert_eq!(create(&desc(64, 64, 1, 1, 28, 0x105, 0), ptr::null_mut()), E_POINTER);
    }
    let bvh: unsafe extern "system" fn(*mut *mut c_void) -> i32 = export("XGCreateBVHComputer");
    let mut object = 0x5a5a as *mut c_void;
    // SAFETY: a writable output.
    assert_eq!(unsafe { bvh(&mut object) }, E_NOTIMPL);
    assert!(object.is_null());
    let validate: unsafe extern "system" fn(u32, *const u32, u32) -> i32 = export("XGValidateDescriptor");
    // SAFETY: the descriptor is not read.
    assert_eq!(unsafe { validate(1, ptr::null(), 0) }, E_NOTIMPL);
}

#[test]
fn suggest_swizzle_writes_the_mode_into_the_layout_field() {
    let suggest: unsafe extern "system" fn(*const Desc, u32, *mut u32) -> i32 = export("XGSuggestSwizzleMode");
    for (flags, layout) in [(0, 0x105), (1, 0x11b), (4, 0x105)] {
        let mut d = desc(256, 256, 1, 1, 28, 0, flags);
        let field = &raw mut d.layout;
        // SAFETY: the description is readable and its own layout field the writable output.
        assert_eq!(unsafe { suggest(&d, 0, field) }, S_OK);
        assert_eq!(d.layout, layout, "flags {flags:#x}");
    }
}

#[test]
fn buffers_are_linear() {
    let compute: unsafe extern "system" fn(*const BufferDesc, *mut Layout) -> i32 = export("XGComputeBufferLayout");
    let buffer = BufferDesc { byte_width: 1000, usage: 0, bind_flags: 0, cpu_access: 0, misc_flags: 0, structure_byte_stride: 0 };
    let mut out = core::mem::MaybeUninit::<Layout>::uninit();
    // SAFETY: a readable description and a writable layout.
    assert_eq!(unsafe { compute(&buffer, out.as_mut_ptr()) }, S_OK);
    // SAFETY: written above.
    let l = unsafe { out.assume_init() };
    assert_eq!((l.bytes, l.alignment, l.mips, l.plane_count, l.dimension), (1000, 4, 1, 0, 1));
}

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

/// Every slot of `c`, with the inputs a title could pass, for panics.
fn exercise(c: &Title, rng: &mut Rng) {
    let mut layout = core::mem::MaybeUninit::<Layout>::uninit();
    // SAFETY: each output is writable and large enough.
    unsafe {
        assert_eq!(c.slot::<Layout2>(2)(c.this(), layout.as_mut_ptr()), S_OK);
        let size = c.slot::<Bytes>(3)(c.this());
        for plane in 0..5 {
            for mip in [0, 1, 2, 14, 15, u32::MAX] {
                let _ = c.slot::<MipOffset>(5)(c.this(), plane, mip);
                let x = rng.pick(&[0, 1, 63, 1 << 20, u64::MAX]);
                let (y, slice, sample) = (rng.pick(&[0, 1, 100, u32::MAX]), rng.pick(&[0, 1, 7, u32::MAX]), rng.pick(&[0, 1, 9]));
                let mut bit = 0;
                let offset = c.slot::<Offset>(6)(c.this(), plane, mip, x, y, slice, sample, &mut bit);
                // The console answers multisampled colour outside the visible rectangle too.
                let msaa = (*c.this()).surface.plane().color_samples() > 1;
                assert!(offset == u64::MAX || offset < size || msaa, "plane {plane} mip {mip} {x},{y} slice {slice}");
            }
            let mut words = [0u32; 8];
            let _ = c.slot::<View>(11)(c.this(), plane, &mut words);
            let mut info = SwizzlePatternInfo { equation: 0, block_width: 0, block_height: 0, block_slices: 0 };
            let _ = c.slot::<Pattern>(13)(c.this(), plane, &mut info);
        }
        for offset in [0, size / 2, size.saturating_sub(1), size, u64::MAX] {
            let (mut p, mut m, mut x, mut y, mut s, mut sample) = (0, 0, 0, 0, 0, 0);
            let _ = c.slot::<Coordinate>(7)(c.this(), offset, &mut p, &mut m, &mut x, &mut y, &mut s, &mut sample);
        }
        let (mut total, mut packed, mut shape) = (0u32, [0u8; 12], [0u32; 3]);
        let mut tilings = [0u8; 12 * 64];
        for first in [0, 1, 15, u32::MAX] {
            let mut count = rng.pick(&[0, 1, 64]);
            let _ = c.slot::<Tiling>(10)(
                c.this(),
                &mut total,
                packed.as_mut_ptr(),
                shape.as_mut_ptr(),
                &mut count,
                first,
                tilings.as_mut_ptr(),
            );
            assert!(count <= 64);
        }
        let _ = c.slot::<Sparse>(12)(c.this());
    }
}

#[test]
fn no_input_a_title_passes_panics() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let from_descriptor: unsafe extern "system" fn(*const [u32; 8], *mut *mut Computer) -> i32 =
        export("XGCreateTextureComputerFromDescriptor");
    let create_2d: unsafe extern "system" fn(*const Texture2DDesc, *mut *mut Computer) -> i32 = export("XGCreateTexture2DComputer");
    let create_3d: unsafe extern "system" fn(*const Texture3DDesc, *mut *mut Computer) -> i32 = export("XGCreateTexture3DComputer");
    let tile_shape: unsafe extern "system" fn(u32, u32, u32, u32, *mut TileShape, *mut TileShape) -> i32 = export("XGComputeTileShape");
    let mut made = 0;
    for _ in 0..20_000 {
        let mut out = ptr::null_mut();
        // An image descriptor: random words, then with the fields the console reads made plausible.
        let mut words: [u32; 8] = core::array::from_fn(|_| rng.next() as u32);
        if rng.next().is_multiple_of(2) {
            let (w, h) = (1 + (rng.next() % 600) as u32, 1 + (rng.next() % 600) as u32);
            let format = rng.pick(&[1u32, 10, 20, 56, 62, 75, 169, 171, 300]);
            let kind = rng.pick(&[8u32, 9, 10, 12, 13, 15, 3]);
            let swizzle = rng.pick(&[0u32, 5, 10, 17, 18, 27, 9]);
            let last = (rng.next() % 4) as u32;
            words = [
                0,
                format << 20 | ((w - 1) & 3) << 30,
                (w - 1) >> 2 | (h - 1) << 14,
                kind << 28 | swizzle << 20 | last << 16,
                (rng.next() % 4) as u32,
                last << 4,
                0,
                0,
            ];
        }
        // SAFETY: readable words, writable output.
        if unsafe { from_descriptor(&words, &mut out) } == S_OK {
            let c = Title(out);
            exercise(&c, &mut rng);
            assert_eq!(c.release(), 0);
            made += 1;
        }
        let d2 = Texture2DDesc {
            width: rng.pick(&[0, 1, 2, 37, 256, 4096, 16384, 16385, u32::MAX]),
            height: rng.pick(&[0, 1, 13, 256, 16384, 16385, u32::MAX]),
            mips: rng.pick(&[0, 1, 3, 15, 16, u32::MAX]),
            slices: rng.pick(&[0, 1, 3, 2048, 2049, 65536, u32::MAX]),
            format: rng.pick(&[0, 1, 2, 10, 28, 61, 71, 98, 200, u32::MAX]),
            samples: rng.pick(&[0, 1, 1, 4]),
            quality: rng.pick(&[0, 0, 1]),
            usage: rng.pick(&[0, 1, 3, 9]),
            bind_flags: rng.pick(&[0, 8, 8, 0x28]),
            cpu_access: rng.pick(&[0, 0, 1]),
            misc_flags: rng.pick(&[0, 0, 4]),
            swizzle: rng.pick(&[0, 5, 1, 27, u32::MAX]),
            pitch: rng.pick(&[0, 1, 64, u32::MAX]),
        };
        // SAFETY: as above.
        if unsafe { create_2d(&d2, &mut out) } == S_OK {
            let c = Title(out);
            exercise(&c, &mut rng);
            assert_eq!(c.release(), 0);
            made += 1;
        }
        let d3 = Texture3DDesc {
            width: d2.width,
            height: d2.height,
            depth: rng.pick(&[0, 1, 4, 64, 2048, 2049, u32::MAX]),
            mips: d2.mips,
            format: d2.format,
            usage: d2.usage,
            bind_flags: d2.bind_flags,
            cpu_access: d2.cpu_access,
            misc_flags: d2.misc_flags,
            swizzle: d2.swizzle,
            pitch: d2.pitch,
        };
        // SAFETY: as above.
        if unsafe { create_3d(&d3, &mut out) } == S_OK {
            let c = Title(out);
            exercise(&c, &mut rng);
            assert_eq!(c.release(), 0);
            made += 1;
        }
        let (mut pixels, mut elements) = (TileShape { width: 0, height: 0, depth: 0 }, TileShape { width: 0, height: 0, depth: 0 });
        let (dimension, format) = (rng.pick(&[0, 1, 2, 3, 4, 9]), (rng.next() % 200) as u32);
        // SAFETY: writable shapes.
        let _ = unsafe {
            tile_shape(dimension, format, rng.pick(&[0, 1, 4, 16, 3]), rng.pick(&[0, 1, 2, 4, 8, 3]), &mut pixels, &mut elements)
        };
    }
    assert!(made > 1000, "enough computers made to mean something: {made}");
}

type Encode = unsafe extern "system" fn(u32, *const [u8; 256], *mut [u8; 256], *mut u8, *mut u32, u32, u32, u32, *const u32) -> i32;
type Decode = unsafe extern "system" fn(u32, *const [u8; 256], *const u8, *mut [u8; 256], u32, u32, u32, *const u32) -> i32;

/// Blocks of every shape the codec tells apart: a fast clear (zero, one, a single texel), smooth
/// gradients it compresses and noise it stores raw.
fn dcc_blocks(rng: &mut Rng, pixel: usize) -> Vec<[u8; 256]> {
    let mut blocks = vec![[0u8; 256], [0xff; 256]];
    let texel: Vec<u8> = (0..pixel).map(|_| rng.next() as u8).collect();
    blocks.push(core::array::from_fn(|i| texel[i % pixel]));
    blocks.push(core::array::from_fn(|i| ((i / pixel) as u8).wrapping_mul(3).wrapping_add((i % pixel) as u8)));
    blocks.push(core::array::from_fn(|i| if i % pixel == 0 { (i / pixel) as u8 } else { 0x40 }));
    blocks.push(core::array::from_fn(|_| rng.next() as u8));
    blocks
}

#[test]
fn dcc_blocks_round_trip_in_place_and_apart() {
    let encode: Encode = export("XGEncodeDCC");
    let decode: Decode = export("XGDecodeDCC");
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    // (format, bytes per pixel): RGBA32F, RGBA16F, RG32F, RGBA8, RG16F, R10G10B10A2, RG8, R16F, R8, BGRA8.
    let formats = [(2u32, 16usize), (10, 8), (16, 8), (28, 4), (34, 4), (24, 4), (49, 2), (54, 2), (61, 1), (87, 4)];
    let mut compressed = 0;
    for (format, pixel) in formats {
        for settings in [[0u32, 0], [1, 0], [2, 0], [0, 1], [2, 1]] {
            let blocks = dcc_blocks(&mut rng, pixel);
            let n = blocks.len() as u32;
            let case = format!("format {format} settings {settings:?}");
            let mut packed = vec![[0u8; 256]; blocks.len()];
            let (mut keys, mut sizes) = (vec![0u8; blocks.len()], vec![0u32; blocks.len()]);
            // SAFETY: every array holds `n` entries and the settings two DWORDs.
            unsafe {
                let hr =
                    encode(n, blocks.as_ptr(), packed.as_mut_ptr(), keys.as_mut_ptr(), sizes.as_mut_ptr(), format, 0, 3, settings.as_ptr());
                assert_eq!(hr, S_OK, "{case}");
            }
            for (i, (&key, &size)) in keys.iter().zip(&sizes).enumerate() {
                assert!(size <= 256 && (key != 0xff || size == 256), "{case} block {i}: key {key:#x} size {size}");
                compressed += usize::from(size < 256);
            }
            let mut back = vec![[0u8; 256]; blocks.len()];
            // SAFETY: as above.
            assert_eq!(unsafe { decode(n, packed.as_ptr(), keys.as_ptr(), back.as_mut_ptr(), format, 0, 3, settings.as_ptr()) }, S_OK);
            assert_eq!(back, blocks, "{case}");

            // The same through one buffer, encoded and decoded in place.
            let mut buffer = blocks.clone();
            let mut keys2 = vec![0u8; blocks.len()];
            // SAFETY: as above; the codec reads each block before writing it.
            unsafe {
                assert_eq!(
                    encode(n, buffer.as_ptr(), buffer.as_mut_ptr(), keys2.as_mut_ptr(), ptr::null_mut(), format, 0, 3, settings.as_ptr()),
                    S_OK
                );
                assert_eq!(buffer, packed, "{case}: in place encodes the same");
                assert_eq!(decode(n, buffer.as_ptr(), keys2.as_ptr(), buffer.as_mut_ptr(), format, 0, 3, settings.as_ptr()), S_OK);
            }
            assert_eq!((buffer, keys2), (blocks, keys), "{case}: in place");
        }
    }
    assert!(compressed > 100, "clears and gradients compress: {compressed}");
}

#[test]
fn dcc_refuses_what_it_does_not_model() {
    let encode: Encode = export("XGEncodeDCC");
    let decode: Decode = export("XGDecodeDCC");
    let block = [[7u8; 256]];
    let (mut out, mut key) = ([[0u8; 256]], [0u8]);
    // SAFETY: one block each, and two DWORDs of settings where given.
    unsafe {
        let run = |format, swizzle, dimension, settings: *const u32, out: &mut [[u8; 256]; 1], key: &mut [u8; 1]| {
            encode(1, block.as_ptr(), out.as_mut_ptr(), key.as_mut_ptr(), ptr::null_mut(), format, swizzle, dimension, settings)
        };
        assert_eq!(run(28, 0, 3, ptr::null(), &mut out, &mut key), E_INVALIDARG, "no settings");
        assert_eq!(run(28, 0, 3, [3, 0].as_ptr(), &mut out, &mut key), E_NOTIMPL, "a block size past 256 B");
        assert_eq!(run(28, 1, 3, [0, 0].as_ptr(), &mut out, &mut key), E_NOTIMPL, "a swizzle that isn't Z");
        assert_eq!(run(98, 0, 3, [0, 0].as_ptr(), &mut out, &mut key), E_NOTIMPL, "BC7 has no DCC");
        assert_eq!(run(0, 0, 3, [0, 0].as_ptr(), &mut out, &mut key), E_INVALIDARG, "no format");
        let mut dst = [[0x5au8; 256]];
        let bogus = [0x01u8];
        assert_eq!(decode(1, block.as_ptr(), bogus.as_ptr(), dst.as_mut_ptr(), 28, 0, 3, [0, 0].as_ptr()), E_NOTIMPL);
        assert_eq!(dst, [[0x5a; 256]], "a refused batch writes nothing");
    }
}

#[test]
fn tiling_records_skip_packed_mips_as_the_console_does() {
    // TuxBox's library_control.cpp recorded the console's slot 10 on 64 KiB render-target chains
    // with packed tails and three slices, at first 0, 1 and 4 and capacities 0, 1 and 8: a packed
    // mip has no record, its entry is left as the caller had it, and the count is the records
    // written, not the entries passed over.
    let c = Title::create(&desc(512, 1024, 2, 11, 28, 0, 0x0010_0001)).unwrap();
    // SAFETY: the computer is alive while the title holds it.
    let standard = unsafe { (*c.this()).surface.plane().unpacked_mip_count() };
    assert_eq!(standard, 3, "mips 3 to 10 share the tail");
    let mut tilings = [[0x5au8; 12]; 16];
    let mut count = 16;
    let (mut total, mut packed, mut shape) = (0u32, [0u8; 12], [0u32; 3]);
    // SAFETY: room for 16 records, and writable outputs.
    let hr = unsafe {
        c.slot::<Tiling>(10)(c.this(), &mut total, packed.as_mut_ptr(), shape.as_mut_ptr(), &mut count, 0, tilings.as_mut_ptr().cast())
    };
    assert_eq!((hr, count), (S_OK, 2 * standard));
    let written: Vec<usize> = (0..16).filter(|&i| tilings[i] != [0x5a; 12]).collect();
    assert_eq!(written, [0, 1, 2, 11, 12, 13], "records at their subresource's index");
    assert_eq!((packed[0], packed[1]), (3, 8), "standard and packed mips");
    assert_eq!(c.release(), 0);
}
