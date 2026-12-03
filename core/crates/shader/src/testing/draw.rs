//! What the draw tests put in front of a pixel program: a vertex shader of one triangle that covers the viewport, and
//! the barycentrics a pixel of it should get.

use crate::dxil::entry::{Element, component, interp, semantic};
use crate::dxil::{Attr, Entry, Kind, Module, Pred};

/// What a draw's colour targets and depth are cleared to before it: what a pixel that's discarded leaves.
pub const CLEAR_COLOUR: f32 = -12345.0;
pub const CLEAR_DEPTH: f32 = 0.75;

/// The triangle's vertices: clip-space positions, each with its own `w` so perspective and linear interpolation differ.
pub const VERTICES: [[f32; 4]; 3] = [[-1.0, 1.0, 0.5, 1.0], [6.0, 2.0, 1.0, 2.0], [-4.0, -12.0, 2.0, 4.0]];

/// A rectangle's first three corners: the top left, top right and bottom right of the viewport, the triangle covering
/// its top-right half; [`crate::translate::rect_gs`] adds the bottom left.
pub const RECT: [[f32; 4]; 3] = [[-1.0, 1.0, 0.25, 1.0], [1.0, 1.0, 0.5, 1.0], [1.0, -1.0, 0.75, 1.0]];

/// The vertex shader: [`VERTICES`]`[SV_VertexID]` as `SV_Position`, and `attributes[k]` at that vertex as `ATTR<k>`
/// (row `k + 1`, as the translator reads input row `k`), for a draw of three vertices with no input layout.
pub fn cover(attributes: &[[[f32; 4]; 3]]) -> Vec<u8> {
    cover_at(&VERTICES, attributes)
}

/// [`cover`] with the triangle at `vertices`.
pub fn cover_at(vertices: &[[f32; 4]; 3], attributes: &[[[f32; 4]; 3]]) -> Vec<u8> {
    let mut m = Module::new();
    let void = m.void();
    let i32_ty = m.int(32);
    let i8_ty = m.int(8);
    let f32_ty = m.float();
    let load = m.declare("dx.op.loadInput.i32", i32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], &[Attr::NoUnwind, Attr::ReadNone]);
    let store = m.declare("dx.op.storeOutput.f32", void, &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], &[Attr::NoUnwind]);
    let mut b = m.define("main", void, &[], &[]);
    let undef = b.module.undef(i32_ty);
    let args = vec![b.module.i32(4), b.module.i32(0), b.module.i32(0), b.module.i8(0), undef];
    let id = b.call(load, args);
    let (one, two) = (b.module.i32(1), b.module.i32(2));
    let is1 = b.cmp(Pred::IEq, id, one);
    let is2 = b.cmp(Pred::IEq, id, two);
    for (row, values) in std::iter::once(vertices).chain(attributes).enumerate() {
        for c in 0..4 {
            let [v0, v1, v2] = values.map(|v| b.module.f32(v[c]));
            let v = b.select(is1, v1, v0);
            let v = b.select(is2, v2, v);
            let args = vec![b.module.i32(5), b.module.i32(row as i64), b.module.i32(0), b.module.i8(c as i64), v];
            b.call(store, args);
        }
    }
    b.ret(None);
    let main = b.finish();
    let mut e = Entry::new(Kind::Vertex, 0);
    let element = |name: &str, semantic, component, interp, cols: u8, row: u32| Element {
        name: name.into(),
        indices: vec![row.saturating_sub(1)],
        semantic,
        component,
        interp,
        start_row: row,
        start_col: 0,
        cols,
        usage: (1 << cols) - 1,
        stream: 0,
    };
    e.inputs.push(element("SV_VertexID", semantic::VERTEX_ID, component::U32, interp::UNDEFINED, 1, 0));
    e.outputs.push(element("SV_Position", semantic::POSITION, component::F32, interp::LINEAR_NOPERSPECTIVE, 4, 0));
    for k in 0..attributes.len() {
        e.outputs.push(element("ATTR", semantic::ARBITRARY, component::F32, interp::LINEAR, 4, k as u32 + 1));
    }
    let outputs = 4 * (1 + attributes.len());
    e.dependencies = vec![if outputs >= 128 { u128::MAX } else { (1 << outputs) - 1 }];
    e.output_position = true;
    e.metadata(&mut m, main);
    crate::dxil::container::build(&m, &e)
}

/// A console vertex program that draws what [`cover`] does: [`VERTICES`]`[v0]` exported as `pos0` and `attributes[k]`
/// at that vertex as `param<k>`, each component picked with `v_cndmask_b32` on the vertex index.
pub fn console_cover(attributes: &[[[f32; 4]; 3]]) -> Vec<u32> {
    use crate::isa::{Exp, Fields, Operand::*};
    let mut a = super::Asm::new();
    a.v3("v_cmp_eq_u32", 0, Some(Sgpr(10)), &[Int(1), Vgpr(0)], 0, 0);
    a.v3("v_cmp_eq_u32", 0, Some(Sgpr(12)), &[Int(2), Vgpr(0)], 0, 0);
    for (row, values) in std::iter::once(&VERTICES).chain(attributes).enumerate() {
        let columns: [[f32; 3]; 4] = std::array::from_fn(|c| values.map(|v| v[c]));
        for (c, [v0, v1, v2]) in columns.into_iter().enumerate() {
            let d = 8 + 4 * row as u8 + c as u8;
            a.v("v_mov_b32", d, &[Literal(v0.to_bits())]);
            for (v, mask) in [(v1, Sgpr(10)), (v2, Sgpr(12))] {
                a.v("v_mov_b32", 4, &[Literal(v.to_bits())]);
                a.v3("v_cndmask_b32", d, None, &[Vgpr(d), Vgpr(4), mask], 0, 0);
            }
        }
    }
    for row in 0..=attributes.len() as u8 {
        let target = if row == 0 { 12 } else { 32 + row - 1 };
        let e = Exp {
            enable: 0xF,
            target,
            compr: false,
            done: row == 0,
            valid_mask: false,
            src: std::array::from_fn(|c| 8 + 4 * row + c as u8),
        };
        a.inst(super::op("exp"), Fields::Exp(e));
    }
    a.finish()
}

