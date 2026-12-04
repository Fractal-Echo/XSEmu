//! Pixel programs. One console wave runs on one host wave: a 32-lane program in [`Layout::Wave32`], a 64-lane one in
//! [`Layout::Lower`], the host wave holding its lower half and its upper half empty, as the console may start a wave
//! with any of its pixels. Helper pixels are ordinary lanes on the console once `s_wqm` turns them on, and the scalar
//! state here is made of ballots, so wave operations count helper lanes (`waveops-include-helper-lanes`, shader model
//! 6.7); EXEC starts as the lanes that aren't helpers.
//!
//! What the hardware hands the program: its user SGPRs, and the system values `SPI_PS_INPUT_ADDR` names, in VGPRs from
//! v0 in the register's bit order. A barycentric pair `(i, j)` is `SV_Barycentrics.yz`: the weights of vertices 1 and
//! 2, as `v_interp` takes them. `POS_W_FLOAT` is `SV_Position.w`, the pixel's clip-space W on both, `FRONT_FACE` is 1.0
//! for a front face and -1.0 for a back one (`SV_IsFrontFace`), and the line stipple coordinate is 0, as the host draws
//! no stippled lines. `ANCILLARY` holds the sample index in bits 8-11 (`SV_SampleIndex`, where the program runs per
//! sample; 0 at pixel frequency) and 0 for the layer and the shading rate: a single-layer, full-rate draw.
//! `PERSP_PULL_MODEL` is refused by name.
//!
//! What it exports: `exp mrt0`..`mrt7` and `exp mrtz` write per-lane export slots under EXEC, stored once at the end
//! as `SV_Target<n>` and `SV_Depth`; the lanes outside EXEC at an export with the valid-mask bit are discarded.
//! Colour exports are read in their unconverted 32-bit form (`ExportFormat::Abgr32`); the render target converts. Code
//! the console's driver already finalized for its targets' formats may export a target compressed (`compr`): two
//! 16-bit components to a VGPR, red and green in the first, blue and alpha in the second, low half first, which are
//! read in the target's 16-bit export format (`StageIo::Ps::exports`): FP16 as halves, UNORM16 and SNORM16 as
//! normalized, UINT16 and SINT16 as integers.

use super::{Ctx, EXEC, Layout, Refusal, Result, Slot};
use crate::container::native::{ExportFormat, PsInput};
use crate::dxil::entry::{Element, UNALLOCATED, component, interp, semantic};
use crate::dxil::{Attr, BinOp, CastOp, Pred, Value};
use crate::ir::Program;
use crate::isa::{Exp, Fields, Op, Operand, Valu};

/// Export slots: `EXPORTS + 4 * target + component`, targets 0-7 the colour targets and [`MRTZ`] depth.
pub(super) const EXPORTS: Slot = 1024;
/// Whether this lane's pixel is kept: an `i1` slot, like SCC.
pub(super) const VALID: Slot = EXPORTS + 4 * 9;
const MRTZ: u8 = 8;
const NULL: u8 = 9;

/// `SPI_PS_INPUT_ADDR`'s inputs in bit order, with the VGPRs each takes.
const INPUTS: [(&str, u8); 16] = [
    ("PERSP_SAMPLE", 2),
    ("PERSP_CENTER", 2),
    ("PERSP_CENTROID", 2),
    ("PERSP_PULL_MODEL", 3),
    ("LINEAR_SAMPLE", 2),
    ("LINEAR_CENTER", 2),
    ("LINEAR_CENTROID", 2),
    ("LINE_STIPPLE", 1),
    ("POS_X_FLOAT", 1),
    ("POS_Y_FLOAT", 1),
    ("POS_Z_FLOAT", 1),
    ("POS_W_FLOAT", 1),
    ("FRONT_FACE", 1),
    ("ANCILLARY", 1),
    ("SAMPLE_COVERAGE", 1),
    ("POS_FIXED_PT", 1),
];

