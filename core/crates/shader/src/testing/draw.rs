//! What the draw tests put in front of a pixel program: a vertex shader of one triangle that covers the viewport.

use crate::dxil::entry::{Element, component, interp, semantic};
use crate::dxil::{Attr, Entry, Kind, Module, Pred};

/// The triangle's vertices: clip-space positions, each with its own `w` so perspective and linear interpolation differ.
pub const VERTICES: [[f32; 4]; 3] = [[-1.0, 1.0, 0.5, 1.0], [6.0, 2.0, 1.0, 2.0], [-4.0, -12.0, 2.0, 4.0]];

/// The vertex shader: [`VERTICES`]`[SV_VertexID]` as `SV_Position`, for a draw of three vertices with no input layout.
pub fn cover() -> Vec<u8> {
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
    for c in 0..4 {
        let [v0, v1, v2] = VERTICES.map(|v| b.module.f32(v[c]));
        let v = b.select(is1, v1, v0);
        let v = b.select(is2, v2, v);
        let args = vec![b.module.i32(5), b.module.i32(0), b.module.i32(0), b.module.i8(c as i64), v];
        b.call(store, args);
    }
    b.ret(None);
    let main = b.finish();
    let mut e = Entry::new(Kind::Vertex, 0);
    let element = |name: &str, semantic, component, interp, cols: u8| Element {
        name: name.into(),
        indices: vec![0],
        semantic,
        component,
        interp,
        start_row: 0,
        start_col: 0,
        cols,
        usage: (1 << cols) - 1,
        stream: 0,
    };
    e.inputs.push(element("SV_VertexID", semantic::VERTEX_ID, component::U32, interp::UNDEFINED, 1));
    e.outputs.push(element("SV_Position", semantic::POSITION, component::F32, interp::LINEAR_NOPERSPECTIVE, 4));
    e.dependencies = vec![0xF];
    e.output_position = true;
    e.metadata(&mut m, main);
    crate::dxil::container::build(&m, &e)
}
