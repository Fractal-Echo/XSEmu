//! Vertex programs (the hardware VS stage). One console vertex runs on one host lane, a 64-lane program in
//! [`Layout::Lower`] as a pixel program does (the host wave holding its lower half), a 32-lane one in [`Layout::Wave32`];
//! EXEC starts as the host wave's lanes.
//!
//! What the hardware hands the program: its user SGPRs, and in VGPRs v0 the vertex's index (`SV_VertexID` plus the
//! draw's first vertex from `b1`, which the console adds and D3D doesn't), v3 its instance (`SV_InstanceID`, without the
//! start instance), and 0 in v1 and v2 (the VS primitive id and an unused VGPR, which the host doesn't hand a vertex
//! shader). Vertex inputs are loaded as the console's fetch subroutine would load them ([`super::fetch`]).
//!
//! What it exports: `exp pos0` as `SV_Position`, and `exp param<n>` as the pixel program's input it links to:
//! `ATTR<row>` at row `row + 1`, as the pixel translation reads input row `row`, always four columns as the pixel
//! translation declares its inputs (a column the program doesn't export is 0). The exports go to per-lane export
//! slots under EXEC and are stored once at the end. A parameter no pixel input links to isn't stored.
//!
//! The other position exports are what the pipeline's `PA_CL_VS_OUT_CNTL` makes them, in order after `pos0`: the misc
//! vector (`VS_OUT_MISC_VEC_ENA`), then the clip and cull distances 0-3 (`VS_OUT_CCDIST0_VEC_ENA`) and 4-7
//! (`VS_OUT_CCDIST1_VEC_ENA`). Distance `i` is a clip distance where `CLIP_DIST_ENA_i` is set, else a cull distance
//! where `CULL_DIST_ENA_i` is (the console's compiler sets both for a clip distance, which culls too); they're stored as
//! `SV_ClipDistance` and `SV_CullDistance` packed into the two rows D3D allows after the parameters', the clip
//! distances first, each kind in its order (past output register 31, refused by name). Of the misc vector, the point
//! size, edge flag and line width have nothing to go to in D3D and are left out; a render target or viewport index or a
//! kill flag is refused by name, as is a position export past pos0 where the pipeline's register isn't known (a
//! container's vertex program, for now), and 16-bit exports. A position export the register doesn't enable is dropped,
//! as the hardware drops it. `PA_CL_CLIP_CNTL` isn't consulted: a clip distance clips even where its CLIP_DISABLE or
//! UCP_ENA bits would turn clipping off.

use super::fetch::Attribute;
use super::pixel::EXPORTS;
use super::{Ctx, EXEC, Layout, Refusal, Result, Slot};
use crate::container::Signature;
use crate::container::native::{PsInput, VsInput, VsOutput};
use crate::dxil::BinOp;
use crate::dxil::entry::{Element, component, interp, semantic};
use crate::ir::Program;
use crate::isa::{Fields, Op};

/// `exp pos0`, and the first parameter target, `exp param0`.
const POS0: u8 = 12;
const PARAM0: u8 = 32;

/// A vertex program's signatures and what its prologue and epilogue need, worked out before it's translated.
#[derive(Clone, Debug, Default)]
pub(super) struct Vertex {
    pub inputs: Vec<Element>,
    pub outputs: Vec<Element>,
    /// What the fetch loads for each vertex input ([`super::fetch`]).
    pub fetched: Vec<(VsInput, Attribute)>,
    /// The export each output element's column is stored from, or none for 0.
    sources: Vec<[Source; 4]>,
}

/// The export (target and component) an output's column is stored from, or none for 0.
pub(super) type Source = Option<(u8, u8)>;

/// `PA_CL_VS_OUT_CNTL`'s fields.
mod cntl {
    pub const USE_VTX_RENDER_TARGET_INDX: u32 = 1 << 18;
    pub const USE_VTX_VIEWPORT_INDX: u32 = 1 << 19;
    pub const USE_VTX_KILL_FLAG: u32 = 1 << 20;
    pub const VS_OUT_MISC_VEC_ENA: u32 = 1 << 21;
    pub const VS_OUT_CCDIST0_VEC_ENA: u32 = 1 << 22;
    pub const VS_OUT_CCDIST1_VEC_ENA: u32 = 1 << 23;
}