/// A pixel program's signatures and what its prologue and epilogue need, worked out before it's translated.
#[derive(Clone, Debug, Default)]
pub(super) struct Pixel {
    pub inputs: Vec<Element>,
    pub outputs: Vec<Element>,
    /// The components each export target is written in, targets 0-7 and depth.
    written: [u8; 9],
    /// Each colour target's export format.
    exports: [ExportFormat; 8],
    /// For each enabled `SPI_PS_INPUT_ADDR` input, its first VGPR.
    vgprs: Vec<(usize, u8)>,
    /// The input signature's elements: `SV_Position`, and the perspective and linear barycentrics.
    position: Option<u32>,
    barycentrics: [Option<u32>; 2],
    /// The input signature's `SV_IsFrontFace`, where `FRONT_FACE` is read, and its `SV_SampleIndex`, where `ANCILLARY` is
    /// read by a program that runs per sample.
    front_face: Option<u32>,
    sample_index: Option<u32>,
    /// The input signature's element for each attribute `v_interp` reads, by attribute.
    attributes: Vec<(u8, u32, bool)>,
}

impl Pixel {
    /// With `dumping`, the test dump's pixel position is read too.
    pub fn new(program: &Program, inputs: &[PsInput], input_addr: u32, exports: &[ExportFormat; 8], dumping: bool) -> Result<Pixel> {
        let mut p = Pixel { exports: *exports, ..Pixel::default() };
        let mut read: Vec<(u8, u8)> = Vec::new();
        for inst in program.blocks.iter().flat_map(|b| &b.insts) {
            let interpolated = match &inst.fields {
                Fields::Vintrp { attr, chan, .. } => Some((*attr, *chan)),
                Fields::Valu(v) if is_interp16(inst.op) => v.src[0].map(|o| attribute16(o.code()).0),
                _ => None,
            };
            if let Some((attr, chan)) = interpolated {
                match read.iter_mut().find(|(a, _)| *a == attr) {
                    Some((_, mask)) => *mask |= 1 << chan,
                    None => read.push((attr, 1 << chan)),
                }
                continue;
            }
            let Fields::Exp(e) = &inst.fields else { continue };
            if e.compr && e.target != NULL && !exports.get(usize::from(e.target)).is_some_and(|&f| is_16(f)) {
                return Err(Refusal::Form(Op::Exp, "a 16-bit export to a target without a 16-bit export format"));
            }
            match e.target {
                0..=7 => p.written[usize::from(e.target)] |= e.enable,
                MRTZ if e.enable & !1 != 0 => return Err(Refusal::Form(Op::Exp, "a stencil, mask or alpha export")),
                MRTZ => p.written[usize::from(MRTZ)] |= e.enable,
                NULL => {}
                _ => return Err(Refusal::Form(Op::Exp, "a target a pixel program doesn't export")),
            }
        }
        let mut next = 0u8;
        let mut bary = [None::<u8>; 2];
        for (bit, &(name, count)) in INPUTS.iter().enumerate() {
            if input_addr & (1 << bit) == 0 {
                continue;
            }
            match bit {
                0..=2 | 4..=6 => {
                    let set = usize::from(bit >= 4);
                    let mode = match bit % 4 {
                        0 => [interp::LINEAR_SAMPLE, interp::LINEAR_NOPERSPECTIVE_SAMPLE][set],
                        1 => [interp::LINEAR, interp::LINEAR_NOPERSPECTIVE][set],
                        _ => [interp::LINEAR_CENTROID, interp::LINEAR_NOPERSPECTIVE_CENTROID][set],
                    };
                    if bary[set].replace(mode).is_some() {
                        return Err(Refusal::Form(Op::SNop, "two perspective or two linear barycentric sets"));
                    }
                }
                7..=15 => {}
                _ => return Err(Refusal::Form(Op::SNop, name)),
            }
            p.vgprs.push((bit, next));
            next += count;
        }
        let uses_position = dumping || p.vgprs.iter().any(|&(bit, _)| matches!(bit, 8..=11 | 15));
        if uses_position {
            p.position = Some(p.inputs.len() as u32);
            p.inputs.push(element("SV_Position", semantic::POSITION, component::F32, interp::LINEAR_NOPERSPECTIVE, 0, 4));
        }
        read.sort();
        for (attr, mask) in read {
            let input = inputs
                .iter()
                .find(|i| i.attr == attr)
                .ok_or(Refusal::Form(Op::VInterpP1F32, "an attribute the stage data doesn't name"))?;
            if input.pack2 && input.row2 != input.row {
                return Err(Refusal::Form(Op::VInterpP1F32, "a 16-bit attribute whose halves are in two registers"));
            }
            p.attributes.push((attr, p.inputs.len() as u32, input.flat));
            let mut e = element("ATTR", semantic::ARBITRARY, component::F32, interp::CONSTANT, u32::from(input.row) + 1, 4);
            e.indices = vec![input.row.into()];
            e.usage = mask;
            p.inputs.push(e);
        }
        let per_sample = bary.iter().flatten().any(|&m| matches!(m, interp::LINEAR_SAMPLE | interp::LINEAR_NOPERSPECTIVE_SAMPLE));
        let enabled = |bit: usize| p.vgprs.iter().any(|&(b, _)| b == bit);
        let system = [
            (enabled(12), "SV_IsFrontFace", semantic::IS_FRONT_FACE),
            (enabled(13) && per_sample, "SV_SampleIndex", semantic::SAMPLE_INDEX),
        ];
        for (wanted, name, kind) in system {
            if !wanted {
                continue;
            }
            let row = match kind {
                semantic::SAMPLE_INDEX => UNALLOCATED,
                _ => p.inputs.iter().filter(|e| e.start_row != UNALLOCATED).map(|e| e.start_row + 1).max().unwrap_or(0),
            };
            if row != UNALLOCATED && row >= 32 {
                return Err(Refusal::Form(Op::SNop, "a system value past the 32 input rows the attributes leave"));
            }
            let id = Some(p.inputs.len() as u32);
            match kind {
                semantic::IS_FRONT_FACE => p.front_face = id,
                _ => p.sample_index = id,
            }
            p.inputs.push(element(name, kind, component::U32, interp::CONSTANT, row, 1));
        }
        for (set, mode) in bary.iter().enumerate() {
            if let Some(mode) = *mode {
                p.barycentrics[set] = Some(p.inputs.len() as u32);
                let mut e = element("SV_Barycentrics", semantic::BARYCENTRICS, component::F32, mode, UNALLOCATED, 3);
                e.indices = vec![set as u32];
                e.usage = 0b110;
                p.inputs.push(e);
            }
        }
        for target in 0..8u8 {
            let w = p.written[usize::from(target)];
            if w != 0 {
                let cols = 8 - w.leading_zeros() as u8;
                let kind = match exports[usize::from(target)] {
                    ExportFormat::Uint16 => component::U32,
                    ExportFormat::Sint16 => component::I32,
                    _ => component::F32,
                };
                let mut e = element("SV_Target", semantic::TARGET, kind, interp::UNDEFINED, target.into(), cols);
                e.indices = vec![target.into()];
                e.usage = (1 << cols) - 1;
                p.outputs.push(e);
            }
        }
        if p.written[usize::from(MRTZ)] != 0 {
            let mut e = element("SV_Depth", semantic::DEPTH, component::F32, interp::UNDEFINED, UNALLOCATED, 1);
            e.usage = 1;
            p.outputs.push(e);
        }
        Ok(p)
    }

