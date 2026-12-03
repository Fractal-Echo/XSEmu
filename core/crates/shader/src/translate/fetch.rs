//! The console's fetch subroutine, inlined. A console vertex program whose stage data names vertex inputs starts by
//! calling, with `s_swappc_b64 s[4:5], s[4:5]`, a subroutine the driver builds from the pipeline's input layout and
//! hands it in s[4:5]: it loads each input's element into the input's VGPRs (channel k into `vgpr + k`) and returns.
//! The translation does that work in the prologue, from the input layout the pipeline gives ([`attributes`]): each
//! element is a typed load in its format from its input-assembler slot's V# in `b1` ([`crate::binding::vertex_buffer`])
//! at byte `index * stride + offset`, the index the vertex's (`SV_VertexID`), or for per-instance data the start
//! instance plus the instance over the step rate; channels the format lacks read 0, and 1 for alpha, as D3D's input
//! assembler gives them, and an element past the buffer's end reads 0 in its channels. The call itself writes only its
//! return address. Only a call in the program's first block with no VGPR written before it is taken, so the loads
//! reach every instruction after it as the call's would.

use super::formats::{FLOAT, LAYOUTS, SINT, SNORM, UINT, UNORM, format};
use super::{Ctx, Refusal, Result, VGPR};
use crate::container::Signature;
use crate::container::native::VsInput;
use crate::dxil::BinOp;
use crate::ir::Program;
use crate::ir::effects::{Reg, effects};
use crate::isa::{Format, Op};

/// `D3D12_APPEND_ALIGNED_ELEMENT`: the element starts where the slot's previous one ends.
pub const APPEND_ALIGNED: u32 = u32::MAX;

/// An element of a pipeline's input layout (`D3D12_INPUT_ELEMENT_DESC`), its semantic name read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutElement {
    pub name: String,
    pub index: u32,
    /// A `DXGI_FORMAT`.
    pub format: u32,
    pub slot: u32,
    /// Bytes into the slot's vertex, or [`APPEND_ALIGNED`].
    pub offset: u32,
    pub per_instance: bool,
    pub step_rate: u32,
}

/// What the fetch loads for one vertex input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Attribute {
    /// The input-assembler slot.
    pub slot: u8,
    /// Bytes into the slot's vertex.
    pub offset: u32,
    /// GFX10's buffer format ([`format`]).
    pub format: u8,
    /// Each channel's source, as a V#'s DST_SEL has it: 0 zero, 1 one, 4 to 7 the format's x to w.
    pub select: [u8; 4],
    /// For per-instance data, the step rate (0: every instance reads the first); per-vertex, none.
    pub instance_rate: Option<u32>,
}

/// GFX10's buffer format of a channel layout ([`LAYOUTS`]) and number format.
fn buffer_format(layout: u8, number: u8) -> Option<u8> {
    (1..=super::formats::LAST).find(|&v| format(v) == Some((layout, number))).map(|v| v as u8)
}

/// The buffer format of a vertex element's `DXGI_FORMAT`, and whether its channels are stored blue first (BGRA).
fn vertex_format(dxgi: u32) -> Option<(u8, bool)> {
    let (layout, number, bgra) = match dxgi {
        2 => (14, FLOAT, false),
        3 => (14, UINT, false),
        4 => (14, SINT, false),
        6 => (13, FLOAT, false),
        7 => (13, UINT, false),
        8 => (13, SINT, false),
        10 => (12, FLOAT, false),
        11 => (12, UNORM, false),
        12 => (12, UINT, false),
        13 => (12, SNORM, false),
        14 => (12, SINT, false),
        16 => (11, FLOAT, false),
        17 => (11, UINT, false),
        18 => (11, SINT, false),
        24 => (9, UNORM, false),
        25 => (9, UINT, false),
        26 => (6, FLOAT, false),
        28 => (10, UNORM, false),
        30 => (10, UINT, false),
        31 => (10, SNORM, false),
        32 => (10, SINT, false),
        34 => (5, FLOAT, false),
        35 => (5, UNORM, false),
        36 => (5, UINT, false),
        37 => (5, SNORM, false),
        38 => (5, SINT, false),
        41 => (4, FLOAT, false),
        42 => (4, UINT, false),
        43 => (4, SINT, false),
        49 => (3, UNORM, false),
        50 => (3, UINT, false),
        51 => (3, SNORM, false),
        52 => (3, SINT, false),
        54 => (2, FLOAT, false),
        56 => (2, UNORM, false),
        57 => (2, UINT, false),
        58 => (2, SNORM, false),
        59 => (2, SINT, false),
        61 => (1, UNORM, false),
        62 => (1, UINT, false),
        63 => (1, SNORM, false),
        64 => (1, SINT, false),
        87 => (10, UNORM, true),
        _ => return None,
    };
    Some((buffer_format(layout, number)?, bgra))
}

/// A buffer format's channel layout.
fn format_layout(format: u8) -> u8 {
    super::formats::format(format.into()).expect("a format from the table").0
}

