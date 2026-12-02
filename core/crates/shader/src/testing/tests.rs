use super::*;
use crate::dxil::tests::dxv;

fn dump_of(case: &Case, group: u32, thread: u32) -> Vec<u32> {
    let all = case.reference().unwrap();
    let per = case.dump.len();
    let at = (group * case.threads + thread) as usize * per;
    all[at..at + per].iter().map(|v| v.expect("every register the cases check is written")).collect()
}

#[test]
fn the_reference_reads_the_first_lane_as_the_hardware_does() {
    let case = cases().into_iter().find(|c| c.name == "readfirstlane-exec").unwrap();
    for g in 0..case.groups {
        for t in [0, 17, 63, 64, 100] {
            let w = 1000 + t / 64 * 64;
            assert_eq!(dump_of(&case, g, t), vec![w + 32, w + 56, w + 4, w, w + 31, w], "group {g} thread {t}");
        }
    }
}

#[test]
fn the_reference_reads_and_writes_lanes_across_halves() {
    let case = cases().into_iter().find(|c| c.name == "lanes-across-halves").unwrap();
    let v1 = |t: u32| t.wrapping_mul(0x9E37_79B9);
    for t in 0..64 {
        let d = dump_of(&case, 1, t);
        let written = match t {
            3 => v1(37),
            40 => v1(5),
            _ => t,
        };
        assert_eq!(d[0], written, "thread {t}");
        assert_eq!(d[1], v1(37));
        assert_eq!(d[2], v1(50));
        let below = (0..t).filter(|&l| v1(l) > 0x8000_0000).count() as u32;
        assert_eq!(d[3], below, "thread {t}");
    }
}

#[test]
fn the_reference_starts_partial_waves_without_the_missing_threads() {
    for case in cases().into_iter().filter(|c| c.name.starts_with("partial")) {
        let lanes = if case.wave == Wave::W64 { 64 } else { 32 };
        for t in 0..case.threads {
            let wave_threads = (case.threads - t / lanes * lanes).min(lanes);
            assert_eq!(dump_of(&case, 1, t), vec![wave_threads, t % lanes, 1 + t], "{} {t}", case.name);
        }
    }
}

/// Every case of the suite runs in the reference, translates, passes the validator where one is set up, and takes the
/// layout its kind is for.
#[test]
fn every_case_translates_in_its_layout() {
    let mut layouts = std::collections::BTreeMap::new();
    for case in suite() {
        case.reference().unwrap_or_else(|e| panic!("{}: {e}", case.name));
        let t = case.translate().unwrap_or_else(|e| panic!("{}: {e}", case.name));
        if let Some(verdict) = dxv(&case.name, &t.container) {
            assert_eq!(verdict, Ok(()), "{}", case.name);
        }
        let layout = case.layout().unwrap();
        let want = match (case.wave, case.name.starts_with("lane-local")) {
            (Wave::W32, _) => vec![Layout::Wave32],
            (Wave::W64, true) => vec![Layout::Halves],
            (Wave::W64, false) => vec![Layout::Pairs, Layout::Halves],
        };
        let program = Program::build(&case.code, crate::container::HwStage::Cs, case.wave).unwrap();
        assert!(want.contains(&layout), "{}: {layout:?} {:?}", case.name, crate::ir::halves::cross_half(&program).first());
        *layouts.entry(format!("{layout:?}")).or_insert(0) += 1;
    }
    eprintln!("{layouts:?}");
    assert!(layouts.get("Pairs").copied().unwrap_or(0) >= 20, "{layouts:?}");
}

/// The places a program can end early are many, and each prefix runs in the reference and translates.
#[test]
fn prefixes_run_and_translate() {
    for case in suite().into_iter().filter(|c| c.name.ends_with("-3")) {
        let cuts = case.cuts();
        assert!(cuts.len() > 20, "{}: {}", case.name, cuts.len());
        for (end, text) in cuts {
            let p = case.prefix(end);
            p.reference().unwrap_or_else(|e| panic!("{} after {text}: {e}", p.name));
            p.translate().unwrap_or_else(|e| panic!("{} after {text}: {e}", p.name));
        }
    }
}
