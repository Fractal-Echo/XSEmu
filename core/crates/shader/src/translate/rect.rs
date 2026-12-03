//! The geometry shader that draws a rectangle list: each rectangle comes as a triangle (v0, v1, v2) with v1 the corner
//! between v0 and v2, and goes out as a four-vertex strip with the fourth corner v3 = v0 + v2 - v1, every output
//! extrapolated alike, the parallelogram the console's RECTLIST draws (Microsoft's PointSprites sample draws its
//! sprites as rectangles (0,0), (1,0), (1,1)). The strip runs v0, v1, v3, v2: both triangles keep v0, v1, v2's
//! winding and each starts at a corner the title gave. Its input signature is the vertex program's output signature,
//! read from that program's translation.

use super::{NU, RN, Types};
use crate::container::{Dxbc, FourCC, Signature};
use crate::dxil::entry::{Element, Entry, GeometryInfo, Kind, component, interp, semantic};
use crate::dxil::{BinOp, Module, Value};

const MODEL: u32 = 6;
/// DXIL's triangle input primitive and triangle-strip output topology.
const TRIANGLE: u32 = 3;
const TRIANGLE_STRIP: u32 = 5;

/// The rectangle geometry shader for the vertex program whose DXIL container is `vertex`, as a signed container.
pub fn rect_gs(vertex: &[u8]) -> Result<Vec<u8>, String> {
    let dxbc = Dxbc::parse(vertex).map_err(|e| format!("the vertex program's container: {e}"))?;
    let part = dxbc.part(FourCC(*b"OSG1")).ok_or("the vertex program's container has no output signature")?;
    let sig = Signature::parse(part).map_err(|e| format!("the vertex program's output signature: {e}"))?;
    let elements = sig.elements.iter().map(element).collect::<Result<Vec<_>, String>>()?;
    let outputs: Vec<Element> = elements.iter().map(widened).collect();
    let mut m = Module::new();
    let t = Types::new(&mut m);
    let main = {
        let mut b = m.define("main", t.void, &[], &[]);
        let mut values = Vec::new();
        for (id, e) in elements.iter().enumerate() {
            let ty = if e.component == component::F32 { t.f32 } else { t.i32 };
            let name = if ty == t.f32 { "dx.op.loadInput.f32" } else { "dx.op.loadInput.i32" };
            let load = b.module.declare(name, ty, &[t.i32, t.i32, t.i32, t.i8, t.i32], RN);
            for c in 0..e.cols {
                let corners: [Value; 3] = std::array::from_fn(|v| {
                    let args =
                        vec![b.module.i32(4), b.module.i32(id as i64), b.module.i32(0), b.module.i8(c.into()), b.module.i32(v as i64)];
                    b.call(load, args)
                });
                let sum = b.bin(BinOp::Add, corners[0], corners[2]);
                let fourth = b.bin(BinOp::Sub, sum, corners[1]);
                values.push((id, c, ty, [corners[0], corners[1], fourth, corners[2]]));
            }
            for c in e.cols..outputs[id].cols {
                let zero = if ty == t.f32 { b.module.f32(0.0) } else { b.module.i32(0) };
                values.push((id, c, ty, [zero; 4]));
            }
        }
        let emit = b.module.declare("dx.op.emitStream", t.void, &[t.i32, t.i8], NU);
        for k in 0..4 {
            for &(id, c, ty, corners) in &values {
                let name = if ty == t.f32 { "dx.op.storeOutput.f32" } else { "dx.op.storeOutput.i32" };
                let store = b.module.declare(name, t.void, &[t.i32, t.i32, t.i32, t.i8, ty], NU);
                let args = vec![b.module.i32(5), b.module.i32(id as i64), b.module.i32(0), b.module.i8(c.into()), corners[k]];
                b.call(store, args);
            }
            let args = vec![b.module.i32(97), b.module.i8(0)];
            b.call(emit, args);
        }
        b.ret(None);
        b.finish()
    };
    let mut entry = Entry::new(Kind::Geometry, MODEL);
    entry.inputs = elements.clone();
    entry.outputs = outputs;
    entry.output_position = entry.outputs.iter().any(|e| e.semantic == semantic::POSITION);
    entry.geometry = GeometryInfo { input_primitive: TRIANGLE, max_vertices: 4, output_topology: TRIANGLE_STRIP };
    entry.dependencies = (0..Entry::scalars(&entry.inputs)).map(|i| 1u128 << i).collect();
    entry.metadata(&mut m, main);
    let mut container = crate::dxil::container::build(&m, &entry);
    crate::dxil::container::sign(&mut container);
    Ok(container)
}

