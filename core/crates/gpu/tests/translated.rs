//! The shader translator checked by running what it writes: every case of `xsemu_shader::testing::suite` (hand-written
//! programs and generated ones, 32-lane and 64-lane in halves and in pairs, and pixel programs drawn over a row of
//! pixels) translated with the test dump, dispatched or drawn on WARP, and its registers, and a pixel program's render
//! targets, compared with the reference interpreter's. Without WARP at shader model 6.6 with 32-lane
//! waves, or without `dxil.dll`, it prints SKIPPED, unless `XSEMU_REQUIRE_WARP` is set (CI sets it). With
//! `XSEMU_DISPATCH_HARDWARE` set it runs on the first hardware adapter instead (`dispatch::hardware`), by hand.
//! WARP on a host with AVX-512 skips the lane-permute cases (`avx512_warp_skips`), with `XSEMU_REQUIRE_WARP` too: WARP runs
//! there and every other case is checked, and the summary counts the skipped ones. A case whose translation needs more
//! than the device has (a later shader model, or advanced texture operations for `SampleCmpLevel`: `Warp::lacks`) is
//! skipped and counted the same way, in every stage.
#![cfg(windows)]

use std::collections::BTreeMap;

use xsemu_gpu::dispatch::{Bound, Drawn, IMAGES, Image, Targets, TitleMemory, Warp};
use xsemu_shader::container::HwStage;
use xsemu_shader::testing::{Case, IMAGE_TABLE, draw, suite};
use xsemu_shader::translate::{PIXEL_DUMP_WIDTH, Translated, translate_dumping_known};

/// Runs `container` with the case's user data and title memory, and returns the dump, the memory after it and a pixel
/// program's render targets.
fn run(warp: &Warp, translated: &Translated, case: &Case) -> Result<Drawn, String> {
    let container = &translated.container[..];
    let memory: Vec<_> = case.memory.iter().map(|(address, bytes)| TitleMemory { address: *address, bytes }).collect();
    let images: Vec<Image> = case
        .images
        .iter()
        .map(|i| {
            let (row_pitch, slice_pitch) = i.pitches();
            let format = dxgi(i.format);
            let (dim, size, texel_bytes, address, written) = (i.dim, i.size, i.texel_bytes(), i.address, i.written);
            Image { format, dim, size, texel_bytes, address, row_pitch, slice_pitch, written }
        })
        .collect();
    let remap: Vec<u32> = (0..images.len() as u32).map(|i| IMAGES + i).collect();
    let mut bound = Bound { remap: &remap, images: &images, samplers: &translated.samplers, ..Bound::default() };
    bound.tables[0] = 0;
    let vertex_buffers = case.vertex_buffers();
    let bound = if images.is_empty() { Bound::default() } else { bound };
    let known_runs = case.known_runs();
    let bound = Bound { vertex_buffers: &vertex_buffers, known_runs: &known_runs, ..bound };
    match case.stage() {
        HwStage::Ps => {
            let attributes = case.pixel.as_ref().map(|p| p.attributes.clone()).unwrap_or_default();
            let rect = case.pixel.as_ref().is_some_and(|p| p.rect);
            let vertex = match case.translate_vertex() {
                Some(vs) => vs.map_err(|e| format!("the console vertex program: {e}"))?.container,
                None if rect => draw::cover_at(&draw::RECT, &attributes),
                None => draw::cover(&attributes),
            };
            let geometry = rect.then(|| xsemu_shader::translate::rect_gs(&vertex)).transpose()?;
            let (colour, depth) = case.targets();
            let targets = Targets { colour, depth, clear_colour: draw::CLEAR_COLOUR, clear_depth: draw::CLEAR_DEPTH };
            let size = [PIXEL_DUMP_WIDTH, 1];
            warp.draw_bound(&vertex, geometry.as_deref(), container, &case.b0(), &memory, bound, case.out_bytes(), size, targets)
        }
        _ => warp.run_bound(container, &case.b0(), &memory, bound, case.out_bytes(), [case.groups, 1, 1]).map(|(dump, ranges)| Drawn {
            dump,
            ranges,
            targets: Vec::new(),
        }),
    }
}

/// The typed DXGI format of each GFX10 format the image cases use.
fn dxgi(gfx10: u32) -> u32 {
    match gfx10 {
        7 => 56,
        20 => 42,
        21 => 43,
        22 => 41,
        56 => 28,
        60 => 30,
        64 => 16,
        71 => 10,
        75 => 3,
        _ => panic!("no DXGI format for the image cases' format {gfx10}"),
    }
}

