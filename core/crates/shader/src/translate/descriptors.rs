//! Where a descriptor in SGPRs came from, traced back through the program to the scalar load that read it: a table
//! root parameter and a byte offset in its table (the heap-indexed form, `crate::binding`), or something else, named
//! for the refusal and the census.

use crate::container::native::{NativeProgram, RootType};
use crate::ir::BlockId;
use crate::ir::effects::Reg;
use crate::ir::sources::{Source, Sources};
use crate::isa::{Fields, Inst, Operand};

/// A descriptor's origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Read by the scalar load `load` (block and index) from the table or heap that root parameter `param` (an index
    /// into the program's layout) points at, `offset` bytes in plus the load's SGPR offset if it has one; `high` says
    /// where the load's high address half came from.
    Indexed { param: usize, root: RootType, load: (BlockId, usize), offset: i64, soffset: Option<Operand>, high: String },
    /// Anything else, by shape: what the census counts and a refusal names.
    Other(String),
}

/// The origin of the `dwords` SGPRs from `first` as instruction `index` of block `block` reads them.
pub fn trace(sources: &Sources, native: &NativeProgram, block: BlockId, index: usize, first: u8, dwords: u8) -> Origin {
    let other = |s: &str| Origin::Other(s.into());
    let (b, i, at) = match def(sources, block, index, first) {
        (Source::Entry, r) => return other(&format!("user SGPRs ({})", param_kind(native, r))),
        (Source::Many, _) => return other("several definitions"),
        (Source::At(b, i), r) => (b, i, r),
    };
    let inst: &Inst = &sources.program.blocks[b as usize].insts[i];
    let name = inst.op.name();
    let loaded =
        name.strip_prefix("s_load_dword").and_then(|w| if w.is_empty() { Some(1) } else { w.strip_prefix('x')?.parse::<u8>().ok() });
    let (Fields::Smem(s), Some(n)) = (&inst.fields, loaded) else { return other(&format!("written by {name}")) };
    if at < s.sdata || u32::from(at) + u32::from(dwords) > u32::from(s.sdata) + u32::from(n) {
        return other("split across loads");
    }
    if (1..dwords).any(|k| def(sources, block, index, first.wrapping_add(k)) != (Source::At(b, i), at + k)) {
        return other("its dwords from different definitions");
    }
    let offset = i64::from(s.offset) + 4 * i64::from(at - s.sdata);
    let high = match def(sources, b, i, s.sbase.wrapping_add(1)) {
        (Source::Entry, r) => format!("high half from user SGPRs ({})", param_kind(native, r)),
        (Source::Many, _) => "high half from several definitions".into(),
        (Source::At(hb, hi), _) => {
            let h = &sources.program.blocks[hb as usize].insts[hi];
            match (h.op.name(), &h.fields) {
                ("s_mov_b32", Fields::Sop1 { src0: Operand::Literal(_) | Operand::Int(_), .. }) | ("s_movk_i32", _) => {
                    "high half a constant".into()
                }
                (name, _) => format!("high half by {name}"),
            }
        }
    };
    let by = if s.soffset.is_some() { " with an SGPR offset" } else { "" };
    match def(sources, b, i, s.sbase) {
        (Source::Entry, r) => match param_of(native, r) {
            Some(param) if matches!(native.layout[param].root, RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap) => {
                Origin::Indexed { param, root: native.layout[param].root, load: (b, i), offset, soffset: s.soffset, high }
            }
            Some(param) => other(&format!("s_load{by} from a {} root parameter, {high}", root_label(native.layout[param].root))),
            None => other(&format!("s_load{by} from user SGPRs of no parameter, {high}")),
        },
        (Source::At(lb, li), _) => {
            other(&format!("s_load{by} from an address by {}, {high}", sources.program.blocks[lb as usize].insts[li].op.name()))
        }
        (Source::Many, _) => other(&format!("s_load{by} from an address with several definitions, {high}")),
    }
}

