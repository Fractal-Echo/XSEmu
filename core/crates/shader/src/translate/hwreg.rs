//! Hardware registers: `s_setreg_b32`, `s_setreg_imm32_b32`, `s_getreg_b32`, `s_denorm_mode` and `s_round_mode`.
//!
//! The float mode (`MODE` bits 0-7: rounding, then fp32 and fp16/fp64 denormals) is tracked statically. A program may
//! set it only in its prologue (the entry block, when nothing branches back to it, up to its first non-scalar
//! instruction); after that a write must leave its denormal bits as they were (rounding, always to nearest even, can
//! be written anywhere). The mode the prologue leaves becomes the DXIL function's
//! `fp32-denorm-mode`. Rounding to nearest even is what the host does, so it's a no-op. Any other rounding, fp32
//! denormals flushed on input or output alone, fp16/fp64 denormals flushed (D3D preserves them), the bits past the float
//! mode, and a mode written from a register are refused with the value. With no write, the program keeps the host's
//! default (`any`): the translator doesn't know the mode the program starts with.
//!
//! `FLAT_SCR_LO`/`FLAT_SCR_HI` set the flat scratch base, which only scratch and private flat addressing read; those
//! instructions are refused under their own names, so the writes have nothing to do. `s_getreg_b32` reads the float
//! mode bits a write set; every other register, and every other read, is refused.

use super::{Ctx, Refusal, Result};
use crate::dxil::Attr;
use crate::ir::Program;
use crate::isa::{Fields, Format, Inst, Op};

pub const MODE: u8 = 1;
pub const FLAT_SCR_LO: u8 = 20;
pub const FLAT_SCR_HI: u8 = 21;

const ROUND: u32 = 0xF;
const FP32_DENORM: u32 = 0x30;
const FP16_64_DENORM: u32 = 0xC0;
const FLOAT_MODE: u32 = 0xFF;

/// A bit field of a hardware register, as `simm16` names it: `id` in bits 0-5, the offset in 6-10, the size less one
/// in 11-15.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Field {
    pub id: u8,
    pub offset: u8,
    pub size: u8,
}

impl Field {
    pub fn decode(simm16: u16) -> Field {
        Field { id: (simm16 & 0x3F) as u8, offset: (simm16 >> 6 & 0x1F) as u8, size: (simm16 >> 11 & 0x1F) as u8 + 1 }
    }

    /// The field's bits in its register.
    pub fn mask(self) -> u32 {
        (u32::MAX >> (32 - u32::from(self.size))).checked_shl(self.offset.into()).unwrap_or(0)
    }
}

impl std::fmt::Display for Field {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let end = u32::from(self.offset) + u32::from(self.size);
        write!(f, "hwreg {} [{}:{end}]", self.id, self.offset)
    }
}

/// The `MODE` bits a write has set, and their values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mode {
    pub known: u32,
    pub value: u32,
}

impl Mode {
    fn write(self, field: Field, value: u32) -> Mode {
        let mask = field.mask();
        Mode { known: self.known | mask, value: (self.value & !mask) | (value << field.offset & mask) }
    }

    /// The field as this mode holds it, if a write set all of it.
    pub fn read(self, field: Field) -> Option<u32> {
        let mask = field.mask();
        (field.id == MODE && self.known & mask == mask).then(|| (self.value & mask) >> field.offset)
    }

    /// Why the host can't take this mode, if it can't.
    fn unexpressible(self) -> Option<&'static str> {
        let (known, value) = (self.known, self.value);
        if known & !FLOAT_MODE != 0 {
            Some("sets MODE bits past the float mode")
        } else if value & known & ROUND != 0 {
            Some("rounds other than to nearest even")
        } else if known & FP32_DENORM != 0 && (known & FP32_DENORM != FP32_DENORM || !matches!(value & FP32_DENORM, 0 | FP32_DENORM)) {
            Some("flushes fp32 denormals on input or output alone")
        } else if known & FP16_64_DENORM & !value != 0 {
            Some("flushes fp16/fp64 denormals")
        } else {
            None
        }
    }

    /// What the host does differently by the mode: its denormal bits, known or not. Rounding is always to nearest
    /// even, since any other is refused.
    fn denorm_bits(self) -> (u32, u32) {
        (self.known & !ROUND, self.value & !ROUND)
    }

    /// The function attribute that gives the host this mode's fp32 denormals, when a write set them.
    pub fn denorm(self) -> Option<Attr> {
        let attr = if self.value & FP32_DENORM == 0 { Attr::Fp32DenormFtz } else { Attr::Fp32DenormPreserve };
        (self.known & FP32_DENORM == FP32_DENORM).then_some(attr)
    }
}

