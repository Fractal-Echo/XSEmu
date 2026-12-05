//! Placed textures untiled on the GPU: the title's tiled bytes, read in place through the host's view of its memory as a
//! heap (`resource::Chunk`), are rearranged by the Core's own compute program into the rows the host copies into its
//! texture, so no CPU untile and no staging copy of the bytes. The program applies the same address terms the CPU
//! untile reads (`MipAddresses::terms`): an element's offset is `base + (hi(column) + hi(row)) + (lo(column) ^
//! lo(row))` with a column term per run and a row term per row, packed once per texture description ([`pack`]).
//! A 2D colour texture whose every subresource has terms takes this path; the rest stay on the CPU (`fill.rs`).
//! Plain Rust but the program and its tables on the host (Windows).

use std::sync::atomic::{AtomicBool, Ordering};

use crate::formats::xg_layout::Surface;

static ON: AtomicBool = AtomicBool::new(false);

/// Sets `gpu.untile_on_gpu`: whether fills from now on untile the textures the program covers on the GPU.
pub fn set_on(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// Whether fills untile on the GPU (`gpu.untile_on_gpu`).
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// One subresource's address terms in the packed words, and its mip's facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mip {
    /// The mip's offset in the texture's bytes, added to every element.
    pub base: u32,
    /// The bits of an offset inside one tile.
    pub low: u32,
    /// Bytes per element.
    pub element: u32,
    /// Elements per contiguous run.
    pub run: u32,
    /// Byte offsets in the packed words of the column terms (one per run) and the row terms (one per row).
    pub columns_at: u32,
    pub rows_at: u32,
    /// The elements the terms cover.
    pub width: u32,
    pub height: u32,
}

/// The address terms of every subresource of a texture, in subresource order (`mip + slice * mips`).
#[derive(Debug)]
pub struct Packed {
    pub words: Vec<u32>,
    pub mips: Vec<Mip>,
}

/// The terms of every subresource of `surface`, or none when the program can't untile all of it: a volume, depth or
/// multisampled texture, one larger than 32-bit offsets reach, or a subresource without address terms.
pub fn pack(surface: &Surface) -> Option<Packed> {
    if surface.dimension() == VOLUME || surface.depth_stencil().is_some() || u32::try_from(surface.size()).is_err() {
        return None;
    }
    let plane = surface.plane();
    let element = plane.element_bytes();
    if element == 0 {
        return None;
    }
    let (mut words, mut mips) = (Vec::new(), Vec::new());
    for slice in 0..plane.array_size() {
        for mip in 0..plane.mip_count() {
            let (width, height, _, _) = plane.mip_extent(mip)?;
            let table = surface.mip_addresses(slice, mip, width, height)?;
            let terms = table.terms();
            let at = |words: &Vec<u32>| u32::try_from(words.len() * 4).ok();
            let columns_at = at(&words)?;
            for &c in terms.columns {
                words.push(u32::try_from(c).ok()?);
            }
            let rows_at = at(&words)?;
            for &r in terms.rows {
                words.push(u32::try_from(r).ok()?);
            }
            mips.push(Mip {
                base: u32::try_from(terms.base).ok()?,
                low: u32::try_from(terms.low).ok()?,
                element: terms.element,
                run: table.run(),
                columns_at,
                rows_at,
                width: terms.width,
                height: terms.rows.len() as u32,
            });
        }
    }
    Some(Packed { words, mips })
}

/// The bytes of the resource mip `mip` of `slice` sits in: its own, or for a mip in the packed tail
/// the whole tail's, which its elements can sit anywhere in.
pub fn span(surface: &Surface, slice: u32, mip: u32) -> Option<std::ops::Range<u64>> {
    let plane = surface.plane();
    let tail = plane.unpacked_mip_count()..plane.mip_count();
    if !tail.contains(&mip) {
        return plane.mip_range_in_slice(slice, mip);
    }
    let ranges: Vec<_> = tail.filter_map(|m| plane.mip_range_in_slice(slice, m)).collect();
    Some(ranges.iter().map(|r| r.start).min()?..ranges.iter().map(|r| r.end).max()?)
}