    /// Whether the program runs per sample: it reads barycentrics at the sample.
    pub fn sample_frequency(&self) -> bool {
        self.inputs.iter().any(|e| matches!(e.interp, interp::LINEAR_SAMPLE | interp::LINEAR_NOPERSPECTIVE_SAMPLE))
    }

    pub fn depth_output(&self) -> bool {
        self.written[usize::from(MRTZ)] != 0
    }

    /// Every input scalar may reach every output scalar: the view-ID state's dependencies, over-approximated.
    pub fn dependencies(&self) -> Vec<u128> {
        let scalars = |sig: &[Element]| {
            sig.iter().filter(|e| e.start_row != UNALLOCATED).map(|e| (e.end_row() - 1) * 4 + u32::from(e.start_col + e.cols)).max()
        };
        let outputs = scalars(&self.outputs).unwrap_or(0);
        let all = if outputs >= 128 { u128::MAX } else { (1u128 << outputs) - 1 };
        vec![all; scalars(&self.inputs).unwrap_or(0) as usize]
    }
}

fn element(name: &str, semantic: u8, component: u8, interp: u8, start_row: u32, cols: u8) -> Element {
    Element {
        name: name.into(),
        indices: vec![0],
        semantic,
        component,
        interp,
        start_row,
        start_col: 0,
        cols,
        usage: (1 << cols) - 1,
        stream: 0,
    }
}

