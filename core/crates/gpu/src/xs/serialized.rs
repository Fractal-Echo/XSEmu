//! The console driver's serialized pipelines, which `Deserialize{Graphics,Compute}PipelineStateX` take: a title's
//! pipelines compiled ahead of time and shipped in its data. They are the driver's finalized programs, not shader
//! containers: GFX10 code bound to its own user-data layout, with the registers and tables it runs with. Read as
//! observed in a shipped title and checked against the same programs' containers, which hold the same tables.
//!
//! ```text
//! compute description  u64 root signature, then (u64 address, u64 bytes) of: the registers, the pipeline's own words,
//!                      the code, its metadata
//! registers (0x1C)     u32, u32, u32 0, u16 x3 thread-group size, u16 flags (bit 4 wave32), COMPUTE_PGM_RSRC1,
//!                      COMPUTE_PGM_RSRC2
//! metadata             u32 0x403, 5 header words, then entries of 8 u32, each led by its tag:
//!   0x41 a descriptor range the program reads: u32 kind (resource type | root type << 8), table offset in dwords,
//!        lower bound, stride, descriptor dwords | user-data dword << 8 | root parameter << 16, -1, 0
//!   0x42 how a range is read (not needed to translate)
//!   0x43 the end, then a hash
//! ```
//!
//! The registers and metadata are those of the `FSPX` part a container carries for code another compiler made
//! (`xsemu_shader::container::native::fspx`). Each root parameter arrives in user SGPRs: a table's address in one,
//! root constants in those up to the next parameter's; a static sampler's words are in the code.

use xsemu_shader::container::native::{ComputeIo, ResourceKind, RootParam, RootType, UsedResource};
use xsemu_shader::container::{HwStage, NativeProgram, StageIo, Wave};

/// A (pointer, size) pair of the description.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Block {
    pub at: u64,
    pub bytes: u64,
}

/// `DeserializeComputePipelineStateX`'s description.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ComputeDesc {
    pub root_signature: u64,
    pub registers: Block,
    pub pipeline: Block,
    pub code: Block,
    pub metadata: Block,
}

const REGISTERS: usize = 0x1C;
/// The registers' flags: the program runs in 32-lane waves.
const WAVE32: u32 = 1 << 4;
const COMPUTE_RECORD: u32 = 0x403;
const COMPUTE_HEADER: usize = 6;
const ENTRY: usize = 8;
const RANGE: u32 = 0x41;
const READ: u32 = 0x42;
const END: u32 = 0x43;

fn dwords(bytes: &[u8]) -> Vec<u32> {
    bytes.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect()
}

/// The compute program a serialized compute pipeline holds.
pub fn compute(registers: &[u8], metadata: &[u8], code: &[u8]) -> Result<NativeProgram, String> {
    if registers.len() != REGISTERS {
        return Err(format!("registers of {:#x} bytes, not {REGISTERS:#x}", registers.len()));
    }
    let r = dwords(registers);
    let (threads, flags, rsrc1, rsrc2) = ([r[3] & 0xFFFF, r[3] >> 16, r[4] & 0xFFFF], r[4] >> 16, r[5], r[6]);
    if threads.contains(&0) {
        return Err(format!("a thread group of {threads:?}"));
    }
    let meta = dwords(metadata);
    match meta.first() {
        Some(&COMPUTE_RECORD) => {}
        other => return Err(format!("metadata of an unknown kind ({other:#x?})")),
    }
    if code.is_empty() || !code.len().is_multiple_of(4) {
        return Err(format!("code of {:#x} bytes", code.len()));
    }
    let used = ranges(meta.get(COMPUTE_HEADER..).unwrap_or_default())?;
    let io = ComputeIo { rsrc2, threads };
    let wave = if flags & WAVE32 != 0 { Wave::W32 } else { Wave::W64 };
    let granule = if wave == Wave::W64 { 4 } else { 8 };
    Ok(NativeProgram {
        stage: HwStage::Cs,
        wave,
        vgprs: (((rsrc1 & 0x3F) + 1) * granule).min(256) as u16,
        // GFX10 gives every wave all of its addressable SGPRs.
        sgprs: 106,
        lds_bytes: io.lds_bytes(),
        layout: layout(&used, io.user_sgprs())?,
        used,
        io: StageIo::Cs(io),
        code: dwords(code),
    })
}