/// XG's dimension of a volume.
const VOLUME: u32 = 4;

/// The program's constants, in `PROGRAM`'s `cbuffer` order.
pub const CONSTANTS: usize = 12;

/// The program's threads in a group along a row, as `PROGRAM` declares; each writes one dword.
pub const GROUP: u32 = 64;

/// One subresource's dispatch: `mip`'s terms, untiled into rows from byte `out` of the linear buffer, `pitch` bytes
/// apart, the first `row_bytes` of `rows` rows; `read` is the bytes of the texture the program is given, from its
/// first, outside which nothing is read. Its constants and its groups, or none when a value doesn't fit or there is
/// nothing to write.
pub fn dispatch(
    mip: &Mip,
    read: std::ops::Range<u64>,
    out: u64,
    pitch: u64,
    row_bytes: u64,
    rows: u32,
) -> Option<([u32; CONSTANTS], [u32; 2])> {
    let width = mip.width.min(u32::try_from(row_bytes / u64::from(mip.element)).ok()?);
    let height = mip.height.min(rows);
    let row_bytes = width.checked_mul(mip.element)?;
    if width == 0 || height == 0 || pitch < u64::from(row_bytes) || read.end < read.start.checked_add(4)? || !read.start.is_multiple_of(4) {
        return None;
    }
    let end = out.checked_add(pitch.checked_mul(u64::from(height - 1))?)?.checked_add(u64::from(row_bytes.next_multiple_of(4)))?;
    u32::try_from(end).ok()?;
    let constants = [
        mip.base,
        mip.low,
        mip.element,
        mip.run,
        mip.columns_at,
        mip.rows_at,
        row_bytes,
        height,
        u32::try_from(out).ok()?,
        u32::try_from(pitch).ok()?,
        u32::try_from(read.start).ok()?,
        u32::try_from(read.end).ok()?,
    ];
    Some((constants, [row_bytes.div_ceil(4).div_ceil(GROUP), height]))
}

/// The untile program: thread `(x, y)` writes dword `x` of row `y`. The tiled bytes at `t0`, the packed terms at
/// `t1`, the linear rows at `u0`, the constants of [`dispatch`] at `b0`. `t0` starts at byte `from` of the texture
/// and holds its bytes up to `end`: a read outside them reads zero, and every load is clamped inside them (both sides of
/// HLSL's `?:` run), so a bad term can't reach memory outside them.
pub const PROGRAM: &str = r"
ByteAddressBuffer tiled : register(t0);
ByteAddressBuffer terms : register(t1);
RWByteAddressBuffer untiled : register(u0);
cbuffer Mip : register(b0) {
    uint base; uint low; uint element; uint run; uint columns_at; uint rows_at;
    uint row_bytes; uint height; uint out_at; uint pitch; uint from; uint end;
};
uint place(uint x, uint row) {
    uint q = x / run;
    uint column = terms.Load(columns_at + q * 4);
    return base + ((column & ~low) + (row & ~low)) + ((column ^ row) & low) + (x - q * run) * element;
}
uint word_at(uint a) {
    uint word = tiled.Load(clamp(a, from, end - 4) - from);
    return a >= from && a + 4 <= end ? word : 0;
}
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint at = id.x * 4;
    if (at >= row_bytes || id.y >= height) return;
    uint row = terms.Load(rows_at + id.y * 4);
    uint word = 0;
    if (element >= 4) {
        uint x = at / element;
        word = word_at(place(x, row) + (at - x * element));
    } else {
        [unroll] for (uint k = 0; k < 4; k++) {
            uint b = at + k;
            if (b < row_bytes) {
                uint x = b / element;
                uint a = place(x, row) + (b - x * element);
                word |= ((word_at(a & ~3u) >> ((a & 3) * 8)) & 0xff) << (k * 8);
            }
        }
    }
    untiled.Store(out_at + id.y * pitch + at, word);
}
";

#[cfg(windows)]
pub use host::{Program, Tables};

#[cfg(windows)]
mod host {
    use windows::Win32::Graphics::Direct3D12::*;
    use xsemu_telemetry::alloc::owner_scope;
    use xsemu_telemetry::{Charge, Domain, Owner, charge};

