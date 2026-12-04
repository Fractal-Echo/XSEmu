//! Hardware registers: `s_setreg_b32`, `s_setreg_imm32_b32`, `s_getreg_b32`, `s_denorm_mode` and `s_round_mode`.
//!
//! The float mode (`MODE` bits 0-7: rounding, then fp32 and fp16/fp64 denormals) is tracked statically, along the
//! program's control flow: each block starts in the mode every path into it leaves, and where paths that meet leave
//! different rounding it is unknown until the next write, an instruction rounding under it refused (`Ctx::round16`).
//! Denormals may be set only in the prologue (the entry block, when nothing branches back to it,
//! up to its first non-scalar instruction); after that a write must leave its denormal bits as they were. The mode the
//! prologue leaves becomes the DXIL function's `fp32-denorm-mode`. Rounding (bits 0-1 for fp32, 2-3 for fp16 and
//! fp64: to nearest even, toward +infinity, toward -infinity, toward zero) can be written anywhere: an f16 result is
//! narrowed by the rounding its instruction runs under (`f16.rs`), and fp32 has the host's, to nearest even. fp32
//! rounding of any other kind, fp32 denormals flushed on input or output alone, fp16/fp64 denormals flushed (D3D
//! preserves them), the bits past the float mode, and a mode written from a register are refused with the value; an
//! fp64 operation that rounds is refused under rounding other than to nearest even (`vector.rs`). With no write, the
//! program keeps the host's default denormals (`any`) and rounds to nearest even.
//!
//! `FLAT_SCR_LO`/`FLAT_SCR_HI` set the flat scratch base, which only scratch and private flat addressing read; those
//! instructions are refused under their own names, so the writes have nothing to do. `s_getreg_b32` reads the float
//! mode bits a write set on every path to it; every other register, and every other read, is refused.

use super::{Ctx, Refusal, Result};
use crate::dxil::Attr;
use crate::ir::Program;
use crate::isa::{Fields, Format, Inst, Op};

pub const MODE: u8 = 1;
pub const FLAT_SCR_LO: u8 = 20;
pub const FLAT_SCR_HI: u8 = 21;

const ROUND: u32 = 0xF;
const FP32_ROUND: u32 = 0x3;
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

/// How an operation rounds its result to its type, as a two-bit rounding field of `MODE` names it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Round {
    #[default]
    NearestEven,
    Up,
    Down,
    Zero,
}

impl Round {
    fn of(bits: u32) -> Round {
        match bits & 3 {
            0 => Round::NearestEven,
            1 => Round::Up,
            2 => Round::Down,
            _ => Round::Zero,
        }
    }
}

/// The `MODE` bits a write has set on every path, their values, and the bits paths that met left different (`mixed`,
/// their value 0 here).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mode {
    pub known: u32,
    pub value: u32,
    pub mixed: u32,
}

impl Mode {
    fn write(self, field: Field, value: u32) -> Mode {
        let mask = field.mask();
        Mode { known: self.known | mask, value: (self.value & !mask) | (value << field.offset & mask), mixed: self.mixed & !mask }
    }

    /// The mode where paths leaving `self` and `other` meet.
    fn join(self, other: Mode) -> Mode {
        let mixed = self.mixed | other.mixed | (self.value ^ other.value);
        Mode { known: self.known & other.known & !mixed, value: self.value & !mixed, mixed }
    }

    /// The field as this mode holds it, if a write set all of it on every path.
    pub fn read(self, field: Field) -> Option<u32> {
        let mask = field.mask();
        (field.id == MODE && self.known & mask == mask).then(|| (self.value & mask) >> field.offset)
    }

    /// Why the host can't take this mode, if it can't.
    fn unexpressible(self) -> Option<&'static str> {
        let (known, value) = (self.known, self.value);
        if known & !FLOAT_MODE != 0 {
            Some("sets MODE bits past the float mode")
        } else if value & known & FP32_ROUND != 0 {
            Some("rounds fp32 other than to nearest even")
        } else if known & FP32_DENORM != 0 && (known & FP32_DENORM != FP32_DENORM || !matches!(value & FP32_DENORM, 0 | FP32_DENORM)) {
            Some("flushes fp32 denormals on input or output alone")
        } else if known & FP16_64_DENORM & !value != 0 {
            Some("flushes fp16/fp64 denormals")
        } else {
            None
        }
    }

    /// How fp16 and fp64 results round: bits 2-3, to nearest even where no write set them; `None` where paths that met
    /// left them different.
    pub fn round16(self) -> Option<Round> {
        (self.mixed & 0xC == 0).then(|| Round::of(self.value >> 2))
    }

    /// What the host does differently by the mode apart from rounding: its denormal bits, known or not.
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

/// The program's float mode: the one its entry block leaves, whose denormals the host takes, and the one each block
/// starts in (`at`, by block; the default for a block no path reaches).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Float {
    pub mode: Mode,
    pub at: Vec<Mode>,
}

/// The float mode along the program's control flow, or the write the host can't take.
pub fn scan(program: &Program) -> Result<Float> {
    let n = program.blocks.len();
    let mut float = Float { mode: Mode::default(), at: vec![Mode::default(); n] };
    let Some(entry) = program.blocks.first() else { return Ok(float) };
    let mut start: Vec<Option<Mode>> = vec![None; n];
    start[0] = Some(Mode::default());
    let order = program.rpo();
    let mut changed = true;
    while std::mem::take(&mut changed) {
        for &b in &order {
            let b = b as usize;
            let Some(mut mode) = start[b] else { continue };
            let mut prologue = b == 0 && entry.preds.is_empty();
            for inst in &program.blocks[b].insts {
                prologue &= scalar(inst);
                let Some((field, value)) = written(inst) else { continue };
                let refuse = |why| Refusal::Hwreg { op: inst.op, field, value, why };
                match field.id {
                    FLAT_SCR_LO | FLAT_SCR_HI => {}
                    MODE => {
                        let v = value.ok_or(refuse("writes the float mode from a register"))?;
                        let next = mode.write(field, v);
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
            if b == 0 {
                float.mode = mode;
            }
            for s in program.blocks[b].term.successors() {
                let s = s as usize;
                let joined = start[s].map_or(mode, |old| old.join(mode));
                if start[s] != Some(joined) {
                    start[s] = Some(joined);
                    changed = true;
                }
            }
        }
    }
    for (at, start) in float.at.iter_mut().zip(start) {
        *at = start.unwrap_or_default();
    }
    Ok(float)
}

/// Lowers a hardware register access. [`scan`] has taken every write already; `cx.mode` starts each block as `scan`
/// found it and follows the block's writes for the reads and for rounding.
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

impl Ctx<'_, '_> {
    /// How the current instruction rounds an fp16 or fp64 result, or its refusal where paths that met left that
    /// rounding different.
    pub(super) fn round16(&self) -> Result<Round> {
        self.mode.round16().ok_or(Refusal::Form(self.op, "fp16 rounding that differs by the path to it"))
    }
}
