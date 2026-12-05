//! SCRATCH lever (never merge): DXIL size of each captured compute program, CPU only, and for the big ones what the
//! translation is made of. `XSEMU_COMPILE_LIST` as for compile_cost; `XSEMU_SIZE_KIB` the size worth a breakdown.

use crate::xs::capture::Pipeline;
use crate::xs::serialized;

#[test]
#[ignore = "a scratch lever"]
fn compile_size() {
    let Some(list) = std::env::var_os("XSEMU_COMPILE_LIST") else { return };
    let big: usize = std::env::var("XSEMU_SIZE_KIB").ok().and_then(|n| n.parse().ok()).unwrap_or(150) * 1024;
    let only: Vec<usize> = std::env::var("XSEMU_SIZE_ONLY").unwrap_or_default().split(',').filter_map(|n| n.trim().parse().ok()).collect();
    let list = std::fs::read_to_string(list).expect("the list");
    let mut sizes = Vec::new();
    for (n, path) in list.lines().filter(|l| !l.trim().is_empty()).enumerate() {
        if !only.is_empty() && !only.contains(&n) {
            continue;
        }
        let Ok(file) = std::fs::read(path.trim()) else { continue };
        let Ok(Pipeline::Compute { registers, metadata, code }) = Pipeline::decode(&file) else { continue };
        let Ok(native) = serialized::compute(registers, metadata, code) else { continue };
        if let Ok(p) = xsemu_shader::ir::Program::build(&native.code, native.stage, native.wave) {
            let cross = xsemu_shader::ir::halves::cross_half(&p);
            let mut kinds = std::collections::BTreeMap::new();
            for c in &cross {
                *kinds.entry(format!("{c:?}")).or_insert(0) += 1;
            }
            if std::env::var_os("XSEMU_SIZE_CENSUS").is_some() {
                let threads = match &native.io {
                    xsemu_shader::container::StageIo::Cs(io) => io.threads.iter().product::<u32>(),
                    _ => 0,
                };
                println!(
                    "C {n} {} {:?} {:?} {} {} {threads} {}",
                    native.code.len(),
                    native.wave,
                    xsemu_shader::translate::layout(&p),
                    native.vgprs,
                    native.lds_bytes,
                    kinds.keys().cloned().collect::<Vec<_>>().join("+")
                );
                continue;
            }
            println!("  wave {:?}, layout {:?}, cross {kinds:?}", native.wave, xsemu_shader::translate::layout(&p));
        }
        if std::env::var_os("XSEMU_SIZE_ORIGINS").is_some()
            && let Ok(p) = xsemu_shader::ir::Program::build(&native.code, native.stage, native.wave)
        {
            use xsemu_shader::translate::descriptors::{Origin, trace};
            let sources = xsemu_shader::ir::sources::Sources::new(&p);
            let mut kinds = std::collections::BTreeMap::new();
            for (b, block) in p.blocks.iter().enumerate() {
                for (i, inst) in block.insts.iter().enumerate() {
                    let xsemu_shader::isa::Fields::Buf(buf) = &inst.fields else { continue };
                    let kind = match trace(&sources, &native, b as u32, i, buf.srsrc, 4) {
                        Origin::Indexed { root, soffset, address, .. } => {
                            format!("indexed {root:?} soffset {:?} address {}", soffset, address.is_some())
                        }
                        Origin::Followed { loads, .. } => format!("followed {} loads", loads.len()),
                        Origin::Other(s) => {
                            let w3 = match trace(&sources, &native, b as u32, i, buf.srsrc + 3, 1) {
                                Origin::Indexed { root, soffset, address, offset, .. } => {
                                    format!("indexed {root:?} soffset {soffset:?} address {} at {offset}", address.is_some())
                                }
                                Origin::Followed { loads, .. } => format!("followed {} loads", loads.len()),
                                Origin::Other(s) => format!("other {s}"),
                            };
                            format!("other {s}; word 3 alone: {w3}")
                        }
                    };
                    *kinds.entry(format!("{} {kind}", inst.op.name())).or_insert(0) += 1;
                }
            }
            for (k, n) in kinds {
                println!("  origin {n} x {k}");
            }
        }
        if let Ok(range) = std::env::var("XSEMU_SIZE_CFG") {
            let r: Vec<u32> = range.split(',').filter_map(|x| x.parse().ok()).collect();
            if let Ok(p) = xsemu_shader::ir::Program::build(&native.code, native.stage, native.wave) {
                println!("  loops: {:?}", p.loops().iter().map(|(h, b)| (*h, p.blocks[*h as usize].at, b.clone())).collect::<Vec<_>>());
                for (k, b) in p.blocks.iter().enumerate() {
                    let end = b.at + b.insts.iter().map(|i| u32::from(i.words)).sum::<u32>();
                    if end < r[0] || b.at > r[1] {
                        continue;
                    }
                    println!("  block {k} @{} preds {:?} term {:?}", b.at, b.preds, b.term);
                    let mut at = b.at;
                    for i in &b.insts {
                        println!("    @{at} {i}");
                        at += u32::from(i.words);
                    }
                }
            }
        }
        xsemu_shader::cache::forget();
        xsemu_shader::testing::set_op_costs(true);
        let _ = xsemu_shader::testing::take_op_costs();
        let _ = xsemu_shader::testing::take_kinds();
        let _ = xsemu_shader::testing::take_instances();
        let place = &mut |_: &[u32; 4]| Some(0u32);
        let t = xsemu_shader::cache::translate(&native, None, &[], place, &super::compile_cost::known(&native));
        xsemu_shader::testing::set_op_costs(false);
        let ops = xsemu_shader::testing::take_op_costs();
        let kinds = xsemu_shader::testing::take_kinds();
        let instances = xsemu_shader::testing::take_instances();
        let Ok(t) = t else { continue };
        if let Ok(dir) = std::env::var("XSEMU_SIZE_DUMP") {
            let _ = std::fs::write(format!("{dir}/p{n}.dxil"), &t.container);
        }
        let total = |pre: bool| -> u64 {
            kinds
                .iter()
                .filter(|(k, _)| k.starts_with("pre ") == pre && !k.ends_with("phi edges") && !k.ends_with("blocks"))
                .map(|k| k.1)
                .sum()
        };
        let get = |k: &str| kinds.iter().find(|x| x.0 == k).map_or(0, |x| x.1);
        let dw = native.code.len();
        println!(
            "#{n} cs {dw} dw, {} vgprs, {} KiB DXIL, {} insts ({} before simplify), {} blocks, {} phis / {} edges, {} selects",
            native.vgprs,
            t.container.len() / 1024,
            total(false),
            total(true),
            get("blocks"),
            get("phi"),
            get("phi edges"),
            get("select")
        );
        sizes.push((t.container.len(), n));
        if t.container.len() >= big {
            let lowered: u64 = ops.iter().map(|o| o.2).sum();
            println!("  ops lowered to {lowered} insts of {} before simplify", total(true));
            let shown = if std::env::var_os("XSEMU_SIZE_ALLOPS").is_some() { usize::MAX } else { 15 };
            for (op, c, i) in ops.iter().take(shown) {
                println!("  op {op}: {c} x, {i} insts ({:.1}/op)", *i as f64 / (*c).max(1) as f64);
            }
            for (k, c) in kinds.iter().filter(|k| k.0.starts_with("post op")).take(25) {
                println!("  {k}: {c}");
            }
            for (k, c) in kinds.iter().filter(|k| !k.0.starts_with("pre ") && !k.0.starts_with("post op")).take(25) {
                println!("  kind {k}: {c}");
            }
            for (k, c) in kinds.iter().filter(|k| k.0.starts_with("pre ")).take(12) {
                println!("  kind {k}: {c}");
            }
            for (text, c) in instances.iter().take(60) {
                println!("  inst {c}: {text}");
            }
        }
    }
    sizes.sort();
    let all: usize = sizes.iter().map(|s| s.0).sum();
    println!("{} programs, {} MiB DXIL; biggest: {:?}", sizes.len(), all >> 20, sizes.iter().rev().take(12).collect::<Vec<_>>());
}