    use super::{CONSTANTS, Mip, PROGRAM, pack};
    use crate::formats::xg_layout::Surface;

    /// A texture description's packed terms in an upload buffer the program reads in place, made once per description.
    pub struct Tables {
        pub buffer: ID3D12Resource,
        pub mips: Vec<Mip>,
        _charge: Charge,
    }

    impl Tables {
        /// The terms of `surface`; none when [`pack`] can't, or the host can't make the buffer (logged).
        pub fn new(device: &ID3D12Device, surface: &Surface) -> Option<Tables> {
            let _scope = owner_scope(Owner::GpuObjects);
            let packed = pack(surface)?;
            let bytes = (packed.words.len() as u64 * 4).max(4);
            let made = (|| {
                let buffer = crate::d3d::buffer(device, D3D12_HEAP_TYPE_UPLOAD, bytes, D3D12_RESOURCE_STATE_GENERIC_READ)?;
                let mut at: *mut std::ffi::c_void = std::ptr::null_mut();
                // SAFETY: a new upload buffer of `bytes` bytes, mapped whole and written once before any list reads it.
                unsafe {
                    buffer.Map(0, None, Some(&mut at))?;
                    std::ptr::copy_nonoverlapping(packed.words.as_ptr(), at.cast::<u32>(), packed.words.len());
                    buffer.Unmap(0, None);
                }
                windows::core::Result::Ok(buffer)
            })();
            match made {
                Ok(buffer) => Some(Tables { buffer, mips: packed.mips, _charge: charge(Owner::GpuStaging, Domain::Ram, bytes) }),
                Err(e) => {
                    eprintln!("xsemu-core: d3d12_xs: a texture's untile terms: {e}");
                    None
                }
            }
        }
    }

    /// The untile program and its root signature: root SRVs at `t0` and `t1`, a root UAV at `u0`, the constants at
    /// `b0`.
    #[derive(Clone)]
    pub struct Program {
        root: ID3D12RootSignature,
        pipeline: ID3D12PipelineState,
    }