/// The definition of `reg` reaching instruction `index` of block `block`, seen through SGPR copies (`s_mov_b32` and
/// `s_mov_b64` of SGPRs): where the value was made, and the register it was made in.
fn def(sources: &Sources, mut block: BlockId, mut index: usize, mut reg: u8) -> (Source, u8) {
    for _ in 0..64 {
        let s = sources.source(block, index, Reg::S(reg));
        let Source::At(b, i) = s else { return (s, reg) };
        let inst = &sources.program.blocks[b as usize].insts[i];
        let from = match (inst.op.name(), &inst.fields) {
            ("s_mov_b32", Fields::Sop1 { src0: Operand::Sgpr(x), .. }) => *x,
            ("s_mov_b64", Fields::Sop1 { sdst: Operand::Sgpr(d), src0: Operand::Sgpr(x) }) => x.wrapping_add(reg.wrapping_sub(*d)),
            _ => return (s, reg),
        };
        (block, index, reg) = (b, i, from);
    }
    (Source::Many, reg)
}

/// The user SGPR whose value `reg` holds as instruction `index` of block `block` reads it, seen through copies: `None`
/// for one the program wrote.
pub fn entry(sources: &Sources, block: BlockId, index: usize, reg: u8) -> Option<u8> {
    match def(sources, block, index, reg) {
        (Source::Entry, r) => Some(r),
        _ => None,
    }
}

/// The values of the `dwords` SGPRs from `first` as instruction `index` of block `block` reads them, where each is a
/// constant the program computes in scalar operations from constants ([`folded`]): the S# a static sampler compiles
/// to, for one.
pub fn constant(sources: &Sources, block: BlockId, index: usize, first: u8, dwords: u8) -> Option<Vec<u32>> {
    (0..dwords).map(|k| folded(sources, block, index, first.wrapping_add(k), 0)).collect()
}

/// The value of `reg` as instruction `index` of block `block` reads it, where the program makes it from constants:
/// moves (`s_mov_b32`, `s_mov_b64`, `s_movk_i32`), `s_not_b32`, `s_brev_b32`, `s_bfm_b32` and the 32-bit bitwise,
/// shift and arithmetic operations, of constants or of SGPRs that are themselves such values.
fn folded(sources: &Sources, block: BlockId, index: usize, reg: u8, depth: u32) -> Option<u32> {
    if depth > 16 {
        return None;
    }
    let (Source::At(b, i), at) = def(sources, block, index, reg) else { return None };
    let inst = &sources.program.blocks[b as usize].insts[i];
    let wide = |o: &Operand| match *o {
        Operand::Literal(x) => Some(u64::from(x)),
        Operand::Int(n) => Some(i64::from(n) as u64),
        _ => None,
    };
    let value = |o: &Operand| match *o {
        Operand::Sgpr(x) => folded(sources, b, i, x, depth + 1),
        _ => wide(o).map(|v| v as u32),
    };
    match (inst.op.name(), &inst.fields) {
        ("s_mov_b32", Fields::Sop1 { src0, .. }) => value(src0),
        ("s_movk_i32", Fields::Sopk { simm16, .. }) => Some(i32::from(*simm16 as i16) as u32),
        ("s_mov_b64", Fields::Sop1 { sdst: Operand::Sgpr(d), src0 }) => {
            let v = wide(src0)?;
            Some(if at == *d { v as u32 } else { (v >> 32) as u32 })
        }
        ("s_not_b32", Fields::Sop1 { src0, .. }) => Some(!value(src0)?),
        ("s_brev_b32", Fields::Sop1 { src0, .. }) => Some(value(src0)?.reverse_bits()),
        (name, Fields::Sop2 { src0, src1, .. }) => {
            let (x, y) = (value(src0)?, value(src1)?);
            Some(match name {
                "s_bfm_b32" => (((1u64 << (x & 31)) - 1) as u32) << (y & 31),
                "s_and_b32" => x & y,
                "s_or_b32" => x | y,
                "s_xor_b32" => x ^ y,
                "s_andn2_b32" => x & !y,
                "s_orn2_b32" => x | !y,
                "s_lshl_b32" => x << (y & 31),
                "s_lshr_b32" => x >> (y & 31),
                "s_ashr_i32" => ((x as i32) >> (y & 31)) as u32,
                "s_add_u32" | "s_add_i32" => x.wrapping_add(y),
                "s_sub_u32" | "s_sub_i32" => x.wrapping_sub(y),
                "s_mul_i32" => x.wrapping_mul(y),
                _ => return None,
            })
        }
        _ => None,
    }
}