fn differs(warp: &Warp, case: &Case) -> Result<bool, String> {
    eprintln!("  bisecting: {}", case.name);
    let translated = case.translate().map_err(|e| e.to_string())?;
    let got = run(warp, &translated, case)?;
    Ok(case.check(&got.dump, &got.ranges, &got.targets).is_err())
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
            let prefix = case.prefix(*end);
            let detail = prefix.translate().map_err(|e| e.to_string()).and_then(|t| {
                let got = run(warp, &t, &prefix)?;
                Ok(prefix.check(&got.dump, &got.ranges, &got.targets).err().unwrap_or_default())
            });
            format!("first differs after `{text}` (dword {end}; before it `{before}`): {}", detail.unwrap_or_else(|e| e))
        }
    }
}

/// Whether WARP on this host skips `case`: WARP removes its device when it runs the lane-permute programs on hosts with
/// AVX-512 (CI's AMD family 25 model 17 twice and Intel family 6 model 207 once, every other case passing there), while
/// they match the reference on WARP without AVX-512 (CI's AMD family 25 model 1, a Zen 3 PC) and on an RTX 3080.
fn avx512_warp_skips(case: &str) -> bool {
    case.starts_with("lane-permutes-") && std::arch::is_x86_feature_detected!("avx512f")
}