/// Whether the operation reads or writes a hardware register.
pub fn accesses(op: Op) -> bool {
    matches!(op.name(), "s_setreg_b32" | "s_setreg_imm32_b32" | "s_getreg_b32" | "s_denorm_mode" | "s_round_mode")
}

/// The field an instruction writes, and the value when it is a constant.
pub fn written(inst: &Inst) -> Option<(Field, Option<u32>)> {
    match (inst.op.name(), &inst.fields) {
        ("s_setreg_imm32_b32", Fields::Sopk { simm16, imm32, .. }) => Some((Field::decode(*simm16), *imm32)),
        ("s_setreg_b32", Fields::Sopk { simm16, .. }) => Some((Field::decode(*simm16), None)),
        ("s_denorm_mode", Fields::Sopp { simm16 }) => Some((Field { id: MODE, offset: 4, size: 4 }, Some(u32::from(simm16 & 0xF)))),
        ("s_round_mode", Fields::Sopp { simm16 }) => Some((Field { id: MODE, offset: 0, size: 4 }, Some(u32::from(simm16 & 0xF)))),
        _ => None,
    }
}

fn scalar(inst: &Inst) -> bool {
    matches!(inst.op.format(), Format::Sop1 | Format::Sop2 | Format::Sopk | Format::Sopc | Format::Sopp | Format::Smem)
}

/// The float mode the program runs in, or the write the host can't take.
pub fn scan(program: &Program) -> Result<Mode> {
    let mut mode = Mode::default();
    let mut prologue = program.blocks.first().is_some_and(|b| b.preds.is_empty());
    for (i, block) in program.blocks.iter().enumerate() {
        prologue &= i == 0;
        for inst in &block.insts {
            prologue &= scalar(inst);
            let Some((field, value)) = written(inst) else { continue };
            let refuse = |why| Refusal::Hwreg { op: inst.op, field, value, why };
            match field.id {
                FLAT_SCR_LO | FLAT_SCR_HI => {}
                MODE => {
                    let next = mode.write(field, value.ok_or(refuse("writes the float mode from a register"))?);
                    if let Some(why) = next.unexpressible() {
                        return Err(refuse(why));
                    }
                    if !prologue && next.denorm_bits() != mode.denorm_bits() {
                        return Err(refuse("changes the float mode after the program's start"));
                    }
                    mode = next;
                }
                _ => return Err(refuse("writes a register the translator doesn't model")),
            }
        }
    }
    Ok(mode)
}

/// Lowers a hardware register access. [`scan`] has taken every write already; `cx.mode` follows them in program order
/// for the reads.
pub(super) fn lower(cx: &mut Ctx<'_, '_>, inst: &Inst) -> Result<()> {
    if let Some((field, value)) = written(inst) {
        if let (MODE, Some(v)) = (field.id, value) {
            cx.mode = cx.mode.write(field, v);
        }
        return Ok(());
    }
    let Fields::Sopk { sdst, simm16, .. } = inst.fields else { return Err(Refusal::Op(inst.op)) };
    let field = Field::decode(simm16);
    let refuse = |why| Refusal::Hwreg { op: inst.op, field, value: None, why };
    if field.id != MODE {
        return Err(refuse("reads a register the translator doesn't model"));
    }
    let v = cx.mode.read(field).ok_or(refuse("reads float mode bits no write set"))?;
    let v = cx.i32(v.into());
    cx.dst(sdst, v)
}