/// `target`'s component `c` where the program writes it.
fn source(written: &[u8; 64], target: u8, c: u8) -> Source {
    (written[usize::from(target)] & (1 << c) != 0).then_some((target, c))
}

impl Vertex {
    /// `params` pairs each parameter a pixel program reads with the input row it reads it at ([`super::link`]);
    /// `attributes` has what the fetch loads for each of `inputs`; `clip_cntl` is the pipeline's `PA_CL_VS_OUT_CNTL`.
    pub fn new(
        program: &Program,
        inputs: &[VsInput],
        params: &[(u8, u8)],
        attributes: &[Attribute],
        clip_cntl: Option<u32>,
    ) -> Result<Vertex> {
        if !inputs.is_empty() && attributes.len() != inputs.len() {
            return Err(Refusal::Form(Op::SSwappcB64, "vertex inputs with no input layout to fetch them from"));
        }
        super::fetch::check_call(program, inputs)?;
        let mut written = [0u8; 64];
        for inst in program.blocks.iter().flat_map(|b| &b.insts) {
            let Fields::Exp(e) = &inst.fields else { continue };
            if e.compr {
                return Err(Refusal::Form(Op::Exp, "16-bit exports"));
            }
            match e.target {
                POS0 => {}
                13..=15 if clip_cntl.is_none() => {
                    return Err(Refusal::Form(Op::Exp, "a position export past pos0 with no PA_CL_VS_OUT_CNTL"));
                }
                13..=15 => {}
                PARAM0..=63 => {}
                _ => return Err(Refusal::Form(Op::Exp, "a target a vertex program doesn't export")),
            }
            written[usize::from(e.target)] |= e.enable;
        }
        let mut v = Vertex { fetched: inputs.iter().copied().zip(attributes.iter().copied()).collect(), ..Vertex::default() };
        v.inputs.push(element("SV_VertexID", semantic::VERTEX_ID, component::U32, 0, 1));
        v.inputs.push(element("SV_InstanceID", semantic::INSTANCE_ID, component::U32, 1, 1));
        (v.outputs, v.sources) = outputs(&written, params, clip_cntl.unwrap_or(0))?;
        Ok(v)
    }

    /// Whether it writes `SV_Position`.
    pub fn position(&self) -> bool {
        self.outputs.first().is_some_and(|e| e.semantic == semantic::POSITION)
    }

    /// Every input scalar may reach every output scalar: the view-ID state's dependencies, over-approximated.
    pub fn dependencies(&self) -> Vec<u128> {
        let scalars = |sig: &[Element]| sig.iter().map(|e| (e.end_row() - 1) * 4 + u32::from(e.start_col + e.cols)).max().unwrap_or(0);
        let outputs = scalars(&self.outputs);
        let all = if outputs >= 128 { u128::MAX } else { (1u128 << outputs) - 1 };
        vec![all; scalars(&self.inputs) as usize]
    }
}