/// The descriptor ranges of a metadata's entries.
fn ranges(entries: &[u32]) -> Result<Vec<UsedResource>, String> {
    let mut used = Vec::new();
    for e in entries.chunks(ENTRY) {
        match e[0] {
            RANGE if e.len() == ENTRY => used.push(range(e)?),
            READ if e.len() == ENTRY => {}
            END => return Ok(used),
            tag => return Err(format!("a metadata entry tagged {tag:#x}")),
        }
    }
    Err("metadata with no end".into())
}

fn range(e: &[u32]) -> Result<UsedResource, String> {
    let kind = match e[1] & 0xFF {
        0 => ResourceKind::Srv,
        1 => ResourceKind::Sampler,
        2 => ResourceKind::Cbv,
        3 => ResourceKind::Uav,
        k => return Err(format!("a range of resource type {k}")),
    };
    let root = match (e[1] >> 8) & 0xFF {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        3 => RootType::Table,
        4 => RootType::StaticSampler,
        5 => RootType::ResourceHeap,
        6 => RootType::SamplerHeap,
        t => return Err(format!("a range under root type {t}")),
    };
    Ok(UsedResource {
        kind,
        root,
        table_offset_dwords: e[2],
        lower_bound: e[3],
        stride: e[4],
        dwords: e[5] as u8,
        user_data: (e[5] >> 8) as u8,
        slot: (e[5] >> 16) as u8,
    })
}