impl Ctx<'_, '_> {
    /// EXEC, the system-value VGPRs, and the export slots' starting values.
    pub(super) fn pixel_prologue(&mut self, p: &Pixel) {
        self.lane = self.op_call("dx.op.waveGetLaneIndex", 111, self.t.i32, &[], super::RO, &[]);
        let one = self.i32(1);
        self.lane_bit = self.b.bin(BinOp::Shl, one, self.lane);
        let helper = self.op_call("dx.op.isHelperLane.i1", 221, self.t.i1, &[], super::RO, &[]);
        let yes = self.b.module.i1(true);
        let live = self.b.bin(BinOp::Xor, helper, yes);
        let exec = self.ballot(live);
        self.set_mask(EXEC, exec);
        if self.layout == Layout::Wave32 {
            let zero = self.i32(0);
            self.set(EXEC + 1, zero);
        }
        self.set(VALID, yes);
        let load = |cx: &mut Self, id: u32, col: u8| cx.load_input(id, col);
        for &(bit, vgpr) in &p.vgprs {
            let slot = super::VGPR + Slot::from(vgpr);
            match bit {
                0..=2 | 4..=6 => {
                    let id = p.barycentrics[usize::from(bit >= 4)].unwrap_or_default();
                    for k in 0..2 {
                        let w = load(self, id, k + 1);
                        let w = self.bitcast(w, self.t.i32);
                        self.set(slot + Slot::from(k), w);
                    }
                }
                8..=10 => {
                    let v = load(self, p.position.unwrap_or_default(), (bit - 8) as u8);
                    let v = self.bitcast(v, self.t.i32);
                    self.set(slot, v);
                }
                7 => {
                    let zero = self.i32(0);
                    self.set(slot, zero);
                }
                13 => {
                    let v = match p.sample_index {
                        Some(id) => {
                            let index = self.load_input_i32(id);
                            let eight = self.i32(8);
                            self.b.bin(BinOp::Shl, index, eight)
                        }
                        None => self.i32(0),
                    };
                    self.set(slot, v);
                }
                11 => {
                    let w = load(self, p.position.unwrap_or_default(), 3);
                    let w = self.bitcast(w, self.t.i32);
                    self.set(slot, w);
                }
                12 => {
                    let face = self.load_input_i32(p.front_face.unwrap_or_default());
                    let zero = self.i32(0);
                    let front = self.b.cmp(Pred::INe, face, zero);
                    let (plus, minus) = (self.i32(1.0f32.to_bits().into()), self.i32((-1.0f32).to_bits().into()));
                    let v = self.b.select(front, plus, minus);
                    self.set(slot, v);
                }
                14 => {
                    let v = self.op_call("dx.op.coverage.i32", 91, self.t.i32, &[], super::RN, &[]);
                    self.set(slot, v);
                }
                _ => {
                    let id = p.position.unwrap_or_default();
                    let (x, y) = (load(self, id, 0), load(self, id, 1));
                    let x = self.b.cast(CastOp::FPToUI, x, self.t.i32);
                    let y = self.b.cast(CastOp::FPToUI, y, self.t.i32);
                    let sixteen = self.i32(16);
                    let y = self.b.bin(BinOp::Shl, y, sixteen);
                    let v = self.b.bin(BinOp::Or, x, y);
                    self.set(slot, v);
                }
            }
        }
    }

    fn load_input_i32(&mut self, id: u32) -> crate::dxil::Value {
        let undef = self.b.module.undef(self.t.i32);
        let args = [self.i32(4), self.i32(id.into()), self.i32(0), self.b.module.i8(0), undef];
        let params = [self.t.i32, self.t.i32, self.t.i32, self.t.i8, self.t.i32];
        let f = self.b.module.declare("dx.op.loadInput.i32", self.t.i32, &params, super::RN);
        self.b.call(f, args.to_vec())
    }

    fn load_input(&mut self, id: u32, col: u8) -> crate::dxil::Value {
        let undef = self.b.module.undef(self.t.i32);
        let args = [self.i32(4), self.i32(id.into()), self.i32(0), self.b.module.i8(col.into()), undef];
        let params = [self.t.i32, self.t.i32, self.t.i32, self.t.i8, self.t.i32];
        let f = self.b.module.declare("dx.op.loadInput.f32", self.t.f32, &params, super::RN);
        self.b.call(f, args.to_vec())
    }