/// The output the geometry shader gives for the vertex output `e`: an arbitrary semantic runs to the register's last
/// column, 0 in the columns the vertex program doesn't write, because the pixel program declares its `ATTR` inputs
/// whole and the runtime checks a geometry shader's outputs against them by register mask.
fn widened(e: &Element) -> Element {
    let mut out = e.clone();
    if e.semantic == semantic::ARBITRARY {
        out.cols = 4 - e.start_col;
        out.usage = (1 << out.cols) - 1;
    }
    out
}

/// A vertex output as the geometry shader takes and gives it: a position or an arbitrary semantic, 32-bit.
fn element(e: &crate::container::signature::Element) -> Result<Element, String> {
    let semantic = match e.system_value {
        0 => semantic::ARBITRARY,
        1 => semantic::POSITION,
        n => {
            return Err(format!(
                "the vertex output {}{} is system value {n}, which the rectangle shader doesn't take",
                e.name, e.semantic_index
            ));
        }
    };
    let component = match e.component_type {
        1 => component::U32,
        2 => component::I32,
        3 => component::F32,
        n => return Err(format!("the vertex output {}{} has component type {n}", e.name, e.semantic_index)),
    };
    let mask = e.mask & 0xF;
    if mask == 0 || mask != e.mask {
        return Err(format!("the vertex output {}{} has mask {:#x}", e.name, e.semantic_index, e.mask));
    }
    let start_col = mask.trailing_zeros() as u8;
    let cols = 8 - mask.leading_zeros() as u8 - start_col;
    if mask >> start_col != (1 << cols) - 1 {
        return Err(format!("the vertex output {}{} has mask {:#x}", e.name, e.semantic_index, e.mask));
    }
    Ok(Element {
        name: e.name.clone(),
        indices: vec![e.semantic_index],
        semantic,
        component,
        interp: interp::UNDEFINED,
        start_row: e.register,
        start_col,
        cols,
        usage: (1 << cols) - 1,
        stream: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rectangle_shader_of_a_vertex_program_is_valid_dxil() {
        let mut a = crate::testing::Asm::new();
        use crate::isa::{Exp, Fields, Op, Operand::*};
        a.v("v_cvt_f32_u32", 8, &[Vgpr(0)]);
        a.v("v_mov_b32", 9, &[Float(crate::isa::InlineFloat::One)]);
        a.inst(Op::Exp, Fields::Exp(Exp { enable: 0xF, target: 12, compr: false, done: true, valid_mask: false, src: [8, 8, 8, 9] }));
        a.inst(Op::Exp, Fields::Exp(Exp { enable: 0x3, target: 32, compr: false, done: false, valid_mask: false, src: [8, 9, 0, 0] }));
        a.inst(Op::Exp, Fields::Exp(Exp { enable: 0xF, target: 33, compr: false, done: false, valid_mask: false, src: [9, 8, 9, 8] }));
        let vs = super::super::tests::vs(a.finish(), crate::container::Wave::W32, &[(0, 0), (1, 1)], 0);
        let t = super::super::translate(&vs).unwrap_or_else(|e| panic!("{e}"));
        let gs = rect_gs(&t.container).unwrap();
        if let Some(verdict) = crate::dxil::tests::dxv("rect-gs", &gs) {
            assert_eq!(verdict, Ok(()));
        }
        let masks = |c: &[u8], part: &[u8; 4]| {
            let dxbc = Dxbc::parse(c).unwrap();
            let sig = Signature::parse(dxbc.part(FourCC(*part)).unwrap()).unwrap();
            sig.elements.iter().map(|e| (e.name.clone(), e.semantic_index, e.mask)).collect::<Vec<_>>()
        };
        let vertex = masks(&t.container, b"OSG1");
        assert!(vertex.contains(&("ATTR".into(), 0, 0x3)), "{vertex:?}");
        assert_eq!(masks(&gs, b"ISG1"), vertex);
        let widened: Vec<_> = vertex.into_iter().map(|(n, i, m)| (n.clone(), i, if n == "ATTR" { 0xF } else { m })).collect();
        assert_eq!(masks(&gs, b"OSG1"), widened);
        assert!(rect_gs(b"not a container").is_err());
        for mask in [0, 0b101, 0x10] {
            let part = crate::container::signature::build::part(&[("ATTR", 0, 0, 1, mask)]);
            let bad = crate::container::build::dxbc(&[(b"OSG1", &part)]);
            assert!(rect_gs(&bad).unwrap_err().contains("mask"), "{mask:#x}");
        }
    }
}