/// The barycentrics `[b0, b1, b2]` at `at` (pixels, the viewport's top left at 0) of [`VERTICES`] over a viewport of
/// `size`, perspective-correct or in screen space.
pub fn barycentrics(at: [f32; 2], size: [u32; 2], perspective: bool) -> [f32; 3] {
    let screen = VERTICES.map(|v| {
        let (x, y) = (f64::from(v[0] / v[3]), f64::from(v[1] / v[3]));
        ((x + 1.0) / 2.0 * f64::from(size[0]), (1.0 - y) / 2.0 * f64::from(size[1]))
    });
    let (px, py) = (f64::from(at[0]), f64::from(at[1]));
    let area = |a: (f64, f64), b: (f64, f64), c: (f64, f64)| (b.0 - a.0) * (c.1 - a.1) - (c.0 - a.0) * (b.1 - a.1);
    let p = (px, py);
    let whole = area(screen[0], screen[1], screen[2]);
    let mut b = [area(p, screen[1], screen[2]) / whole, area(screen[0], p, screen[2]) / whole, area(screen[0], screen[1], p) / whole];
    if perspective {
        let w = VERTICES.map(|v| f64::from(v[3]));
        let sum: f64 = (0..3).map(|k| b[k] / w[k]).sum();
        b = [0, 1, 2].map(|k| b[k] / w[k] / sum);
    }
    b.map(|x| x as f32)
}

/// Where [`console_fetch`]'s vertex buffers are in title memory, a 64 KiB page per input-assembler slot.
pub const VERTEX_BUFFERS: u64 = 0x5_0000_0000;

/// A console vertex program that draws what [`cover`] does through its fetch: inputs at v4 ([`VERTICES`]) and v8 on
/// (`attributes[k]` at `v[8 + 4k]`), called for with `s_swappc_b64 s[4:5], s[4:5]` after the driver's `v_nop` markers,
/// then exported as `pos0` and `param<k>`.
pub fn console_fetch(attributes: usize) -> Vec<u32> {
    use crate::isa::{Exp, Fields, Operand::*};
    let mut a = super::Asm::new();
    a.v3("v_nop", 0, None, &[], 0, 0);
    a.sop1("s_swappc_b64", Sgpr(4), Sgpr(4));
    for row in 0..=attributes as u8 {
        let target = if row == 0 { 12 } else { 32 + row - 1 };
        let e = Exp {
            enable: 0xF,
            target,
            compr: false,
            done: row == 0,
            valid_mask: false,
            src: std::array::from_fn(|c| 4 + 4 * row + c as u8),
        };
        a.inst(super::op("exp"), Fields::Exp(e));
    }
    a.finish()
}

/// [`console_fetch`]'s input layout: slot 0 holds each vertex's position (`R32G32B32A32_FLOAT`) then attribute 0
/// (`R16G16B16A16_FLOAT`, appended), and slot `k` attribute `k` (`R32G32B32A32_FLOAT`) 4 bytes into a 20-byte vertex;
/// the semantics `POSITION0` and `TEXCOORD<k>`.
pub fn fetch_layout(attributes: usize) -> Vec<crate::translate::LayoutElement> {
    let element = |name: &str, index: u32, format: u32, slot: u32, offset: u32| crate::translate::LayoutElement {
        name: name.into(),
        index,
        format,
        slot,
        offset,
        per_instance: false,
        step_rate: 0,
    };
    let mut layout = vec![element("POSITION", 0, 2, 0, 0)];
    for k in 0..attributes as u32 {
        layout.push(match k {
            0 => element("texcoord", 0, 10, 0, crate::translate::APPEND_ALIGNED),
            _ => element("TEXCOORD", k, 2, k, 4),
        });
    }
    layout
}

/// A vertex buffer of [`fetch_buffers`]: its V# and its bytes at `address`.
pub struct VertexBuffer {
    pub v: [u32; 4],
    pub address: u64,
    pub bytes: Vec<u8>,
}

/// [`console_fetch`]'s vertex buffers, one per slot, at [`VERTEX_BUFFERS`] plus 64 KiB per slot.
pub fn fetch_buffers(attributes: &[[[f32; 4]; 3]]) -> Vec<VertexBuffer> {
    let f32s = |v: &[f32; 4]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
    let f16s = |v: &[f32; 4]| v.iter().flat_map(|&x| super::half_float::narrow(x.into()).to_le_bytes()).collect::<Vec<u8>>();
    let mut slots =
        vec![(24, (0..3).flat_map(|i| [f32s(&VERTICES[i]), attributes.first().map_or(vec![0; 8], |a| f16s(&a[i]))].concat()).collect())];
    for a in attributes.iter().skip(1) {
        slots.push((20, (0..3).flat_map(|i| [vec![0xEE; 4], f32s(&a[i])].concat()).collect()));
    }
    slots
        .into_iter()
        .enumerate()
        .map(|(k, (stride, bytes)): (usize, (u32, Vec<u8>))| {
            let at = VERTEX_BUFFERS + 0x1_0000 * k as u64;
            VertexBuffer { v: crate::binding::vertex_buffer(at, bytes.len() as u32, stride), address: at, bytes }
        })
        .collect()
}
