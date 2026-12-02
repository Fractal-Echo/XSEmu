//! The shader translator checked by running what it writes: every case of `xsemu_shader::testing::suite` (hand-written
//! programs and generated ones, 32-lane and 64-lane in halves and in pairs) translated with the test dump, dispatched on
//! WARP, and its registers compared with the reference interpreter's. Without WARP at shader model 6.6 with 32-lane
//! waves, or without `dxil.dll`, it prints SKIPPED, unless `XSEMU_REQUIRE_WARP` is set (CI sets it).
#![cfg(windows)]

use std::collections::BTreeMap;

use xsemu_shader::testing::suite;

#[test]
fn translated_programs_compute_what_the_reference_does() {
    let warp = match xsemu_gpu::dispatch::warp() {
        Ok(warp) => warp,
        Err(e) if std::env::var_os("XSEMU_REQUIRE_WARP").is_none() => {
            eprintln!("SKIPPED: {e}");
            return;
        }
        Err(e) => panic!("XSEMU_REQUIRE_WARP is set: {e}"),
    };
    let mut ran = BTreeMap::<String, (u32, u32)>::new();
    let mut failures = Vec::new();
    for case in suite() {
        let layout = format!("{:?}", case.layout().expect("every case goes into blocks"));
        let translated = case.translate().unwrap_or_else(|e| panic!("{}: {e}", case.name));
        let verdict =
            warp.run(&translated.container, &case.user_data, case.out_bytes(), [case.groups, 1, 1]).and_then(|got| case.check(&got));
        let count = ran.entry(layout).or_default();
        count.0 += 1;
        if let Err(e) = verdict {
            count.1 += 1;
            failures.push(e);
        }
    }
    for (layout, (n, failed)) in &ran {
        eprintln!("dispatch on WARP: {layout}: {n} programs, {failed} differ from the reference");
    }
    assert!(failures.is_empty(), "{} programs differ from the reference:\n{}", failures.len(), failures.join("\n"));
}