/// The attribute each of a vertex program's `inputs` loads: the element of `layout` whose semantic name (in any case)
/// and index are those of the input's register in the program's input `signature`. An appended element starts where its
/// slot's previous one ends, aligned to its size up to 4 bytes.
pub fn attributes(signature: &Signature, inputs: &[VsInput], layout: &[LayoutElement]) -> std::result::Result<Vec<Attribute>, String> {
    // Where each slot's last element ends, unknown after an element whose format the fetch doesn't take.
    let mut ends = [Some(0u32); crate::binding::VERTEX_BUFFER_SLOTS as usize];
    let mut placed = Vec::with_capacity(layout.len());
    for e in layout {
        let end = ends.get_mut(e.slot as usize).ok_or_else(|| format!("{}{} is in input slot {}", e.name, e.index, e.slot))?;
        let bytes = vertex_format(e.format).map(|(format, _)| super::formats::bytes(format_layout(format)));
        let offset = match e.offset {
            APPEND_ALIGNED => end.zip(bytes).map(|(end, bytes)| end.next_multiple_of(bytes.min(4))),
            offset => Some(offset),
        };
        *end = offset.zip(bytes).map(|(offset, bytes)| offset.saturating_add(bytes));
        placed.push(offset);
    }
    inputs
        .iter()
        .map(|input| {
            let mut named = signature.elements.iter().filter(|s| s.register == u32::from(input.row) && s.stream == 0);
            let s = named.next().ok_or_else(|| format!("vertex input register {} isn't in the signature", input.row))?;
            if named.next().is_some() {
                return Err(format!("vertex input register {} packs several elements", input.row));
            }
            let (k, e) = layout
                .iter()
                .enumerate()
                .find(|(_, e)| e.name.eq_ignore_ascii_case(&s.name) && e.index == s.semantic_index)
                .ok_or_else(|| format!("the input layout has no {}{}", s.name, s.semantic_index))?;
            let (format, bgra) = vertex_format(e.format).ok_or_else(|| format!("{}{} has DXGI format {}", e.name, e.index, e.format))?;
            let offset = placed[k]
                .ok_or_else(|| format!("{}{} is appended after an element of a format the fetch doesn't take", e.name, e.index))?;
            let channels = LAYOUTS[usize::from(format_layout(format))].len() as u8;
            let mut select: [u8; 4] = std::array::from_fn(|c| match c as u8 {
                c if c < channels => 4 + c,
                3 => 1,
                _ => 0,
            });
            if bgra {
                select.swap(0, 2);
            }
            Ok(Attribute { slot: e.slot as u8, offset, format, select, instance_rate: e.per_instance.then_some(e.step_rate) })
        })
        .collect()
}

/// Checks that a vertex program calls the fetch at most once, and with inputs, where its loads can stand for it: in its
/// first block, which no branch returns to, after no VGPR or memory is written, the inputs' VGPRs below v256.
pub(super) fn check_call(program: &Program, inputs: &[VsInput]) -> Result<()> {
    let calls = program.blocks.iter().flat_map(|b| &b.insts).filter(|i| i.op == Op::SSwappcB64).count();
    if calls > 1 {
        return Err(Refusal::Form(Op::SSwappcB64, "more than one fetch call"));
    }
    if inputs.is_empty() {
        return Ok(());
    }
    if inputs.iter().any(|i| u32::from(i.vgpr) + 8 - i.mask.leading_zeros() > 256) {
        return Err(Refusal::Form(Op::SSwappcB64, "vertex inputs past v255"));
    }
    if program.blocks.first().is_some_and(|b| !b.preds.is_empty()) {
        return Err(Refusal::Form(Op::SSwappcB64, "a fetch call in a block a branch returns to"));
    }
    let first = program.blocks.first().map_or(&[][..], |b| &b.insts[..]);
    for inst in first {
        if inst.op == Op::SSwappcB64 {
            return Ok(());
        }
        if effects(inst, program.wave).writes.iter().any(|r| matches!(r, Reg::V(_))) {
            return Err(Refusal::Form(Op::SSwappcB64, "a fetch call after the program writes a VGPR"));
        }
        if writes_memory(inst.op) {
            return Err(Refusal::Form(Op::SSwappcB64, "a fetch call after the program writes memory"));
        }
    }
    Err(Refusal::Form(Op::SSwappcB64, "vertex inputs with no fetch call in the program's first block"))
}

/// Whether `op` can write memory: a vector memory instruction that writes no VGPR (any that does is refused before
/// this asks), or a scalar store or atomic.
fn writes_memory(op: Op) -> bool {
    match op.format() {
        Format::Mubuf | Format::Mtbuf | Format::Mimg | Format::Flat | Format::Global | Format::Scratch => true,
        Format::Smem => op.name().contains("store") || op.name().contains("atomic"),
        _ => false,
    }
}

impl Ctx<'_, '_> {
    /// Loads each input's attribute into its VGPRs; after the system values, in a prologue that binds `b1`.
    pub(super) fn fetch(&mut self, fetched: &[(VsInput, Attribute)]) {
        let (vertex, instance) = (self.get(VGPR), self.get(VGPR + 3));
        for (input, a) in fetched {
            let index = match a.instance_rate {
                None => vertex,
                Some(rate) => {
                    let start = self.start_instance();
                    if rate == 0 {
                        start
                    } else {
                        let k = self.i32(rate.into());
                        let step = self.b.bin(BinOp::UDiv, instance, k);
                        self.b.bin(BinOp::Add, start, step)
                    }
                }
            };
            let channels = 8 - input.mask.leading_zeros();
            super::memory::fetch_element(self, a, index, input.vgpr, channels);
        }
    }
}