/// The root parameters the ranges arrive in, one per parameter: an address in user SGPRs, or root constants in the
/// user SGPRs up to the next parameter's (or the last user SGPR). A static sampler's words are in the code, so it has
/// none.
fn layout(used: &[UsedResource], user_sgprs: u8) -> Result<Vec<RootParam>, String> {
    let mut layout: Vec<RootParam> = Vec::new();
    for u in used {
        let sgprs = match u.root {
            RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap => 1,
            RootType::Descriptor => 2,
            RootType::StaticSampler => continue,
            RootType::Constants => {
                let next = used.iter().map(|o| o.user_data).filter(|&d| d > u.user_data).min().unwrap_or(user_sgprs);
                u32::from(
                    next.checked_sub(u.user_data)
                        .filter(|&n| n > 0)
                        .ok_or_else(|| format!("root constants at user data {} of {user_sgprs} user SGPRs", u.user_data))?,
                )
            }
            other => return Err(format!("a range under {other:?}")),
        };
        if !layout.iter().any(|p| p.slot == u.slot) {
            layout.push(RootParam {
                root: u.root,
                table_offset_dwords: 0,
                sgprs,
                base_register: u.lower_bound,
                user_data: u.user_data,
                slot: u.slot,
            });
        }
    }
    Ok(layout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// A record shaped as a shipped title's: a static sampler, an SRV table and a UAV table, one read entry, the end.
    fn metadata() -> Vec<u8> {
        bytes(&[
            0x403,
            0x144,
            0x80,
            0,
            0,
            0x5_0440, //
            RANGE,
            0x401,
            0,
            3,
            0,
            0x000B_0004,
            u32::MAX,
            0, //
            RANGE,
            0x300,
            0,
            0x10A,
            4,
            0x408,
            u32::MAX,
            0, //
            RANGE,
            0x303,
            8,
            0x17,
            4,
            0x408,
            u32::MAX,
            0, //
            READ,
            0,
            0x7_0001,
            0x10A,
            1,
            0,
            u32::MAX,
            0, //
            END,
            1,
            2,
            3,
            4,
            0,
            0,
            0,
        ])
    }

    #[test]
    fn a_serialized_compute_pipeline_gives_its_program() {
        let registers = bytes(&[0x4005_CF00, 0x6C09_0102, 0, 8 | 8 << 16, 1, 0x402C_0343, 0x1_0D8A]);
        let code = bytes(&[0xBF81_0000]);
        let p = compute(&registers, &metadata(), &code).unwrap();
        assert_eq!((p.stage, p.wave, p.vgprs, p.lds_bytes), (HwStage::Cs, Wave::W64, 16, 1024));
        assert_eq!(p.io, StageIo::Cs(ComputeIo { rsrc2: 0x1_0D8A, threads: [8, 8, 1] }));
        assert_eq!(p.code, vec![0xBF81_0000]);
        let sampler = UsedResource {
            kind: ResourceKind::Sampler,
            root: RootType::StaticSampler,
            table_offset_dwords: 0,
            lower_bound: 3,
            stride: 0,
            dwords: 4,
            user_data: 0,
            slot: 11,
        };
        let srv = UsedResource {
            kind: ResourceKind::Srv,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0x10A,
            stride: 4,
            dwords: 8,
            user_data: 4,
            slot: 0,
        };
        let uav = UsedResource { kind: ResourceKind::Uav, table_offset_dwords: 8, lower_bound: 0x17, ..srv };
        assert_eq!(p.used, vec![sampler, srv, uav]);
        let table = RootParam { root: RootType::Table, table_offset_dwords: 0, sgprs: 1, base_register: 0x10A, user_data: 4, slot: 0 };
        assert_eq!(p.layout, vec![table], "one parameter for both ranges of the table, none for the static sampler");
    }

    #[test]
    fn root_constants_take_the_user_sgprs_up_to_the_next_parameter() {
        let registers = bytes(&[0, 0, 0, 8 | 8 << 16, 1, 0x402C_0341, 0x98C]);
        let metadata = bytes(&[
            0x403,
            0x84,
            0x50,
            0,
            0,
            0x2_0440, //
            RANGE,
            0x303,
            0,
            0x37,
            4,
            0x408,
            u32::MAX,
            0, //
            RANGE,
            0x002,
            0,
            0x1F6,
            0,
            0x1_0504,
            u32::MAX,
            0, //
            END,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ]);
        let p = compute(&registers, &metadata, &bytes(&[0xBF81_0000])).unwrap();
        let constants =
            RootParam { root: RootType::Constants, table_offset_dwords: 0, sgprs: 1, base_register: 0x1F6, user_data: 5, slot: 1 };
        assert_eq!(p.layout[1], constants, "user data 5 of 6 user SGPRs");
        let wave32 = bytes(&[0, 0, 0, 8 | 8 << 16, 1 | 1 << 20, 0x402C_0341, 0x98C]);
        let p = compute(&wave32, &metadata, &bytes(&[0xBF81_0000])).unwrap();
        assert_eq!((p.wave, p.vgprs, p.io), (Wave::W32, 16, StageIo::Cs(ComputeIo { rsrc2: 0x98C, threads: [8, 8, 1] })));
    }

    #[test]
    fn records_the_core_cant_read_are_refused_with_their_reason() {
        let registers = bytes(&[0, 0, 0, 8 | 8 << 16, 1, 0x402C_0343, 0x98A]);
        let code = bytes(&[0xBF81_0000]);
        assert!(compute(&registers[..8], &metadata(), &code).unwrap_err().contains("registers"));
        let mut other = metadata();
        other[0] = 2;
        assert!(compute(&registers, &other, &code).unwrap_err().contains("unknown kind"));
        let mut tag = metadata();
        tag[6 * 4] = 0x44;
        assert!(compute(&registers, &tag, &code).unwrap_err().contains("0x44"));
        let unended = &metadata()[..metadata().len() - 32];
        assert!(compute(&registers, unended, &code).unwrap_err().contains("no end"));
        assert!(compute(&registers, &metadata(), &code[..2]).unwrap_err().contains("code"));
    }
}