    /// The test dump's thread for this pixel (`y * PIXEL_DUMP_WIDTH + x`), and whether it's a pixel and not a helper.
    pub(super) fn dumped_pixel(&mut self, p: &Pixel) -> (crate::dxil::Value, crate::dxil::Value) {
        let id = p.position.unwrap_or_default();
        let (x, y) = (self.load_input(id, 0), self.load_input(id, 1));
        let x = self.b.cast(CastOp::FPToUI, x, self.t.i32);
        let y = self.b.cast(CastOp::FPToUI, y, self.t.i32);
        let width = self.i32(super::PIXEL_DUMP_WIDTH.into());
        let row = self.b.bin(BinOp::Mul, y, width);
        let thread = self.b.bin(BinOp::Add, row, x);
        let helper = self.op_call("dx.op.isHelperLane.i1", 221, self.t.i1, &[], super::RO, &[]);
        let yes = self.b.module.i1(true);
        (thread, self.b.bin(BinOp::Xor, helper, yes))
    }

    /// `v_interp_p1_f32` (`P0 + i * P10`), `v_interp_p2_f32` (`D + j * P20`) and `v_interp_mov_f32` (`P10`, `P20` or
    /// `P0`), from the attribute's value at each of the triangle's vertices: `P10 = V1 - V0`, `P20 = V2 - V0`. A flat
    /// input (`SPI_PS_INPUT_CNTL.FLAT_SHADE`) is the provoking vertex's at all three, `V0`, so `P10` and `P20` are 0.
    pub(super) fn interp(&mut self, op: Op, vsrc: u8, chan: u8, attr: u8, vdst: u8) -> Result<()> {
        let p = self.pixel.as_ref().ok_or(Refusal::Op(op))?;
        let (id, flat) = p.attributes.iter().find(|(a, ..)| *a == attr).map(|&(_, id, flat)| (id, flat)).ok_or(Refusal::Op(op))?;
        let vertex = |cx: &mut Self, k: i64| {
            let args = [cx.i32(137), cx.i32(id.into()), cx.i32(0), cx.b.module.i8(chan.into()), cx.b.module.i8(k)];
            let params = [cx.t.i32, cx.t.i32, cx.t.i32, cx.t.i8, cx.t.i8];
            let f = cx.b.module.declare("dx.op.attributeAtVertex.f32", cx.t.f32, &params, super::RN);
            cx.b.call(f, args.to_vec())
        };
        let p0 = vertex(self, 0);
        let delta = |cx: &mut Self, v: Value| if flat { cx.b.module.f32(0.0) } else { cx.b.bin(BinOp::Sub, v, p0) };
        let r = match (op, vsrc) {
            (Op::VInterpMovF32, 2) => p0,
            (Op::VInterpMovF32, 0 | 1) => {
                let v = vertex(self, 1 + i64::from(vsrc));
                delta(self, v)
            }
            (Op::VInterpP1F32 | Op::VInterpP2F32, _) => {
                let p1 = op == Op::VInterpP1F32;
                let v = vertex(self, if p1 { 1 } else { 2 });
                let d = delta(self, v);
                let s = self.get(self.vgpr(vsrc));
                let s = self.bitcast(s, self.t.f32);
                let base = if p1 {
                    p0
                } else {
                    let old = self.get(self.vgpr(vdst));
                    self.bitcast(old, self.t.f32)
                };
                self.op_call("dx.op.tertiary.f32", 46, self.t.f32, &[self.t.f32; 3], super::RN, &[d, s, base])
            }
            _ => return Err(Refusal::Form(op, "a reserved parameter")),
        };
        let r = self.bitcast(r, self.t.i32);
        self.vdst(vdst, r);
        Ok(())
    }

