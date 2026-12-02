//! The shader translator checked by running what it writes: every case of `xsemu_shader::testing::suite` (hand-written
//! programs and generated ones, 32-lane and 64-lane in halves and in pairs) translated with the test dump, dispatched on
//! WARP, and its registers compared with the reference interpreter's. Without WARP at shader model 6.6 with 32-lane
//! waves, or without `dxil.dll`, it prints SKIPPED, unless `XSEMU_REQUIRE_WARP` is set (CI sets it).
#![cfg(windows)]

use std::collections::BTreeMap;

use xsemu_gpu::dispatch::Warp;
use xsemu_shader::testing::{Case, suite};

fn differs(warp: &Warp, case: &Case) -> Result<bool, String> {
    eprintln!("  bisecting: {}", case.name);
    let translated = case.translate().map_err(|e| e.to_string())?;
    let got = warp.run(&translated.container, &case.user_data, case.out_bytes(), [case.groups, 1, 1])?;
    Ok(case.check(&got).is_err())
}

/// The first instruction after which a program's prefix differs from the reference, by bisecting the places it can end.
fn first_difference(warp: &Warp, case: &Case) -> String {
    let cuts = case.cuts();
    let (mut lo, mut hi) = (0, cuts.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        match differs(warp, &case.prefix(cuts[mid].0)) {
            Ok(true) => hi = mid,
            Ok(false) => lo = mid + 1,
            Err(e) => return format!("bisecting: {e}"),
        }
    }
    match cuts.get(lo) {
        None => "the whole program differs, no prefix does".into(),
        Some((end, text)) => {
            let before = if lo > 0 { cuts[lo - 1].1.as_str() } else { "the start" };
            let detail = case.prefix(*end).translate().map_err(|e| e.to_string()).and_then(|t| {
                let got = warp.run(&t.container, &case.user_data, case.out_bytes(), [case.groups, 1, 1])?;
                Ok(case.prefix(*end).check(&got).err().unwrap_or_default())
            });
            format!("first differs after `{text}` (dword {end}; before it `{before}`): {}", detail.unwrap_or_else(|e| e))
        }
    }
}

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
        eprintln!("{} ({layout})", case.name);
        let translated = case.translate().unwrap_or_else(|e| panic!("{}: {e}", case.name));
        let verdict =
            warp.run(&translated.container, &case.user_data, case.out_bytes(), [case.groups, 1, 1]).and_then(|got| case.check(&got));
        let count = ran.entry(layout).or_default();
        count.0 += 1;
        if let Err(e) = verdict {
            count.1 += 1;
            failures.push(format!("{e}\n  {}", first_difference(warp, &case)));
        }
    }
    for (layout, (n, failed)) in &ran {
        eprintln!("dispatch on WARP: {layout}: {n} programs, {failed} differ from the reference");
    }
    assert!(failures.is_empty(), "{} programs differ from the reference:\n{}", failures.len(), failures.join("\n"));
}
