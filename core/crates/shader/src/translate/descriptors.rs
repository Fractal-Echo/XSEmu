//! Where a descriptor in SGPRs came from, traced back through the program to the scalar load that read it: a table
//! root parameter and a byte offset in its table (the heap-indexed form, `crate::binding`), or something else, named
//! for the refusal and the census.

use crate::container::native::{NativeProgram, RootType};
use crate::ir::effects::Reg;
use crate::ir::sources::{Source, source};
use crate::ir::{BlockId, Program};
use crate::isa::{Fields, Inst, Operand};

/// A descriptor's origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Read by one scalar load from the table that root parameter `param` (an index into the program's layout) points
    /// at, `offset` bytes in; `high` says where the load's high address half came from.
    Table { param: usize, offset: i64, high: String },
    /// Anything else, by shape: what the census counts and a refusal names.
    Other(String),
}

/// The origin of the `dwords` SGPRs from `first` as instruction `index` of block `block` reads them.
pub fn trace(program: &Program, native: &NativeProgram, block: BlockId, index: usize, first: u8, dwords: u8) -> Origin {
    let other = |s: &str| Origin::Other(s.into());
    let (b, i) = match source(program, block, index, Reg::S(first)) {
        Source::Entry => return other(&format!("user SGPRs ({})", param_kind(native, first))),
        Source::Many => return other("several definitions"),
        Source::At(b, i) => (b, i),
    };
    let inst: &Inst = &program.blocks[b as usize].insts[i];
    let name = inst.op.name();
    let Fields::Smem(s) = &inst.fields else { return other(&format!("written by {name}")) };
    let Some(n) = name.strip_prefix("s_load_dword").map(|w| w.strip_prefix('x').map_or(Some(1), |n| n.parse::<u8>().ok())) else {
        return other(&format!("written by {name}"));
    };
    let n = n.unwrap_or(0);
    if first < s.sdata || first + dwords > s.sdata + n {
        return other("split across loads");
    }
    if (1..dwords).any(|k| source(program, block, index, Reg::S(first + k)) != Source::At(b, i)) {
        return other("partly overwritten after its load");
    }
    let offset = i64::from(s.offset) + 4 * i64::from(first - s.sdata);
    let (lo, hi) = (source(program, b, i, Reg::S(s.sbase)), source(program, b, i, Reg::S(s.sbase + 1)));
    let high = match hi {
        Source::Entry => format!("high half from user SGPRs ({})", param_kind(native, s.sbase + 1)),
        Source::Many => "high half from several definitions".into(),
        Source::At(hb, hi) => {
            let h = &program.blocks[hb as usize].insts[hi];
            match h.fields {
                Fields::Sop1 { src0: Operand::Literal(_) | Operand::Int(_), .. } if h.op.name() == "s_mov_b32" => {
                    "high half a constant".into()
                }
                _ => format!("high half by {}", h.op.name()),
            }
        }
    };
    let lo_from = match lo {
        Source::Entry => param_of(native, s.sbase),
        _ => None,
    };
    match lo_from {
        Some(param) if native.layout[param].root == RootType::Table => {
            if s.soffset.is_some() {
                return other(&format!("s_load from a table with an SGPR offset, {high}"));
            }
            Origin::Table { param, offset, high }
        }
        Some(param) => other(&format!("s_load from a {} root parameter, {high}", root_label(native.layout[param].root))),
        None => match lo {
            Source::At(lb, li) => other(&format!("s_load from an address by {}, {high}", program.blocks[lb as usize].insts[li].op.name())),
            Source::Many => other(&format!("s_load from an address with several definitions, {high}")),
            Source::Entry => other(&format!("s_load from user SGPRs of no parameter, {high}")),
        },
    }
}

impl Origin {
    /// Its shape, without offsets or parameter numbers: what the census counts.
    pub fn shape(&self) -> String {
        match self {
            Origin::Table { high, .. } => format!("s_load from a table, {high}"),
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
        RootType::Other(_) => "other",
    }
}