    /// `v_interp_p1ll_f16` and `v_interp_p2_f16` (VOP3, `_hi` with `opsel` bit 3): the 16-bit half of channel `chan` of
    /// attribute `attr` that `high` picks ([`attribute16`], from src0's field), interpolated as the 32-bit pair is but
    /// from halves widened to fp32: `p1ll` gives fp32 P0 + P10 * i, `p2` its fp32 src2 + P20 * j narrowed to the half of
    /// the destination `opsel` bit 3 names, the other kept. A flat attribute's deltas are 0. `v_interp_p1lv_f16` (P0
    /// from a VGPR) and source modifiers are refused by name.
    pub(super) fn interp16(&mut self, op: Op, v: &Valu) -> Result<()> {
        let p = self.pixel.as_ref().ok_or(Refusal::Op(op))?;
        let ((attr, chan), high) = attribute16(v.src[0].ok_or(Refusal::Op(op))?.code());
        let (id, flat) = p.attributes.iter().find(|(a, ..)| *a == attr).map(|&(_, id, flat)| (id, flat)).ok_or(Refusal::Op(op))?;
        let p2 = op == Op::VInterpP2F16;
        if v.abs != 0 || v.neg != 0 || v.clamp || v.omod != 0 || v.opsel & !if p2 { 8 } else { 0 } != 0 {
            return Err(Refusal::Form(op, "modifiers on a 16-bit interpolation"));
        }
        let vgpr = |cx: &mut Self, i: usize| match v.src[i] {
            Some(Operand::Vgpr(r)) => {
                let x = cx.get(cx.vgpr(r));
                Ok(cx.bitcast(x, cx.t.f32))
            }
            _ => Err(Refusal::Form(op, "a 16-bit interpolation's coordinate or partial result not in a VGPR")),
        };
        let half = |cx: &mut Self, k: i64| {
            let args = [cx.i32(137), cx.i32(id.into()), cx.i32(0), cx.b.module.i8(chan.into()), cx.b.module.i8(k)];
            let params = [cx.t.i32, cx.t.i32, cx.t.i32, cx.t.i8, cx.t.i8];
            let f = cx.b.module.declare("dx.op.attributeAtVertex.f32", cx.t.f32, &params, super::RN);
            let dword = cx.b.call(f, args.to_vec());
            let mut bits = cx.bitcast(dword, cx.t.i32);
            if high {
                let k = cx.i32(16);
                bits = cx.b.bin(BinOp::LShr, bits, k);
            }
            let m = cx.i32(0xFFFF);
            let h = cx.b.bin(BinOp::And, bits, m);
            super::f16::widen(cx, h)
        };
        let p0 = half(self, 0);
        let other = half(self, if p2 { 2 } else { 1 });
        let delta = if flat { self.b.module.f32(0.0) } else { self.b.bin(BinOp::Sub, other, p0) };
        let s = vgpr(self, 1)?;
        let base = if p2 { vgpr(self, 2)? } else { p0 };
        let r = self.op_call("dx.op.tertiary.f32", 46, self.t.f32, &[self.t.f32; 3], super::RN, &[delta, s, base]);
        if p2 {
            let round = self.mode.round16();
            let r = super::f16::zero_sign(self, r, [delta, s, base], round);
            let h = super::f16::narrow(self, r, round);
            super::half::out16(self, v, h);
        } else {
            let r = self.bitcast(r, self.t.i32);
            self.vdst(v.vdst, r);
        }
        Ok(())
    }

    /// `exp`: the enabled components into this lane's export slots, and a valid-mask export's kept pixels.
    pub(super) fn export(&mut self, e: &Exp) -> Result<()> {
        if !matches!(self.layout, Layout::Wave32 | Layout::Lower) {
            return Err(Refusal::Op(Op::Exp));
        }
        let active = self.active();
        if e.target != NULL {
            for c in 0..4u8 {
                if e.enable & (1 << c) == 0 {
                    continue;
                }
                let slot = EXPORTS + 4 * Slot::from(e.target) + Slot::from(c);
                let v = if e.compr {
                    let format = self.pixel.as_ref().map_or(ExportFormat::Abgr32, |p| p.exports[usize::from(e.target)]);
                    let pair = self.get(self.vgpr(e.src[usize::from(c / 2)]));
                    let shift = self.i32(16 * i64::from(c % 2));
                    let half = self.b.bin(BinOp::LShr, pair, shift);
                    unpack_16(self, half, format)
                } else {
                    self.get(self.vgpr(e.src[usize::from(c)]))
                };
                let old = self.get(slot);
                let v = self.b.select(active, v, old);
                self.set(slot, v);
            }
        }
        if e.valid_mask {
            self.set(VALID, active);
        }
        Ok(())
    }