/// The outputs the exports `written` (each target's components) make, with the export each column is stored from:
/// `exp pos0` as `SV_Position`, each parameter `params` links to a pixel input row as `ATTR<row>` at row `row + 1`,
/// and the clip and cull distances `cntl` (`PA_CL_VS_OUT_CNTL`) places in the position exports past pos0.
pub(super) fn outputs(written: &[u8; 64], params: &[(u8, u8)], cntl: u32) -> Result<(Vec<Element>, Vec<[Source; 4]>)> {
    let (mut outputs, mut sources) = (Vec::new(), Vec::new());
    if written[usize::from(POS0)] != 0 {
        outputs.push(element("SV_Position", semantic::POSITION, component::F32, 0, 4));
        sources.push(std::array::from_fn(|c| source(&written, POS0, c as u8)));
    }
    let mut rows: Vec<(u8, u8)> = Vec::new();
    for target in PARAM0..64 {
        let w = written[usize::from(target)];
        let Some(&(_, row)) = params.iter().find(|&&(p, _)| p == target - PARAM0) else { continue };
        if w == 0 {
            continue;
        }
        if rows.iter().any(|&(r, _)| r == row) {
            return Err(Refusal::Form(Op::Exp, "two parameters linked to one pixel input"));
        }
        rows.push((row, target));
    }
    rows.sort();
    let mut next_row = 1;
    for (row, target) in rows {
        let mut e = element("ATTR", semantic::ARBITRARY, component::F32, u32::from(row) + 1, 4);
        e.indices = vec![row.into()];
        outputs.push(e);
        sources.push(std::array::from_fn(|c| source(&written, target, c as u8)));
        next_row = u32::from(row) + 2;
    }
    if cntl & (cntl::USE_VTX_RENDER_TARGET_INDX | cntl::USE_VTX_VIEWPORT_INDX) != 0 {
        return Err(Refusal::Form(Op::Exp, "a render target or viewport index from the vertex program"));
    }
    if cntl & cntl::USE_VTX_KILL_FLAG != 0 {
        return Err(Refusal::Form(Op::Exp, "a kill flag from the vertex program"));
    }
    let mut distances: Vec<(bool, Source)> = Vec::new();
    let mut cull: Vec<(bool, Source)> = Vec::new();
    let mut target = POS0 + 1 + u8::from(cntl & cntl::VS_OUT_MISC_VEC_ENA != 0);
    for (k, enable) in [cntl::VS_OUT_CCDIST0_VEC_ENA, cntl::VS_OUT_CCDIST1_VEC_ENA].into_iter().enumerate() {
        if cntl & enable == 0 {
            continue;
        }
        for c in 0..4u8 {
            let i = 4 * k as u32 + u32::from(c);
            let source = source(&written, target, c);
            if cntl & (1 << i) != 0 {
                distances.push((true, source));
            } else if cntl & (1 << (8 + i)) != 0 {
                cull.push((false, source));
            }
        }
        target += 1;
    }
    distances.extend(cull);
    if next_row + distances.len().div_ceil(4) as u32 > 32 {
        return Err(Refusal::Form(Op::Exp, "clip or cull distances past output register 31"));
    }
    let mut index = [0u32; 2];
    for (row, packed) in distances.chunks(4).enumerate() {
        for clip in [true, false] {
            let Some(first) = packed.iter().position(|d| d.0 == clip) else { continue };
            let cols = packed.iter().filter(|d| d.0 == clip).count();
            let (name, semantic) =
                if clip { ("SV_ClipDistance", semantic::CLIP_DISTANCE) } else { ("SV_CullDistance", semantic::CULL_DISTANCE) };
            let mut e = element(name, semantic, component::F32, next_row + row as u32, cols as u8);
            e.start_col = first as u8;
            e.indices = vec![index[usize::from(!clip)]];
            index[usize::from(!clip)] += 1;
            outputs.push(e);
            sources.push(std::array::from_fn(|c| packed.get(first + c).filter(|d| d.0 == clip).and_then(|d| d.1)));
        }
    }
    Ok((outputs, sources))
}

/// Which pixel input row each of a vertex program's parameters feeds, as [`super::translate_vertex`] takes them: each
/// input the pixel program reads (by its input-signature register) matched to the vertex output of the same semantic
/// name and index, as the console links them, then to the parameter that output is exported as. Where either container
/// has no signature, by register. An input no vertex output matches is an error naming it.
pub fn link(vs: &Signature, outputs: &[VsOutput], ps: &Signature, inputs: &[PsInput]) -> std::result::Result<Vec<(u8, u8)>, String> {
    let mut out = Vec::new();
    for input in inputs {
        let row = u32::from(input.row);
        let vs_row = if vs.elements.is_empty() || ps.elements.is_empty() {
            row
        } else {
            let mut found = None;
            for e in ps.elements.iter().filter(|e| e.register == row) {
                let o =
                    vs.elements.iter().find(|o| o.name.eq_ignore_ascii_case(&e.name) && o.semantic_index == e.semantic_index).ok_or_else(
                        || format!("the pixel shader reads {}{}, which the vertex shader doesn't write", e.name, e.semantic_index),
                    )?;
                if e.mask & !o.mask != 0 {
                    return Err(format!(
                        "the pixel shader reads {}{} in components {:#x} of its register, which the vertex shader writes in {:#x}",
                        e.name, e.semantic_index, e.mask, o.mask
                    ));
                }
                if found.replace(o.register).is_some_and(|r| r != o.register) {
                    return Err(format!("the pixel shader's input register {row} packs outputs of different vertex registers"));
                }
            }
            found.ok_or_else(|| format!("the pixel shader's input register {row} isn't in its signature"))?
        };
        let param = outputs
            .iter()
            .find(|o| u32::from(o.row) == vs_row && !o.per_primitive)
            .ok_or_else(|| format!("the vertex shader exports no parameter for its output register {vs_row}"))?
            .param;
        out.push((param, input.row));
    }
    Ok(out)
}