#[test]
fn translated_programs_compute_what_the_reference_does() {
    let device =
        if std::env::var_os("XSEMU_DISPATCH_HARDWARE").is_some() { xsemu_gpu::dispatch::hardware() } else { xsemu_gpu::dispatch::warp() };
    eprintln!("device: {}", device.as_ref().map_or("none", |d| d.caps.adapter.as_str()));
    eprintln!("cpu: {}", std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_default());
    let warp = match device {
        Ok(warp) => warp,
        Err(e) if std::env::var_os("XSEMU_REQUIRE_WARP").is_none() => {
            eprintln!("SKIPPED: {e}");
            return;
        }
        Err(e) => panic!("XSEMU_REQUIRE_WARP is set: {e}"),
    };
    // WARP's perspective-correct SV_Barycentrics come out as b_k / sum(b_j / w_j), without the 1 / w_k of their own
    // vertex (they don't sum to 1), so they're checked against the triangle's only on hardware.
    let on_warp = !warp.caps.warp.as_os_str().is_empty();
    let perspective = !on_warp;
    if !perspective {
        eprintln!("perspective barycentrics aren't checked on WARP");
    }
    let mut ran = BTreeMap::<String, (u32, u32)>::new();
    let mut failures = Vec::new();
    let (mut with_memory, mut with_targets, mut skipped) = (0, 0, 0);
    for case in suite() {
        if on_warp && avx512_warp_skips(&case.name) {
            eprintln!("{}: skipped: WARP removes its device on it with AVX-512", case.name);
            skipped += 1;
            continue;
        }
        let layout = case.layout().expect("every case goes into blocks");
        let layout = if case.pixel.is_some() { format!("pixel {layout:?}") } else { format!("{layout:?}") };
        eprintln!("{} ({layout})", case.name);
        let translated = case.translate().unwrap_or_else(|e| panic!("{}: {e}", case.name));
        if let Some(why) = warp.lacks(&translated.container) {
            eprintln!("{}: skipped: {why}", case.name);
            skipped += 1;
            continue;
        }
        // The pixels' system values are the host's before the first instruction, so there's nothing to bisect.
        let verdict = run(warp, &translated, &case).and_then(|got| {
            case.check_inputs(&got.dump, perspective).map_err(|e| format!("{e}\n  the system values the host gave"))?;
            case.check(&got.dump, &got.ranges, &got.targets).map_err(|e| format!("{e}\n  {}", first_difference(warp, &case)))
        });
        if !case.memory.is_empty() {
            with_memory += 1;
        }
        if case.targets() != (0, false) {
            with_targets += 1;
        }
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
    eprintln!("dispatch on WARP: {skipped} programs skipped on this host");
    eprintln!("dispatch on WARP: {with_memory} programs read title memory");
    eprintln!("dispatch on WARP: {with_targets} pixel programs draw to render targets");
    assert!(with_memory > 0, "no case reads title memory");
    assert!(with_targets > 0, "no case draws to render targets");
    assert!(failures.is_empty(), "{} programs differ from the reference:\n{}", failures.len(), failures.join("\n"));
}

/// A V# read from a volatile table is guarded (`Known::buffer_guarded`): built for the words the table holds, the
/// program computes what the reference does; built for a word 3 the table no longer holds, it reaches nothing through
/// those V#s, as the reference does with their ranges empty.
#[test]
fn guarded_words_compute_what_the_reference_does_and_stale_ones_reach_nothing() {
    let warp = match xsemu_gpu::dispatch::warp() {
        Ok(warp) => warp,
        Err(e) if std::env::var_os("XSEMU_REQUIRE_WARP").is_none() => {
            eprintln!("SKIPPED: {e}");
            return;
        }
        Err(e) => panic!("XSEMU_REQUIRE_WARP is set: {e}"),
    };
    let cases: Vec<Case> = suite().into_iter().filter(|c| c.name.starts_with("formats-from-a-table-")).collect();
    assert!(!cases.is_empty());
    for case in cases {
        let native = case.native();
        let guarded = |known: xsemu_shader::translate::Known| xsemu_shader::translate::Known {
            buffer_guarded: known.buffer_word3.iter().map(|&(p, _)| p).collect(),
            buffer_runs: Vec::new(),
            ..known
        };
        let fresh = guarded(case.known(&native));
        assert!(!fresh.buffer_guarded.is_empty(), "{}", case.name);
        let translated = translate_dumping_known(&native, &case.dump, &fresh).unwrap();
        let got = run(warp, &translated, &case).unwrap();
        case.check(&got.dump, &got.ranges, &got.targets).unwrap_or_else(|e| panic!("fresh words: {e}"));

        let table = case.memory.iter().position(|(at, _)| *at == IMAGE_TABLE).expect("the case's table");
        let mut stale = case.clone();
        for (place, _) in &fresh.buffer_word3 {
            let at = place.offset as usize;
            let bytes = &mut stale.memory[table].1;
            bytes[at + 8..at + 12].copy_from_slice(&0u32.to_le_bytes());
            let word3 = u32::from_le_bytes(bytes[at + 12..at + 16].try_into().unwrap()) ^ 1;
            bytes[at + 12..at + 16].copy_from_slice(&word3.to_le_bytes());
        }
        let translated = translate_dumping_known(&native, &case.dump, &guarded(stale.known(&native))).unwrap();
        let mut got = run(warp, &translated, &case).unwrap();
        got.ranges[table] = stale.memory[table].1.clone();
        stale.check(&got.dump, &got.ranges, &got.targets).unwrap_or_else(|e| panic!("stale words: {e}"));
    }
}

/// Each T# at a fixed place taken as of the number class its format has (`Known::image_classes`, as a bind reads it),
/// checked as it runs or not: every image case computes what the reference does.
#[test]
fn images_of_a_known_class_compute_what_the_reference_does() {
    let warp = match xsemu_gpu::dispatch::warp() {
        Ok(warp) => warp,
        Err(e) if std::env::var_os("XSEMU_REQUIRE_WARP").is_none() => {
            eprintln!("SKIPPED: {e}");
            return;
        }
        Err(e) => panic!("XSEMU_REQUIRE_WARP is set: {e}"),
    };
    let (mut classed, mut failures) = (0, Vec::new());
    for case in suite().into_iter().filter(|c| c.name.starts_with("image-") && c.pixel.is_none()) {
        if avx512_warp_skips(&case.name) {
            continue;
        }
        let native = case.native();
        let Some((_, table)) = case.memory.iter().find(|(at, _)| *at == IMAGE_TABLE) else { continue };
        let class = |&(k, offset): &(u32, i64)| {
            let at = usize::try_from(offset).ok().filter(|_| k == 0)? + 4;
            let word1 = u32::from_le_bytes(table.get(at..at + 4)?.try_into().ok()?);
            Some(((k, offset), xsemu_shader::translate::image_class(word1 >> 20 & 0x1FF)))
        };
        let image_classes: Vec<_> = xsemu_shader::translate::image_places(&native).iter().filter_map(class).collect();
        if image_classes.is_empty() {
            continue;
        }
        classed += 1;
        for guarded in [false, true] {
            let image_guarded = if guarded { image_classes.iter().map(|&(p, _)| p).collect() } else { Vec::new() };
            let known = xsemu_shader::translate::Known { image_classes: image_classes.clone(), image_guarded, ..case.known(&native) };
            let translated = translate_dumping_known(&native, &case.dump, &known).unwrap_or_else(|e| panic!("{}: {e}", case.name));
            if warp.lacks(&translated.container).is_some() {
                continue;
            }
            if let Err(e) = run(warp, &translated, &case).and_then(|got| case.check(&got.dump, &got.ranges, &got.targets)) {
                failures.push(format!("{} (guarded: {guarded}): {e}", case.name));
            }
        }
    }
    eprintln!("{classed} image cases with known classes");
    assert!(classed > 0);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
