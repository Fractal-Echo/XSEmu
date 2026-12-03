//! What a mesh shader (shader model 6.5) writes: the signature elements of its vertex and primitive outputs, and its
//! `dx.op` calls. A mesh shader has no inputs. It sets how many vertices and primitives its group outputs once, before
//! any output (`SetMeshOutputCounts`), then each thread writes vertices' outputs, primitives' vertex indices and
//! primitives' outputs by their index within the group. Its state is [`super::MeshInfo`] in [`super::Entry::mesh`],
//! its vertex outputs [`super::Entry::outputs`] and its primitive outputs [`super::Entry::primitive_outputs`].

use super::entry::{Element, UNALLOCATED, component, interp, semantic};
use super::module::{Attr, Builder, Type, Value};

const NU: &[Attr] = &[Attr::NoUnwind];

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

/// The vertex output `SV_Position`, four floats in `row`, without perspective as DXC declares it.
pub fn position(row: u32) -> Element {
    element("SV_Position", semantic::POSITION, component::F32, interp::LINEAR_NOPERSPECTIVE, row, 4)
}

/// A vertex output of four floats in `row`, such as `TEXCOORD<index>`, interpolated as `interp` says.
pub fn attribute(name: &str, index: u32, row: u32, interp: u8) -> Element {
    Element { indices: vec![index], ..element(name, semantic::ARBITRARY, component::F32, interp, row, 4) }
}

/// A vertex output of `cols` clip (`SV_ClipDistance<index>`) or cull (`SV_CullDistance<index>`) distances from
/// `start_col` of `row`.
pub fn distance(clip: bool, index: u32, row: u32, start_col: u8, cols: u8) -> Element {
    let (name, semantic) = if clip { ("SV_ClipDistance", semantic::CLIP_DISTANCE) } else { ("SV_CullDistance", semantic::CULL_DISTANCE) };
    Element { indices: vec![index], start_col, ..element(name, semantic, component::F32, interp::LINEAR, row, cols) }
}

/// The primitive output `SV_CullPrimitive`: a bool with no register, written as an i32 of 0 or 1.
pub fn cull_primitive() -> Element {
    element("SV_CullPrimitive", semantic::CULL_PRIMITIVE, component::I1, interp::CONSTANT, UNALLOCATED, 1)
}

/// A primitive's system value, one uint each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrimitiveValue {
    PrimitiveId,
    RenderTargetArrayIndex,
    ViewportArrayIndex,
}

/// The primitive output `value` in column `col` of `row`.
pub fn primitive_value(value: PrimitiveValue, row: u32, col: u8) -> Element {
    let (name, semantic) = match value {
        PrimitiveValue::PrimitiveId => ("SV_PrimitiveID", semantic::PRIMITIVE_ID),
        PrimitiveValue::RenderTargetArrayIndex => ("SV_RenderTargetArrayIndex", semantic::RENDER_TARGET_ARRAY_INDEX),
        PrimitiveValue::ViewportArrayIndex => ("SV_ViewportArrayIndex", semantic::VIEWPORT_ARRAY_INDEX),
    };
    Element { start_col: col, ..element(name, semantic, component::U32, interp::CONSTANT, row, 1) }
}

/// A primitive output of four values of `component` (`F32`, `I32` or `U32`) in `row`, the same for each of the
/// primitive's pixels.
pub fn primitive_attribute(name: &str, index: u32, row: u32, component: u8) -> Element {
    Element { indices: vec![index], ..element(name, semantic::ARBITRARY, component, interp::CONSTANT, row, 4) }
}

/// `dx.op.setMeshOutputCounts`: the group outputs `vertices` vertices and `primitives` primitives. Called once, in a
/// block that dominates every output.
pub fn set_mesh_output_counts(b: &mut Builder<'_>, vertices: Value, primitives: Value) {
    let (void, i32_ty) = (b.module.void(), b.module.int(32));
    let f = b.module.declare("dx.op.setMeshOutputCounts", void, &[i32_ty; 3], NU);
    let args = vec![b.module.i32(168), vertices, primitives];
    b.call(f, args);
}

/// `dx.op.emitIndices`: the vertices of primitive `primitive`. A line's third index is unused; DXC passes 0.
pub fn emit_indices(b: &mut Builder<'_>, primitive: Value, vertices: [Value; 3]) {
    let (void, i32_ty) = (b.module.void(), b.module.int(32));
    let f = b.module.declare("dx.op.emitIndices", void, &[i32_ty; 5], NU);
    let args = [&[b.module.i32(169), primitive][..], &vertices].concat();
    b.call(f, args);
}

/// `dx.op.storeVertexOutput`: `value`, an f32 or i32, into column `col` of row `row` (from the element's start) of
/// vertex output `element` of vertex `vertex`.
pub fn store_vertex_output(b: &mut Builder<'_>, element: u32, row: Value, col: u8, value: Value, vertex: Value) {
    store(b, ("dx.op.storeVertexOutput", 171), element, row, col, value, vertex);
}

/// `dx.op.storePrimitiveOutput`: `value`, an f32 or i32, into column `col` of row `row` of primitive output
/// `element` of primitive `primitive`.
pub fn store_primitive_output(b: &mut Builder<'_>, element: u32, row: Value, col: u8, value: Value, primitive: Value) {
    store(b, ("dx.op.storePrimitiveOutput", 172), element, row, col, value, primitive);
}

/// A store of the output op `(name, opcode)` at its f32 or i32 overload, by `value`'s type.
fn store(b: &mut Builder<'_>, (op, opcode): (&str, i64), element: u32, row: Value, col: u8, value: Value, index: Value) {
    let ty = b.type_of(value);
    let overload = match b.module.type_of_id(ty) {
        Type::Float => "f32",
        Type::Int(32) => "i32",
        other => panic!("{op} stores an f32 or an i32, not {other:?}"),
    };
    let (void, i32_ty, i8_ty) = (b.module.void(), b.module.int(32), b.module.int(8));
    let f = b.module.declare(&format!("{op}.{overload}"), void, &[i32_ty, i32_ty, i32_ty, i8_ty, ty, i32_ty], NU);
    let args = vec![b.module.i32(opcode), b.module.i32(element.into()), row, b.module.i8(col.into()), value, index];
    b.call(f, args);
}
