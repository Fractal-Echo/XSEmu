//! A lever, not a check (ignored): how the descriptors the translator can't place were made, in the `.xsp` captures
//! `XSEMU_COMPILE_LIST` names. No GPU. Each refused descriptor prints its refusal and the instructions its registers
//! come from; the output stays on the machine with the captures.
//! `XSEMU_COMPILE_LIST=list.txt cargo test --release -p xsemu-gpu descriptor_shapes -- --ignored --nocapture`.

use crate::xs::capture::Pipeline;
use crate::xs::serialized;
use xsemu_shader::translate;

#[test]
#[ignore = "a lever: prints how unplaced descriptors were made"]
fn descriptor_shapes() {
    let Some(list) = std::env::var_os("XSEMU_COMPILE_LIST") else { return };
    xsemu_shader::testing::set_shapes(true);
    for path in std::fs::read_to_string(list).expect("the list").lines().filter(|l| !l.trim().is_empty()) {
        let Ok(file) = std::fs::read(path.trim()) else { continue };
        let natives = match Pipeline::decode(&file) {
            Ok(Pipeline::Compute { registers, metadata, code }) => serialized::compute(registers, metadata, code).into_iter().collect(),
            Ok(Pipeline::Graphics { registers, pipeline, vertex, pixel, others }) => {
                let primitive = match others[0] {
                    Some((code, metadata)) => serialized::Primitive::Mesh(code, metadata),
                    None => serialized::Primitive::Vertex(vertex.0, vertex.1),
                };
                match serialized::graphics(registers, pipeline, primitive, pixel) {
                    Ok(s) => std::iter::once(s.primitive).chain(s.pixel).collect(),
                    Err(_) => Vec::new(),
                }
            }
            Err(_) => Vec::new(),
        };
        for native in natives {
            let _ = translate::translate(&native);
            for shape in xsemu_shader::testing::take_shapes() {
                println!("== {} {} bytes\n{shape}", native.stage.name(), native.code.len() * 4);
            }
        }
    }
}