    impl Program {
        pub fn new(device: &ID3D12Device) -> Result<Program, String> {
            let _scope = owner_scope(Owner::GpuObjects);
            let cs = crate::shader::compile(PROGRAM, "main", "cs_5_1").map_err(|e| format!("the untile program: {e}"))?;
            let view = |kind: D3D12_ROOT_PARAMETER_TYPE, register: u32| D3D12_ROOT_PARAMETER {
                ParameterType: kind,
                Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: register, RegisterSpace: 0 } },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            };
            let params = [
                view(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
                view(D3D12_ROOT_PARAMETER_TYPE_SRV, 1),
                view(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    Anonymous: D3D12_ROOT_PARAMETER_0 {
                        Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: CONSTANTS as u32 },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                },
            ];
            let desc = D3D12_ROOT_SIGNATURE_DESC { NumParameters: params.len() as u32, pParameters: params.as_ptr(), ..Default::default() };
            let root = crate::d3d::root_signature(device, &desc).map_err(|e| format!("the untile root signature: {e}"))?;
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                // SAFETY: a bitwise copy of the root signature without AddRef, alive for this call.
                pRootSignature: unsafe { std::mem::transmute_copy(&root) },
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: cs.as_ptr().cast(), BytecodeLength: cs.len() },
                ..Default::default()
            };
            // SAFETY: every pointer in the description is alive for the call.
            let pipeline = unsafe { device.CreateComputePipelineState(&desc) }.map_err(|e| format!("the untile pipeline: {e}"))?;
            Ok(Program { root, pipeline })
        }

        /// Sets the program on `list`, before its dispatches.
        pub fn bind(&self, list: &ID3D12GraphicsCommandList) {
            // SAFETY: a recording list; the program lives with the fill queue, past every list it records into.
            unsafe {
                list.SetComputeRootSignature(&self.root);
                list.SetPipelineState(&self.pipeline);
            }
        }

        /// Records one subresource's dispatch: the texture's tiled bytes from GPU address `tiled`, the terms from
        /// `terms`, the rows into `linear` (in `UNORDERED_ACCESS`), with [`super::dispatch`]'s constants and groups.
        pub fn dispatch(
            &self,
            list: &ID3D12GraphicsCommandList,
            tiled: u64,
            terms: u64,
            linear: u64,
            (constants, [x, y]): &([u32; CONSTANTS], [u32; 2]),
        ) {
            // SAFETY: a recording list with the program bound; the addresses are of buffers alive until it has run,
            // and the program reads no further than the constants say.
            unsafe {
                list.SetComputeRootShaderResourceView(0, tiled);
                list.SetComputeRootShaderResourceView(1, terms);
                list.SetComputeRootUnorderedAccessView(2, linear);
                list.SetComputeRoot32BitConstants(3, CONSTANTS as u32, constants.as_ptr().cast(), 0);
                list.Dispatch(*x, *y, 1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::xg_layout::Desc;
    use crate::xs::states::texture_surface;
    use crate::xs::untile::{self, Rows};

    fn surface(dimension: u32, width: u64, height: u32, slices: u16, mips: u16, format: u32) -> Surface {
        texture_surface(Desc { dimension, alignment: 0, width, height, slices, mips, format, samples: 1, quality: 0, layout: 0, flags: 0 })
            .unwrap()
    }

    /// What `PROGRAM` writes for one dispatch, thread by thread, as its HLSL reads.
    fn run(constants: &[u32; CONSTANTS], [gx, gy]: [u32; 2], terms: &[u32], tiled: &[u8], linear: &mut [u8]) {
        let [base, low, element, run, columns_at, rows_at, row_bytes, height, out_at, pitch, from, end] = *constants;
        let load = |words: &[u8], a: u32| u32::from_le_bytes(words[a as usize..a as usize + 4].try_into().unwrap());
        let term = |a: u32| terms[a as usize / 4];
        let place = |x: u32, row: u32| {
            let q = x / run;
            let column = term(columns_at + q * 4);
            base.wrapping_add((column & !low).wrapping_add(row & !low))
                .wrapping_add((column ^ row) & low)
                .wrapping_add((x - q * run) * element)
        };
        let word_at = |a: u32| {
            let word = load(tiled, a.clamp(from, end - 4) - from);
            if a >= from && a.checked_add(4).is_some_and(|e| e <= end) { word } else { 0 }
        };
        for y in 0..gy {
            for tx in 0..gx * GROUP {
                let at = tx * 4;
                if at >= row_bytes || y >= height {
                    continue;
                }
                let row = term(rows_at + y * 4);
                let mut word = 0;
                if element >= 4 {
                    let x = at / element;
                    word = word_at(place(x, row) + (at - x * element));
                } else {
                    for k in 0..4 {
                        let b = at + k;
                        if b < row_bytes {
                            let x = b / element;
                            let a = place(x, row) + (b - x * element);
                            word |= ((word_at(a & !3) >> ((a & 3) * 8)) & 0xff) << (k * 8);
                        }
                    }
                }
                let o = (out_at + y * pitch + at) as usize;
                linear[o..o + 4].copy_from_slice(&word.to_le_bytes());
            }
        }
    }

    /// Every subresource the program untiles from the packed terms comes out as the CPU untile puts it, from bytes
    /// that differ everywhere.
    fn matches_the_cpu_untile(s: &Surface) {
        let packed = pack(s).expect("a texture the program covers");
        let plane = s.plane();
        let element = plane.element_bytes() as u64;
        let tiled: Vec<u8> = (0..s.size()).map(|i| (i ^ (i >> 8) ^ (i >> 16)).wrapping_mul(31) as u8).collect();
        let mut offset = 0u64;
        let mut subresources = Vec::new();
        for slice in 0..plane.array_size() {
            for mip in 0..plane.mip_count() {
                let (w, h, _, _) = plane.mip_extent(mip).unwrap();
                let row_bytes = u64::from(w) * element;
                let pitch = row_bytes.next_multiple_of(256);
                subresources.push((mip, slice, offset, pitch, row_bytes, h));
                offset = (offset + pitch * u64::from(h)).next_multiple_of(512);
            }
        }
        assert_eq!(packed.mips.len(), subresources.len());
        let (mut cpu, mut gpu) = (vec![0u8; offset as usize], vec![0u8; offset as usize]);
        for (i, &(mip, slice, out, pitch, row_bytes, rows)) in subresources.iter().enumerate() {
            let r = Rows { mip, slice, offset: out as usize, pitch: pitch as usize, rows, row_bytes: row_bytes as usize, depth: 1 };
            assert!(untile::untile(s, &tiled, &r, &mut cpu), "{r:?}");
            let d = dispatch(&packed.mips[i], 0..s.size(), out, pitch, row_bytes, rows).expect("a dispatch");
            run(&d.0, d.1, &packed.words, &tiled, &mut gpu);
            let own = span(s, slice, mip).unwrap();
            let mut alone = vec![0u8; offset as usize];
            let d = dispatch(&packed.mips[i], own.clone(), out, pitch, row_bytes, rows).expect("a dispatch of its own bytes");
            run(&d.0, d.1, &packed.words, &tiled[own.start as usize..own.end as usize], &mut alone);
            for y in 0..rows as usize {
                let at = out as usize + y * pitch as usize;
                let row = at..at + row_bytes as usize;
                assert_eq!(gpu[row.clone()], cpu[row.clone()], "mip {mip}, slice {slice}, row {y}");
                assert_eq!(alone[row.clone()], cpu[row], "mip {mip}, slice {slice}, row {y}, given only its own bytes");
            }
        }
    }

    #[test]
    fn the_program_untiles_as_the_cpu_does() {
        matches_the_cpu_untile(&surface(3, 64, 64, 1, 1, 28));
        matches_the_cpu_untile(&surface(3, 200, 120, 3, 0, 28));
        matches_the_cpu_untile(&surface(3, 256, 256, 2, 0, 71));
        matches_the_cpu_untile(&surface(3, 512, 64, 1, 4, 61));
        matches_the_cpu_untile(&surface(3, 1024, 1024, 1, 0, 2));
        matches_the_cpu_untile(&surface(3, 130, 70, 1, 0, 49));
        matches_the_cpu_untile(&surface(3, 2048, 2048, 1, 0, 98));
    }

    #[test]
    fn volumes_stay_on_the_cpu() {
        let volume = texture_surface(Desc {
            dimension: 4,
            alignment: 0,
            width: 32,
            height: 32,
            slices: 32,
            mips: 1,
            format: 28,
            samples: 1,
            quality: 0,
            layout: 261,
            flags: 0,
        })
        .unwrap();
        assert!(untile::supported(&volume), "a volume the CPU untiles");
        assert!(pack(&volume).is_none());
    }

    #[test]
    fn a_dispatch_reads_and_writes_only_inside_its_bounds() {
        let mip = Mip { base: 0, low: 0xff, element: 4, run: 4, columns_at: 0, rows_at: 64, width: 16, height: 8 };
        let (c, groups) = dispatch(&mip, 0..4096, 512, 256, 64, 8).unwrap();
        assert_eq!(groups, [1, 8]);
        assert_eq!(c[6], 64, "row bytes");
        assert_eq!(c[10..], [0, 4096], "the bytes it reads");
        assert_eq!(dispatch(&mip, 0..4096, 512, 256, 1024, 100).unwrap().0[6..8], [64, 8], "clamped to the terms");
        assert!(dispatch(&mip, 0..4096, 0, 32, 64, 8).is_none(), "a pitch shorter than a row");
        assert!(dispatch(&mip, 0..4096, u64::from(u32::MAX), 256, 64, 8).is_none(), "rows past 32-bit offsets");
        assert!(dispatch(&mip, 0..1 << 32, 0, 256, 64, 8).is_none(), "a texture past 32-bit offsets");
        assert!(dispatch(&mip, 0..4096, 0, 256, 2, 8).is_none(), "less than an element");
        assert!(dispatch(&mip, 256..258, 0, 256, 64, 8).is_none(), "less than a dword to read");
        assert!(dispatch(&mip, 258..4096, 0, 256, 64, 8).is_none(), "bytes from off a dword");
    }
}