    /// The program's end: the pixels outside the valid mask discarded, the exports stored.
    pub(super) fn pixel_epilogue(&mut self, p: &Pixel) {
        let valid = self.get(VALID);
        let yes = self.b.module.i1(true);
        let kill = self.b.bin(BinOp::Xor, valid, yes);
        let discard = self.b.module.declare("dx.op.discard", self.t.void, &[self.t.i32, self.t.i1], super::NU);
        let code = self.i32(82);
        self.b.call(discard, vec![code, kill]);
        if p.outputs.is_empty() {
            return;
        }
        for (id, e) in p.outputs.iter().enumerate() {
            let target = if e.semantic == semantic::DEPTH { MRTZ } else { e.indices[0] as u8 };
            let integer = matches!(e.component, component::U32 | component::I32);
            let (name, ty) = if integer { ("dx.op.storeOutput.i32", self.t.i32) } else { ("dx.op.storeOutput.f32", self.t.f32) };
            let params = [self.t.i32, self.t.i32, self.t.i32, self.t.i8, ty];
            let store = self.b.module.declare(name, self.t.void, &params, super::NU);
            for c in 0..e.cols {
                let v = self.get(EXPORTS + 4 * Slot::from(target) + Slot::from(c));
                let v = if integer { v } else { self.bitcast(v, self.t.f32) };
                let args = vec![self.i32(5), self.i32(id as i64), self.i32(0), self.b.module.i8(c.into()), v];
                self.b.call(store, args);
            }
        }
    }
}

fn is_16(f: ExportFormat) -> bool {
    matches!(f, ExportFormat::Fp16 | ExportFormat::Unorm16 | ExportFormat::Snorm16 | ExportFormat::Uint16 | ExportFormat::Sint16)
}

/// A compressed export's component, the low 16 bits of `half`, in `format` as i32 bits: f32 bits for FP16 and the
/// normalized formats, the integer for UINT16 and SINT16.
fn unpack_16(cx: &mut Ctx<'_, '_>, half: Value, format: ExportFormat) -> Value {
    let mask = cx.i32(0xFFFF);
    let u = cx.b.bin(BinOp::And, half, mask);
    let k16 = cx.i32(16);
    let up = cx.b.bin(BinOp::Shl, half, k16);
    let s = cx.b.bin(BinOp::AShr, up, k16);
    match format {
        ExportFormat::Fp16 => {
            let f = cx.op_call("dx.op.legacyF16ToF32", 131, cx.t.f32, &[cx.t.i32], super::RN, &[u]);
            cx.bitcast(f, cx.t.i32)
        }
        ExportFormat::Unorm16 => super::formats::ratio(cx, u, mask),
        ExportFormat::Snorm16 => {
            let (zero, max) = (cx.i32(0), cx.i32(0x7FFF));
            let negative = cx.b.cmp(Pred::ISlt, s, zero);
            let minus = cx.b.bin(BinOp::Sub, zero, s);
            let magnitude = cx.b.select(negative, minus, s);
            let over = cx.b.cmp(Pred::IUgt, magnitude, max);
            let magnitude = cx.b.select(over, max, magnitude);
            let r = super::formats::ratio(cx, magnitude, max);
            let sign = cx.i32(i64::from(i32::MIN));
            let signed = cx.b.bin(BinOp::Or, r, sign);
            cx.b.select(negative, signed, r)
        }
        ExportFormat::Sint16 => s,
        _ => u,
    }
}

/// The attributes a pixel shader's `main` carries.
pub(super) const MAIN: &[Attr] = &[Attr::WaveOpsIncludeHelperLanes];

/// The 16-bit interpolations [`Ctx::interp16`] lowers.
pub(super) fn is_interp16(op: Op) -> bool {
    matches!(op, Op::VInterpP1llF16 | Op::VInterpP1lvF16 | Op::VInterpP2F16)
}

/// A VOP3 interpolation's src0 field: the attribute and channel it reads (bits 0-5 and 6-7), and whether it reads
/// their high halves (bit 8).
fn attribute16(field: u16) -> ((u8, u8), bool) {
    (((field & 0x3F) as u8, ((field >> 6) & 3) as u8), field & 0x100 != 0)
}