impl Origin {
    /// Its shape, without offsets or parameter numbers: what the census counts.
    pub fn shape(&self) -> String {
        match self {
            Origin::Indexed { root, soffset, high, .. } => {
                let by = if soffset.is_some() { " with an SGPR offset" } else { "" };
                format!("s_load{by} from a {} root parameter, {high}", root_label(*root))
            }
            Origin::Other(s) => s.clone(),
        }
    }
}

/// The root parameter whose user SGPRs hold `sgpr`.
fn param_of(native: &NativeProgram, sgpr: u8) -> Option<usize> {
    native.layout.iter().position(|p| {
        let first = u32::from(native.stage.user_sgpr(p.user_data));
        (first..first + p.sgprs.max(1)).contains(&u32::from(sgpr))
    })
}

fn param_kind(native: &NativeProgram, sgpr: u8) -> &'static str {
    param_of(native, sgpr).map_or("no parameter", |p| root_label(native.layout[p].root))
}

fn root_label(root: RootType) -> &'static str {
    match root {
        RootType::Constants => "constants",
        RootType::Descriptor => "root descriptor",
        RootType::Table => "table",
        RootType::StaticSampler => "static sampler",
        RootType::ResourceHeap => "resource heap",
        RootType::SamplerHeap => "sampler heap",
        RootType::VertexBuffers => "vertex-buffer table",
        RootType::BaseVertex => "base vertex",
        RootType::StartInstance => "start instance",
        RootType::Other(_) => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::native::{ComputeIo, RootParam};
    use crate::container::{HwStage, StageIo, Wave};
    use crate::ir::Program;
    use crate::testing::Asm;
    use Operand::*;

    fn param(root: RootType, user_data: u8, sgprs: u32) -> RootParam {
        RootParam { root, table_offset_dwords: 0, sgprs, base_register: 0, user_data, slot: 0 }
    }

    fn native(code: Vec<u32>) -> NativeProgram {
        NativeProgram {
            stage: HwStage::Cs,
            wave: Wave::W32,
            vgprs: 256,
            sgprs: 106,
            lds_bytes: 0,
            layout: vec![param(RootType::Constants, 0, 2), param(RootType::Table, 4, 1)],
            used: Vec::new(),
            io: StageIo::Cs(ComputeIo { rsrc2: 6 << 1, threads: [32, 1, 1] }),
            code,
        }
    }

    fn traced(a: Asm, first: u8, dwords: u8) -> Origin {
        let n = native(a.finish());
        let p = Program::build(&n.code, n.stage, n.wave).unwrap();
        let last = p.blocks.len() as BlockId - 1;
        trace(&Sources::new(&p), &n, last, p.blocks[last as usize].insts.len(), first, dwords)
    }

    fn table_load(a: &mut Asm, soffset: Option<Operand>) {
        a.sop1("s_mov_b32", Sgpr(5), Literal(0x1234));
        a.smem("s_load_dwordx8", 8, 4, 0x40, soffset);
    }

    #[test]
    fn a_descriptor_loaded_from_a_table_parameter_is_that_table_at_its_offset_and_sgpr_offset() {
        let mut a = Asm::new();
        table_load(&mut a, None);
        let high = "high half a constant".to_string();
        assert_eq!(
            traced(a, 8, 8),
            Origin::Indexed { param: 1, root: RootType::Table, load: (0, 1), offset: 0x40, soffset: None, high: high.clone() }
        );
        let mut a = Asm::new();
        table_load(&mut a, Some(Sgpr(1)));
        assert_eq!(
            traced(a, 12, 4),
            Origin::Indexed { param: 1, root: RootType::Table, load: (0, 1), offset: 0x50, soffset: Some(Sgpr(1)), high }
        );
    }

    #[test]
    fn constant_sgprs_are_read_through_the_ways_compilers_build_them() {
        let mut a = Asm::new();
        a.sopk("s_movk_i32", Sgpr(16), 0x3092);
        a.sop2("s_bfm_b32", Sgpr(17), Int(12), Int(12));
        a.sop1("s_mov_b64", Sgpr(18), Literal(0x1850_0000));
        a.sop1("s_mov_b64", Sgpr(20), Int(-2));
        a.sop1("s_mov_b32", Sgpr(22), Sgpr(17));
        a.sopk("s_movk_i32", Sgpr(23), 0x8000);
        a.sop1("s_not_b32", Sgpr(24), Sgpr(16));
        a.sop1("s_brev_b32", Sgpr(25), Int(1));
        a.sop2("s_or_b32", Sgpr(26), Sgpr(25), Sgpr(17));
        a.sop2("s_lshl_b32", Sgpr(27), Literal(0x30), Int(4));
        a.smem("s_load_dword", 28, 4, 0, None);
        a.sop2("s_or_b32", Sgpr(29), Sgpr(28), Int(1));
        let n = native(a.finish());
        let p = Program::build(&n.code, n.stage, n.wave).unwrap();
        let p = Sources::new(&p);
        let end = p.program.blocks[0].insts.len();
        assert_eq!(constant(&p, 0, end, 16, 4), Some(vec![0x3092, 0xFF_F000, 0x1850_0000, 0]), "a 64-bit literal zero-extends");
        assert_eq!(constant(&p, 0, end, 20, 4), Some(vec![0xFFFF_FFFE, 0xFFFF_FFFF, 0xFF_F000, 0xFFFF_8000]));
        assert_eq!(constant(&p, 0, end, 24, 4), Some(vec![!0x3092, 0x8000_0000, 0x80FF_F000, 0x300]), "folded from constants");
        assert_eq!(constant(&p, 0, end, 26, 3), None, "loaded");
        assert_eq!(constant(&p, 0, end, 29, 1), None, "made from a loaded value");
    }

    #[test]
    fn copies_of_the_base_and_of_the_descriptor_are_seen_through() {
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(20), Sgpr(4));
        a.sopk("s_movk_i32", Sgpr(21), 0);
        a.smem("s_load_dwordx8", 8, 20, 0x60, None);
        a.sop1("s_mov_b64", Sgpr(30), Sgpr(12));
        a.sop1("s_mov_b64", Sgpr(32), Sgpr(14));
        let high = "high half a constant".into();
        assert_eq!(traced(a, 30, 4), Origin::Indexed { param: 1, root: RootType::Table, load: (0, 2), offset: 0x70, soffset: None, high });
    }

    #[test]
    fn every_other_shape_is_named() {
        let mut a = Asm::new();
        table_load(&mut a, None);
        assert_eq!(traced(a, 12, 8), Origin::Other("split across loads".into()));

        let mut a = Asm::new();
        table_load(&mut a, None);
        a.sop1("s_mov_b32", Sgpr(9), Int(0));
        assert_eq!(traced(a, 8, 4), Origin::Other("its dwords from different definitions".into()));

        let mut a = Asm::new();
        a.smem("s_load_dwordx4", 8, 0, 0, None);
        assert_eq!(traced(a, 8, 4), Origin::Other("s_load from a constants root parameter, high half from user SGPRs (constants)".into()));

        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(8), Int(0));
        assert_eq!(traced(a, 8, 4), Origin::Other("written by s_mov_b32".into()));

        assert_eq!(traced(Asm::new(), 4, 1), Origin::Other("user SGPRs (table)".into()));
    }
}