/// The parameters of a vertex program with no pixel program to link to: each the row its stage data names.
pub(super) fn own_rows(outputs: &[VsOutput]) -> Vec<(u8, u8)> {
    outputs.iter().filter(|o| !o.per_primitive).map(|o| (o.param, o.row)).collect()
}

fn element(name: &str, semantic: u8, component: u8, start_row: u32, cols: u8) -> Element {
    Element {
        name: name.into(),
        indices: vec![0],
        semantic,
        component,
        interp: interp::UNDEFINED,
        start_row,
        start_col: 0,
        cols,
        usage: (1 << cols) - 1,
        stream: 0,
    }
}

impl Ctx<'_, '_> {
    /// EXEC and the system-value VGPRs.
    pub(super) fn vertex_prologue(&mut self) {
        self.lane = self.op_call("dx.op.waveGetLaneIndex", 111, self.t.i32, &[], super::RO, &[]);
        let one = self.i32(1);
        self.lane_bit = self.b.bin(BinOp::Shl, one, self.lane);
        let yes = self.b.module.i1(true);
        let exec = self.ballot(yes);
        self.set_mask(EXEC, exec);
        if self.layout == Layout::Wave32 {
            let zero = self.i32(0);
            self.set(EXEC + 1, zero);
        }
        let (vertex, instance) = (self.vertex_input(0), self.vertex_input(1));
        let first = self.first_vertex();
        let vertex = self.b.bin(BinOp::Add, vertex, first);
        let zero = self.i32(0);
        for (k, v) in [vertex, zero, zero, instance].into_iter().enumerate() {
            self.set(super::VGPR + k as Slot, v);
        }
    }

    /// Vertex input `id` (`SV_VertexID` or `SV_InstanceID`).
    pub(super) fn vertex_input(&mut self, id: u32) -> crate::dxil::Value {
        let undef = self.b.module.undef(self.t.i32);
        let args = [self.i32(4), self.i32(id.into()), self.i32(0), self.b.module.i8(0), undef];
        let params = [self.t.i32, self.t.i32, self.t.i32, self.t.i8, self.t.i32];
        let f = self.b.module.declare("dx.op.loadInput.i32", self.t.i32, &params, super::RN);
        self.b.call(f, args.to_vec())
    }

    /// Stores each output element from its export slots.
    pub(super) fn vertex_epilogue(&mut self, v: &Vertex) {
        if v.outputs.is_empty() {
            return;
        }
        let params = [self.t.i32, self.t.i32, self.t.i32, self.t.i8, self.t.f32];
        let store = self.b.module.declare("dx.op.storeOutput.f32", self.t.void, &params, super::NU);
        for (id, (e, sources)) in v.outputs.iter().zip(&v.sources).enumerate() {
            for c in (0..e.cols).filter(|c| e.usage & (1 << c) != 0) {
                let x = match sources[usize::from(c)] {
                    None => self.i32(0),
                    Some((target, c)) => self.get(EXPORTS + 4 * Slot::from(target) + Slot::from(c)),
                };
                let x = self.bitcast(x, self.t.f32);
                let args = vec![self.i32(5), self.i32(id as i64), self.i32(0), self.b.module.i8(c.into()), x];
                self.b.call(store, args);
            }
        }
    }
}
