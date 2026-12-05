use super::*;
use crate::dxil::tests::dxv;

fn dump_of(case: &Case, group: u32, thread: u32) -> Vec<u32> {
    let all = case.reference().unwrap().dump;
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

#[test]
fn the_reference_runs_a_whole_wave_section_in_the_lanes_past_the_group() {
    for case in cases().into_iter().filter(|c| c.name.starts_with("section-partial")) {
        for t in 0..case.threads {
            let v3 = match t {
                _ if t % 16 == 15 => 0,
                _ if t + 1 >= case.threads => 0xDEAD,
                _ => t + 2,
            };
            assert_eq!(dump_of(&case, 1, t), vec![t + 1, v3, v3.wrapping_add(t + 1)], "{} {t}", case.name);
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
        if let Some(t) = case.translate_vertex() {
            let t = t.unwrap_or_else(|e| panic!("{} vs: {e}", case.name));
            if let Some(verdict) = dxv(&format!("{}-vs", case.name), &t.container) {
                assert_eq!(verdict, Ok(()), "{} vs", case.name);
            }
        }
        let layout = case.layout().unwrap();
        let want = match (case.wave, case.name.starts_with("lane-local")) {
            (Wave::W64, _) if case.pixel.is_some() => vec![Layout::Lower],
            (Wave::W32, _) => vec![Layout::Wave32],
            (Wave::W64, true) => vec![Layout::Halves],
            (Wave::W64, false) => vec![Layout::Pairs, Layout::Halves],
        };
        let program = Program::build(&case.code, case.stage(), case.wave).unwrap();
        assert!(want.contains(&layout), "{}: {layout:?} {:?}", case.name, crate::ir::halves::cross_half(&program).first());
        *layouts.entry(format!("{layout:?}")).or_insert(0) += 1;
    }
    eprintln!("{layouts:?}");
    assert!(layouts.get("Pairs").copied().unwrap_or(0) >= 20, "{layouts:?}");
    assert!(layouts.get("Lower").copied().unwrap_or(0) >= 8, "{layouts:?}");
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

#[test]
fn the_reference_reads_title_memory_as_the_console_does() {
    let case = cases().into_iter().find(|c| c.name == "scalar-loads-32").unwrap();
    let d = dump_of(&case, 0, 5);
    let a = |j: u32| 0xA000_0000 + j;
    let b = |j: u32| 0xB000_0000 + j;
    let x16: Vec<u32> = (8..24).map(a).collect();
    assert_eq!(&d[..16], &x16[..], "x16 across a 64 KiB page");
    assert_eq!(&d[16..20], &[b(4), b(5), b(6), b(7)], "x4 across 4 GiB");
    assert_eq!(d[20], a(15), "an SGPR offset");
    assert_eq!(&d[21..29], &[a(4), a(5), a(6), a(7), a(8), a(9), 0, 0], "a V# of 40 bytes");
    assert_eq!(d[29], a(9));
    assert_eq!(&d[30..34], &[a(4), a(5), 0, 0], "a V# of 3 records of 8 bytes");
    assert_eq!(&d[34..38], &[0, 0, 0, 0], "unmapped, and past 2^47");
}

#[test]
fn the_reference_reads_images_at_their_texels_and_nothing_outside() {
    let case = cases().into_iter().find(|c| c.name == "image-loads-W32").unwrap();
    let byte = texel_byte;
    let d = dump_of(&case, 0, 9);
    let unorm: Vec<u32> = (260..264).map(|b| (f32::from(byte(0, b)) / 255.0).to_bits()).collect();
    assert_eq!(&d[..4], &unorm[..], "RGBA8 UNORM at (1, 1): row 1 starts 256 bytes in");
    assert_eq!(d[4], u32::from_le_bytes([260, 261, 262, 263].map(|b| byte(1, b))), "R32 UINT at (1, 1, layer 0)");
    assert_eq!(d[5], 1, "a UINT format's missing alpha");
    assert_eq!(d[14], d[0], "mip 0 through image_load_mip");
    let outside = dump_of(&case, 0, 13);
    assert_eq!(&outside[..4], &[0; 4], "x 5 is past a width of 5");
    assert_eq!(outside[5], 1, "outside, a missing alpha still reads 1");
    let next_mip = dump_of(&case, 0, 17);
    assert_eq!(next_mip[14], 0, "mip 1 of a one-mip image");
}

/// The compared samples beside a store in the reference, by the one lane that runs them: each texel compared and then
/// weighted (bilinear off the texels' centres, so each weight shows), a border's red compared, and a UNORM image's
/// reference clamped to [0, 1] and compared as the format's integers; then, in every lane, a UNORM image's read view
/// compared likewise by a sample and a gather.
#[test]
fn the_reference_compares_each_texel_before_it_filters() {
    for case in cases().into_iter().filter(|c| c.name.starts_with("image-samples-beside-stores")) {
        let lane = |t: u32| {
            let d = dump_of(&case, 0, t);
            d[d.len() - 19..].iter().map(|&v| f32::from_bits(v)).collect::<Vec<f32>>()
        };
        let want = [0.3, 0.79, 1.0, 1.0, 1.0, 1.0, 1.0, 0.91, 0.3];
        let read = [1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0];
        let got = lane(0);
        for (k, want) in want.into_iter().chain(read).enumerate() {
            assert!((got[k] - want).abs() < 1e-6, "{} v{}: {} for {want}", case.name, 100 + k, got[k]);
        }
        assert_eq!(lane(5)[9..], read, "{}", case.name);
    }
}

#[test]
fn the_reference_reads_constants_after_the_code_through_its_address() {
    for case in cases().into_iter().filter(|c| c.name.starts_with("getpc")) {
        let d = dump_of(&case, 0, 3);
        let data = CODE_ADDRESS + 4 * (case.code.len() as u64 - 2);
        assert!(data >> 32 > CODE_ADDRESS >> 32, "the constants sit past a 4 GiB boundary");
        assert_eq!(d, [0x1234_5678, 0x9ABC_DEF0, data as u32, (data >> 32) as u32], "{}", case.name);
    }
}

#[test]
fn the_reference_bounds_buffer_loads_as_the_hardware_does() {
    let case = cases().into_iter().find(|c| c.name == "vector-loads-32").unwrap();
    let a = |j: u32| 0xA000_0000 + j;
    let lane = |t: u32| dump_of(&case, 0, t);
    let (v10, v30, v31, v32) = (0, 20, 21, 22);
    assert_eq!(lane(2)[v10], a(2), "raw, in range");
    assert_eq!(lane(50)[v10], 0, "raw, past 200 bytes");
    assert_eq!(lane(2)[v31], a(8), "raw with a stride: the index moves the address and isn't checked");
    assert_eq!([lane(0)[v32], lane(1)[v32], lane(2)[v32]], [a(2), a(3), 0], "raw: the SGPR offset counts against the records");
    assert_eq!([lane(0)[v30], lane(1)[v30]], [a(0), 7], "a disabled lane keeps its value");
}

#[test]
fn the_reference_stores_as_the_console_does() {
    let case = cases().into_iter().find(|c| c.name == "stores-64").unwrap();
    let ran = case.reference().unwrap();
    let words = |bytes: &[u8]| bytes.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect::<Vec<u32>>();
    let (m, m4) = (words(&ran.memory[0]), words(&ran.memory[1]));
    let a = |j: u32| 0xA000_0000 + j;
    for t in 0..64u32 {
        let j = t as usize;
        assert_eq!(m[j], 3 * t + 1, "a store");
        assert_eq!([m[64 + 2 * j], m[65 + 2 * j]], [3 * t + 1, !t], "an x2 store across a page");
        assert_eq!(m[192 + j], t * 0x0101_0101, "umin");
        assert_eq!(m[256 + j], if t % 2 == 1 { t + 7 } else { a(256 + t) }, "cmpswap, won by odd lanes");
        let dump = dump_of(&case, 0, t);
        assert_eq!(dump, vec![a(192 + t), a(256 + t), 3 * t + 1], "atomics with GLC return the old value; a load sees the store");
    }
    assert_eq!(m[320], a(320) + (1..=64).sum::<u32>(), "atomic adds from every lane");
    assert_eq!(&m[324..328], &[1, 4, a(326), a(327)], "stores past the V#'s range are dropped");
    assert_eq!(m[400], a(400) - 64, "atomic subs from every lane");
    let want: Vec<u32> = (0..4).flat_map(|t| [t, t + 100, 0xDEAD_BEEF, !t]).collect();
    assert_eq!(m4, want, "x4 stores across 4 GiB under a partial EXEC");
}

#[test]
fn the_reference_counts_a_waves_lanes_into_an_lds_dword_once() {
    for case in cases().into_iter().filter(|c| c.name.starts_with("counter-lds-")) {
        let lanes = case.wave.lanes();
        let sparse = lanes / 2;
        let low16 = 16 * (lanes / 32);
        for g in 0..case.groups {
            for t in 0..lanes {
                let d = dump_of(&case, g, t);
                let first = if t % 8 < 4 { 1000 } else { 7 };
                let consumed = if t % 32 < 16 { 1000 + sparse + lanes } else { 7 };
                let want = [first, 1000 + sparse, consumed, 0, 1000 + sparse + lanes - low16];
                assert_eq!(d, want, "{} group {g} thread {t}", case.name);
            }
        }
    }
}

#[test]
fn the_reference_packs_two_16_bit_results_from_32_bit_sources() {
    let case = cases().into_iter().find(|c| c.name == "pack16-32").unwrap();
    for t in [0u32, 1, 5, 17, 31, 40, 63] {
        let (x, y) = (t.wrapping_mul(0x9E37_79B9), t.wrapping_mul(0x85EB_CA6B));
        let a = t as f32 * 0.05 - 1.5;
        let b = 1.5 - a;
        let (p, q) = ((t << 10).wrapping_sub(32000), 40000u32.wrapping_sub((t << 10).wrapping_sub(32000)));
        let norm = |f: f32, signed: bool| {
            let (lo, scale) = if signed { (-1.0, 32767.0) } else { (0.0, 65535.0) };
            let f = if f.is_nan() { lo } else { f.clamp(lo, 1.0) };
            (f * scale).round_ties_even() as i32 as u32 & 0xFFFF
        };
        let pair = |lo: u32, hi: u32| lo | hi << 16;
        let sat_u = |w: u32| w.min(0xFFFF);
        let sat_i = |w: u32| (w as i32).clamp(-0x8000, 0x7FFF) as u32 & 0xFFFF;
        let (fx, fy) = (f32::from_bits(x), f32::from_bits(y));
        let want = [
            pair(norm(fx, true), norm(fy, true)),
            pair(norm(fx, false), norm(fy, false)),
            pair(norm(a, true), norm(b, true)),
            pair(norm(a, false), norm(b, false)),
            pair(sat_u(x), sat_u(y)),
            pair(sat_i(x), sat_i(y)),
            pair(sat_u(p), sat_u(q)),
            pair(sat_i(p), sat_i(q)),
        ];
        assert_eq!(dump_of(&case, 0, t), want, "thread {t}");
    }
}

#[test]
fn the_reference_saturates_32_bit_adds_and_subtractions_with_clamp() {
    let case = cases().into_iter().find(|c| c.name == "int32-clamped-32").unwrap();
    let mut saturated = 0;
    for t in 0..64u32 {
        let (x, y) = (t.wrapping_mul(0x9E37_79B9), t.wrapping_mul(0x85EB_CA6B));
        let (i, j) = (x as i32, y as i32);
        let want = [
            x.saturating_add(y),
            i.saturating_add(j) as u32,
            x.saturating_sub(y),
            i.saturating_sub(j) as u32,
            y.saturating_sub(x),
            x.wrapping_add(y),
        ];
        assert_eq!(dump_of(&case, 0, t), want, "thread {t}");
        saturated += usize::from(x.checked_add(y).is_none()) + usize::from(i.checked_sub(j).is_none());
    }
    assert!(saturated > 8, "the hashed lanes saturate often enough to check it");
}

#[test]
fn the_reference_takes_16_bit_halves_and_keeps_the_other_half() {
    let case = cases().into_iter().find(|c| c.name == "int16-32").unwrap();
    for t in [0u32, 1, 5, 17, 31, 40, 63] {
        let (x, y, z) = (t.wrapping_mul(0x9E37_79B9), t.wrapping_mul(0x85EB_CA6B), t.wrapping_mul(0xC2B2_AE35));
        let (lo, hi) = (|w: u32| w & 0xFFFF, |w: u32| w >> 16);
        let s16 = |w: u32| i32::from(w as u16 as i16);
        let d = dump_of(&case, 0, t);
        assert_eq!(d[0], z & 0xFFFF_0000 | (lo(x) + lo(y)) & 0xFFFF, "a wrapping add into the low half");
        assert_eq!(d[1], z & 0xFFFF_0000 | (lo(x) + lo(y)).min(0xFFFF), "an unsigned add clamped");
        assert_eq!(
            d[2],
            z & 0xFFFF | ((s16(hi(x)) + s16(hi(y))).clamp(-0x8000, 0x7FFF) as u32 & 0xFFFF) << 16,
            "a signed add of high halves into the high half"
        );
        assert_eq!(d[3], z & 0xFFFF_0000 | (hi(x) as i32 - lo(y) as i32).max(0) as u32, "an unsigned subtraction clamped at 0");
        assert_eq!(d[8], z & 0xFFFF_0000 | hi(x) >> 3, "a shift of the high half by 19 & 15");
        assert_eq!(d[23], (hi(x) * hi(y)).wrapping_add(z), "v_mad_u32_u16 writes 32 bits");
        assert_eq!(d[25], (hi(x).abs_diff(hi(y)) + lo(x).abs_diff(lo(y))).wrapping_add(z), "v_sad_u16 sums both halves");
        let byte = |w: u32, k: u32| (w >> (8 * k)) & 0xFF;
        let sad8 = |a: u32, b: u32| (0..4).map(|k| byte(a, k).abs_diff(byte(b, k))).sum::<u32>();
        assert_eq!(d[26], sad8(x, 5).wrapping_add(u32::MAX), "v_sad_u8 with inline constants");
        assert_eq!(d[27], (sad8(x, y) << 16).wrapping_add(z), "v_sad_hi_u8");
        assert_eq!(d[14], z & 0xFFFF_0000 | lo(x).min(hi(0xC000_0000)), "an integer operation reads an inline float as its fp32 bits");
        let (cmp_vcc, kept) = (d[29], d[28]);
        assert_eq!(cmp_vcc, if t & 3 == 1 { 9 } else { 0 }, "v_cmp_eq_u16 into VCC");
        assert_eq!(kept, if t & 3 != 2 { 7 } else { z }, "v_cmpx_ne_u16 into EXEC");
        assert_eq!(d[30], u32::from(s16(hi(x)) < s16(hi(y))), "v_cmp_lt_i16 of the high halves into an SGPR pair");
        assert_eq!(d[31], u32::from(lo(x) >= 0x7000), "v_cmp_ge_u16 against a literal");
    }
}

#[test]
fn the_reference_takes_packed_halves_by_opsel_and_opsel_hi() {
    use super::half_float::{narrow, saturate, widen};
    let case = cases().into_iter().find(|c| c.name == "packed-32").unwrap();
    for t in [0u32, 1, 5, 17, 31, 40, 63] {
        let [x, y, z] = [0x9E37_79B9u32, 0x85EB_CA6B, 0xC2B2_AE35].map(|k| t.wrapping_mul(k) & 0xFBFF_FBFF);
        let (lo, hi) = (|w: u32| w & 0xFFFF, |w: u32| w >> 16);
        let s16 = |w: u32| i32::from(w as u16 as i16);
        let h = |w: u32| widen(w as u16);
        let d = dump_of(&case, 0, t);
        assert_eq!(d[12], (lo(x) + lo(y)) & 0xFFFF | ((hi(x) + hi(y)) & 0xFFFF) << 16, "wrapping adds of each half");
        assert_eq!(d[13], (hi(x) + lo(y)).min(0xFFFF) | (lo(x) + hi(y)).min(0xFFFF) << 16, "crossed halves, clamped");
        assert_eq!(
            d[17],
            (s16(lo(x)) + 3) as u32 & 0xFFFF | ((s16(hi(x)) + 1) as u32 & 0xFFFF) << 16,
            "an inline integer is sign-extended to 32 bits, so its high half is -1"
        );
        assert_eq!(d[19], ((hi(x) * 0x4000) & 0xFFFF) << 16, "an integer operation reads an inline float as its fp32 bits");
        let one = narrow(saturate(f64::from(h(hi(x))) + 1.0));
        assert_eq!(d[1], u32::from(one) | u32::from(narrow(saturate(h(lo(x)).into()))) << 16, "an f16 inline float's high half is 0");
        let mix = f64::from(h(hi(x)).abs().mul_add(h(hi(y)), -h(lo(z))));
        assert_eq!(d[32], z & 0xFFFF_0000 | u32::from(narrow(mix)), "v_fma_mixlo_f16 keeps the high half");
        let w = (y as i32 as f32) * 2f32.powi(t as i32 - 40);
        let mixhi = narrow(saturate(w.mul_add(h(hi(x)), -2.0).into()));
        assert_eq!(d[33], z & 0xFFFF | u32::from(mixhi) << 16, "v_fma_mixhi_f16 on an fp32 register, a half and an fp32 constant");
        assert_eq!(d[34], h(lo(x)).mul_add(0.5, 1.0).to_bits(), "an inline float as a mix half is its f16 value, else its fp32 one");
        let mixlo = narrow(f64::from((-2f32).mul_add(h(hi(y)), -4.0)));
        assert_eq!(d[35], z & 0xFFFF_0000 | u32::from(mixlo), "v_fma_mixlo_f16 with negated and plain inline halves");
        let inv_two_pi = widen(crate::isa::InlineFloat::InvTwoPi.half_bits());
        let mixhi = narrow(f64::from(h(lo(x)).mul_add(inv_two_pi.abs(), h(lo(z)))));
        assert_eq!(d[36], z & 0xFFFF | u32::from(mixhi) << 16, "v_fma_mixhi_f16 with 1/(2 pi) as a half");
        let fmac = |a: u32, b: u32, c: u32| u32::from(narrow(f64::from(h(a).mul_add(h(b), h(c)))));
        assert_eq!(d[37], fmac(lo(x), lo(y), lo(z)) | fmac(hi(x), hi(y), hi(z)) << 16, "VOP2's v_pk_fmac_f16");
        assert_eq!(h(hi(d[38])), h(hi(z)), "v_pk_fmac_f16's inline float is 0 in the high half");
        assert_eq!([d[10], d[11]], [0x8000_8000, 0], "-0 is below +0 in packed min and max");
        assert_eq!([d[39] & 0xFFFF, d[40] & 0xFFFF, d[41] & 0xFFFF], [0x8000, 0, 0x8000], "and in min, max3 and med3");
    }
}

/// Each f16 result rounds as its mode says: toward -infinity at most to nearest even at most toward +infinity, toward
/// zero the one of those two nearer zero, an exact zero sum -0 only toward -infinity, a mix just below a half's
/// boundary below it but to nearest and upward, and the result past the branch rounds toward zero as both paths left it.
#[test]
fn the_reference_rounds_halves_by_the_fp16_rounding() {
    use crate::testing::half_float::widen;
    for case in cases().into_iter().filter(|c| c.name.starts_with("rounding-")) {
        let mut directed = 0;
        for t in 0..64 {
            let d = dump_of(&case, 0, t);
            for k in 0..ROUNDED {
                let [zero, up, down, even] = [0, 1, 2, 3].map(|m| d[m * ROUNDED + k]);
                let halves = if (9..12).contains(&k) { 2 } else { 1 };
                for h in 0..halves {
                    let h = if k == 14 { 1 } else { h };
                    let [zero, up, down, even] = [zero, up, down, even].map(|r| (r >> (16 * h)) as u16);
                    let [fz, fu, fd, fe] = [zero, up, down, even].map(widen);
                    directed += usize::from(up != down);
                    let at = format!("{} thread {t} result {k} half {h}: {zero:#06x} {up:#06x} {down:#06x} {even:#06x}", case.name);
                    assert!(fd <= fe && fe <= fu, "{at}");
                    if fz != 0.0 {
                        assert_eq!(zero, if fz > 0.0 { down } else { up }, "{at}");
                    }
                    if k == 2 || k == 11 {
                        assert_eq!([zero, up, down, even], [0, 0, 0x8000, 0], "{at}");
                    }
                    if k == 12 || k == 13 {
                        assert_eq!([zero, up, down, even], [0x77FF, 0x7800, 0x77FF, 0x7800], "{at}");
                    }
                }
            }
            assert_eq!(d[ROUNDINGS.len() * ROUNDED], d[0], "{} thread {t} past the branch", case.name);
        }
        assert!(directed > 400, "{}: {directed} results round differently up and down", case.name);
    }
}

#[test]
fn the_reference_loads_and_stores_bytes_and_shorts_as_the_console_does() {
    let case = cases().into_iter().find(|c| c.name == "sub-dword-64").unwrap();
    let ran = case.reference().unwrap();
    let byte = |i: u32| (i * 151 + 7) as u8 as u32;
    let short = |i: u32| byte(i) | byte(i + 1) << 8;
    let m = &ran.memory[0];
    for t in 0..64u32 {
        let (a, v2) = (3 * t, 0x8642_1357u32.wrapping_add(t.wrapping_mul(0x0003_0507)));
        let sext8 = |x: u32| x as u8 as i8 as i32 as u32;
        let want = vec![
            byte(a),
            sext8(byte(a)),
            short(a),
            short(a) as u16 as i16 as i32 as u32,
            v2 & 0xFFFF_0000 | short(a + 1),
            short(a + 1) << 16 | v2 & 0xFFFF,
            v2 & 0xFFFF_0000 | byte(a + 1),
            (sext8(byte(a + 1)) & 0xFFFF) << 16 | v2 & 0xFFFF,
            if a + 2 <= 100 { short(a) } else { 0 },
            if a < 100 { sext8(byte(a)) } else { 0 },
            if a + 2 <= 100 { short(a) << 16 } else { 0 } | v2 & 0xFFFF,
            v2 & 0xFFFF_0000 | if a < 100 { sext8(byte(a)) & 0xFFFF } else { 0 },
        ];
        assert_eq!(dump_of(&case, 0, t), want, "loads in lane {t}");
        let at = |i: u32| u32::from(m[i as usize]);
        assert_eq!([at(512 + a), at(513 + a)], [v2 & 0xFF, v2 >> 8 & 0xFF], "a short store");
        assert_eq!(at(704 + a), v2 >> 16 & 0xFF, "a byte store from the high half");
        assert_eq!([at(896 + a), at(897 + a)], [v2 >> 16 & 0xFF, v2 >> 24], "a short store from the high half");
        let kept = |i: u32| if a + 2 <= 100 { v2 >> (8 * (i - 1088 - a)) & 0xFF } else { byte(i) };
        assert_eq!([at(1088 + a), at(1089 + a)], [kept(1088 + a), kept(1089 + a)], "a short store, dropped past the range");
        let on = t >= 32 || 0x6DB6_DB6Du32 >> t & 1 != 0;
        assert_eq!(at(1280 + a), if on { v2 & 0xFF } else { byte(1280 + a) }, "a byte store under a partial EXEC");
        for i in [514, 705, 706, 898, 1090, 1281, 1282] {
            assert_eq!(at(i + a), byte(i + a), "bytes no store reaches keep theirs");
        }
    }
}

#[test]
fn the_reference_reads_typed_records_at_their_components_alignment() {
    let case = cases().into_iter().find(|c| c.name == "formats-picked-32").unwrap();
    let bytes = &case.memory[0].1;
    let u16_at = |at: usize| u32::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]));
    for t in [1usize, 3] {
        let d = dump_of(&case, 0, t as u32);
        assert_eq!(&d[15..17], &[u16_at(6 * t), u16_at(6 * t + 2)], "16_16_UINT records 6 bytes apart");
        let at = 10 * t + 2;
        assert_eq!(&d[17..21], &[u16_at(at), u16_at(at + 2), u16_at(at + 4), u16_at(at + 6)], "16_16_16_16_UINT 10 bytes apart");
    }
}

#[test]
fn the_reference_packs_typed_stores_and_keeps_what_they_dont_write() {
    let case = cases().into_iter().find(|c| c.name == "typed-stores-picked-64").unwrap();
    let ran = case.reference().unwrap();
    let (before, m) = (&case.memory[0].1, &ran.memory[0]);
    let bits = |i: usize| u32::from_le_bytes(before[0x100 + 4 * i..][..4].try_into().unwrap());
    let float = |i: usize| f32::from_bits(bits(i));
    let unorm8 = |x: f32| if x.is_nan() { 0 } else { (f64::from(x).clamp(0.0, 1.0) * 255.0).round_ties_even() as u8 };
    let u16_at = |at: usize| u16::from_le_bytes([m[at], m[at + 1]]);
    for t in 0..64usize {
        assert_eq!(m[0x20 + t], if t < 60 { unorm8(float(4 * t)) } else { before[0x20 + t] }, "UNORM8 bytes, four lanes a dword, lane {t}");
        let at = 0x501 + 3 * t;
        let want = if t < 63 { [bits(4 * t + 1) as u8, bits(4 * t + 2) as u8] } else { [before[at], before[at + 1]] };
        assert_eq!([m[at], m[at + 1]], want, "8_8_SINT wraps, off a dword, lane {t}");
        assert_eq!(m[0x500 + 3 * t], before[0x500 + 3 * t], "the byte between 8_8 elements is kept");
        let bgra = [float(4 * t + 2), float(4 * t + 1), float(4 * t), float(4 * t + 3)].map(unorm8);
        assert_eq!(m[0x800 + 4 * t..][..4], bgra, "DST_SEL Z, Y, X, W sends data x to the element's z");
        let at = 0x900 + 8 * t;
        let want = [bits(4 * t) as u16, bits(4 * t + 3) as u16, 0, 0];
        assert_eq!([0, 2, 4, 6].map(|k| u16_at(at + k)), want, "DST_SEL X, 1, 0, Y: channels no data reaches are 0");
        assert_eq!(u16_at(0xB00 + 8 * t + 6), 0, "a store of three channels writes the fourth as 0");
        let on = if t < 32 { 0x5555_5555u32 >> t & 1 } else { 0x0F0F_0F0F >> (t - 32) & 1 } != 0;
        if !on {
            assert_eq!(m[0x1B00 + 4 * t..][..4], before[0x1B00 + 4 * t..][..4], "lanes EXEC leaves out don't store");
        }
        let half = |at: usize| u32::from(u16::from_le_bytes([before[at], before[at + 1]]));
        assert_eq!(
            m[0x1600 + 2 * t..][..2],
            if t < 63 { before[0xE00 + 16 * t + 12..][..2].to_vec() } else { before[0x1600 + 2 * t..][..2].to_vec() },
            "D16 SINT16"
        );
        let d = dump_of(&case, 0, t as u32);
        let marker = |r: u32| 0xA5A5_0000 | r << 8 | t as u32;
        if t >= 60 {
            assert_eq!(&d[0..2], &[0, 0], "a D16 load past the range reads 0");
        }
        assert_eq!(d[3] >> 16, marker(23) >> 16, "D16 xyz keeps its last VGPR's high half");
        assert_eq!([d[6] & 0xFFFF, d[6] >> 16], [marker(26) & 0xFFFF, half(0x1C00 + 2 * t)], "D16_HI: a UINT16 into the high half");
        assert_eq!(d[7] >> 16, 0x3C00, "a DST_SEL 1 is a half 1.0 in a float format");
        assert_eq!(d[8] & 0xFFFF, 0, "a DST_SEL 0 is 0");
        let y = u32::from_le_bytes(before[0x1C00 + 16 * t + 4..][..4].try_into().unwrap());
        assert_eq!(d[9], y & 0xFFFF | 1 << 16, "an integer format's D16 channel is its low 16 bits, its 1 an integer");
    }
}

#[test]
fn the_covering_vertex_shader_is_valid_dxil() {
    if let Some(verdict) = dxv("cover", &super::draw::cover(&[[[1.0; 4]; 3]; 2])) {
        assert_eq!(verdict, Ok(()));
    }
}

#[test]
fn a_cases_container_reads_back_as_its_program() {
    use crate::container::native::{RootParam, RootType};
    use crate::container::{Form, Shader};

    for case in cases().iter().take(4) {
        let mut native = case.native();
        native.vgprs = 64;
        native.layout =
            vec![RootParam { root: RootType::Constants, table_offset_dwords: 0, sgprs: 2, base_register: 3, user_data: 0, slot: 1 }];
        let bytes = container(&native);
        let shader = Shader::parse(&bytes).unwrap();
        assert_eq!(shader.form(), Form::Native, "{}", case.name);
        let mut read = shader.native.into_iter().next().unwrap();
        assert_eq!(read.lds_bytes, 4096, "the blob builder's");
        read.lds_bytes = native.lds_bytes;
        assert_eq!(read, native, "{}", case.name);
    }
}

#[test]
fn the_reference_reads_dpp_sources_as_rdna2_does() {
    let case = suite().into_iter().find(|c| c.name == "dpp-64").unwrap();
    assert_eq!(case.layout(), Some(crate::translate::Layout::Halves));
    let pairs = suite().into_iter().find(|c| c.name == "dpp-64-pairs").unwrap();
    assert_eq!(pairs.layout(), Some(crate::translate::Layout::Pairs));
    let marker = 0xDEAD_0000;
    let lane = |t: u32| t.wrapping_mul(0x0101_0101);
    let on = |l: u32| l % 3 != 1;
    for t in 0..128u32 {
        let d = dump_of(&case, 0, t);
        let l = t % 64;
        let (row, i) = (l / 16 * 16, l % 16);
        let base = t - l;
        let at = |src: u32| lane(base + src);
        if !on(l) {
            assert!(d[1..].iter().all(|&x| x == marker), "lane {t} is off in EXEC: {d:x?}");
            continue;
        }
        let quad = l / 4 * 4 + (3 - l % 4);
        assert_eq!(d[1], if on(quad) { at(quad) } else { marker }, "quad_perm, lane {t}");
        assert_eq!(d[2], if i + 3 < 16 && on(l + 3) { at(l + 3) } else { 0 }, "row_shl:3 bound_ctrl, lane {t}");
        assert_eq!(d[3], if i >= 5 && on(l - 5) { at(l - 5) } else { marker }, "row_shr:5, lane {t}");
        assert_eq!(d[4], at(row + (i + 9) % 16), "row_ror:7 fetch_inactive, lane {t}");
        let shr1 = row / 16 % 2 == 0 && (i / 4) % 2 == 1;
        assert_eq!(
            d[9],
            if !shr1 {
                marker
            } else if i >= 1 {
                at(l - 1)
            } else {
                marker
            },
            "row_shr:1 masked, lane {t}"
        );
        let sel = (0x05_39BE >> (3 * (l % 8))) & 7;
        assert_eq!(d[11], at(l / 8 * 8 + sel), "dpp8 fetch_inactive, lane {t}");
        let lt = |src: u32| f32::from_bits(src) < f32::from_bits(at(l));
        let written = (0b0101 >> (l / 16)) & 1 != 0 && (0b1010 >> (i / 4)) & 1 != 0 && on(quad);
        assert_eq!(d[12], u32::from(written && lt(at(quad))), "v_cmp_lt_f32 quad_perm masked, lane {t}");
        let shl3 = if i + 3 < 16 && on(l + 3) { at(l + 3) } else { 0 };
        assert_eq!(d[13], if lt(shl3) { 1 } else { marker }, "v_cmpx_lt_f32 row_shl:3 bound_ctrl, lane {t}");
    }
}

#[test]
fn the_reference_exports_under_exec_and_keeps_the_valid_mask() {
    let case = suite().into_iter().find(|c| c.name == "exports-64").unwrap();
    assert_eq!(case.targets(), (2, true));
    let pixels = case.reference().unwrap().pixels;
    assert_eq!(pixels.len(), crate::translate::PIXEL_DUMP_WIDTH as usize);
    for (x, p) in pixels.iter().enumerate() {
        let f = |v: Option<u32>| v.map(f32::from_bits);
        let xf = x as f32;
        assert_eq!(p.kept, x % 8 != 1, "pixel {x}");
        assert_eq!(p.values[0].map(f), [Some(xf), Some(0.25 * xf), Some(xf - 3.5), Some(-1e30 * xf)]);
        let mrt1 = if x % 4 != 0 { [Some(xf - 3.5), None, Some(1.5), None] } else { [None; 4] };
        assert_eq!(p.values[1].map(f), mrt1, "pixel {x}");
        assert_eq!(f(p.values[8][0]), (x % 8 != 1).then_some(0.05 * xf - 1.0), "pixel {x}");
    }
}

#[test]
fn the_reference_reads_and_writes_sdwa_parts_as_rdna2_does() {
    let part = |x: u32, sel: u32, sext: bool| -> u32 {
        let (off, w) = match sel {
            0..=3 => (8 * sel, 8),
            4 | 5 => (16 * (sel - 4), 16),
            _ => return x,
        };
        let f = (x >> off) & ((1 << w) - 1);
        if sext && f >> (w - 1) == 1 { f | !((1 << w) - 1) } else { f }
    };
    let s0 = 0x8A3C_F1E4u32;
    for case in suite().into_iter().filter(|c| c.name.starts_with("sdwa-")) {
        for t in [0u32, 5, 37, 63] {
            let d = dump_of(&case, 1, t);
            let (v1, v2) = (t.wrapping_mul(0x9E37_79B9), (t + 7).wrapping_mul(0x85EB_CA6B));
            assert_eq!(&d[..2], &[v1, v2]);
            let mut want = Vec::new();
            for sel in 0..7 {
                for sext in [false, true] {
                    want.push((part(v1, sel, sext) as i32 as f32).to_bits());
                }
            }
            want.push((part(s0, 1, false) as f32).to_bits());
            want.push((part(v2, 5, false) as f32).to_bits());
            let sum = part(v1, 2, true).wrapping_add(part(v2, 5, false));
            for sel in 0..7 {
                for unused in 0..3 {
                    want.push(match (sel, unused) {
                        (6, _) => sum,
                        (0..=3, 0) => (sum & 0xFF) << (8 * sel),
                        (0..=3, 1) => ((sum as u8 as i8 as i32) << (8 * sel)) as u32,
                        (0..=3, _) => (sum & 0xFF) << (8 * sel) | v2 & !(0xFF << (8 * sel)),
                        (_, 0) => (sum & 0xFFFF) << (16 * (sel - 4)),
                        (_, 1) => ((sum as u16 as i16 as i32) << (16 * (sel - 4))) as u32,
                        _ => (sum & 0xFFFF) << (16 * (sel - 4)) | v2 & !(0xFFFF << (16 * (sel - 4))),
                    });
                }
            }
            want.push((s0 & 0xFF).wrapping_sub(part(v1, 3, true)));
            want.push((((v2 >> 24) as u8 as i8 as i32) << 16) as u32);
            let halves = 0x3C00_4400 + (t << 17 | t);
            want.push(f32::from_bits(0x4080_0000 + (t << 13)).to_bits());
            want.push(f32::from_bits(0x3F80_0000 + ((2 * t) << 13)).to_bits());
            assert_eq!(halves & 0xFFFF, 0x4400 + t);
            let neg = -0.75 * t as f32;
            let h = if t == 0 { 0x8000 } else { 0x8000 | ((neg.abs().to_bits() >> 23) - 112) << 10 | (neg.to_bits() >> 13) & 0x3FF };
            want.push(h << 16 | v1 & 0xFFFF);
            want.push(u32::from((v1 & 0xFF) > ((v2 >> 8) & 0xFF)));
            want.push(u32::from(part(v1, 4, true) != (s0 >> 8) & 0xFF));
            assert_eq!(&d[2..], &want[..], "{} thread {t}", case.name);
        }
    }
}

#[test]
fn the_reference_flushes_fp32_denormals_as_the_mode_says() {
    for case in cases().into_iter().filter(|c| c.name.starts_with("mode-")) {
        let flush = case.name.contains("ftz");
        for t in [0, 1, 31, 63] {
            let denorm = t << 4;
            let half = f32::from_bits(0x0080_0000 | t) * 0.5;
            let want = if flush {
                vec![0xC0, 0, 0, 0, if half.is_subnormal() { 0 } else { half.to_bits() }, 0x0100_0000, 0x0100_0000]
            } else {
                vec![0xF0, 3, 3 * denorm, 2 * denorm, half.to_bits(), 0x0120_0000, 0x0120_0000]
            };
            assert_eq!(dump_of(&case, 0, t), want, "{} thread {t}", case.name);
        }
    }
}

#[test]
fn the_reference_shifts_64_bit_pairs() {
    for case in suite().into_iter().filter(|c| c.name.starts_with("shift64-")) {
        for t in [0u32, 1, 31, 32, 63] {
            let x = u64::from(t.wrapping_mul(0x9E37_79B9)) | u64::from((t + 7).wrapping_mul(0x85EB_CA6B)) << 32;
            let s = 0x8123_4567_F00D_CAFEu64;
            let want = [
                x << t,
                x >> t,
                ((x as i64) >> t) as u64,
                ((x as i64) >> t) as u64,
                s >> t,
                (-5i64 as u64) >> t,
                0x8_0000_0010,
                0xFFFF_FFFF_F800_0000,
            ];
            let got: Vec<u64> = dump_of(&case, 0, t).chunks(2).map(|p| u64::from(p[0]) | u64::from(p[1]) << 32).collect();
            assert_eq!(got, want, "{} thread {t}", case.name);
        }
    }
}

#[test]
fn the_reference_permutes_lanes_within_rows_as_rdna2_does() {
    let exec = |l: u32| l % 5 != 2;
    for case in suite().into_iter().filter(|c| c.name.starts_with("permlane-")) {
        let lanes = if case.wave == Wave::W64 { 64 } else { 32 };
        for t in 0..case.threads {
            let l = t % lanes;
            let wave = t / lanes * lanes;
            let d = dump_of(&case, 0, t);
            let mut k = 1;
            for cross in [false, true] {
                for (opsel, hi) in
                    [(0, 0x0E5B_D468u32), (1, 0x0E5B_D468), (2, 0x0E5B_D468), (3, 0x0E5B_D468), (2, 0x1032_5476), (9, 0x0E5B_D468)]
                {
                    let j = l % 16;
                    let sel = ((if j < 8 { 0x7F3A_2C91u32 } else { hi }) >> (4 * (j % 8))) & 15;
                    let row = if cross { (l / 16) ^ 1 } else { l / 16 };
                    let from = row * 16 + sel;
                    let want = if !exec(l) {
                        0xDEAD_0000
                    } else if opsel & 1 != 0 || exec(from) {
                        (wave + from).wrapping_mul(0x9E37_79B9)
                    } else if opsel & 2 != 0 {
                        0
                    } else {
                        0xDEAD_0000
                    };
                    assert_eq!(d[k], want, "{} thread {t} cross {cross} opsel {opsel}", case.name);
                    k += 1;
                }
            }
        }
    }
}

#[test]
fn the_reference_takes_float_minimums_and_maximums_with_negative_zero_below_nan_data_ignored_and_nan_memory_replaced() {
    let case = suite().into_iter().find(|c| c.name == "float-atomics-32").unwrap();
    let ran = case.reference().unwrap();
    let word = |at: usize| u32::from_le_bytes(ran.memory[0][at..at + 4].try_into().unwrap());
    let start = |at: usize| u32::from_le_bytes(case.memory[0].1[at..at + 4].try_into().unwrap());
    let pick = |m: u32, s: u32, max: bool| {
        let (fm, fs) = (f32::from_bits(m), f32::from_bits(s));
        match (fs.is_nan(), fm == 0.0 && fs == 0.0) {
            (true, _) => m,
            _ if fm.is_nan() => s,
            (_, true) if max => m & s,
            (_, true) => m | s,
            _ if (fs > fm) == max => s,
            _ => m,
        }
    };
    for t in 0..64usize {
        let s = start(1024 + 4 * t);
        assert_eq!(word(4 * t), pick(start(4 * t), s, false), "fmin thread {t}");
        assert_eq!(word(256 + 4 * t), pick(start(256 + 4 * t), s, true), "fmax thread {t}");
        assert_eq!(word(512 + 4 * t), pick(start(512 + 4 * t), s, false), "buffer fmin thread {t}");
    }
}

#[test]
fn the_reference_shares_lds_across_a_groups_waves_at_barriers() {
    for case in suite().into_iter().filter(|c| c.name.starts_with("lds-")) {
        assert_eq!(case.layout(), Some(if case.wave == Wave::W64 { Layout::Pairs } else { Layout::Wave32 }), "{}", case.name);
        let hash = |t: u32| t.wrapping_mul(0x9E37_79B9);
        let sum = (0..128).fold(0u32, |s, t| s.wrapping_add(hash(t)));
        for t in [0, 5, 64, 127] {
            let d = dump_of(&case, 1, t);
            let r = |n: usize| d[n - 20];
            let other = (t + 37) % 128;
            let written = if other % 2 == 0 { hash(other) ^ other.wrapping_mul(0x85EB_CA6B) } else { hash(other) };
            assert_eq!(r(20), written, "{} thread {t}: another wave's dword, written under an EXEC with gaps", case.name);
            assert_eq!((r(41), r(42), r(43)), (0, 0x1234_5678, 0), "{}: past the allocation and across its end", case.name);
            assert_eq!(r(44), sum, "{}: every lane's add", case.name);
            assert_eq!(r(58), 128, "{}: every lane's increment", case.name);
        }
    }
}

#[test]
fn the_clock_advances_a_step_per_read_and_ends_a_wait_in_proportion() {
    for case in cases().into_iter().filter(|c| c.name.starts_with("clock-")) {
        for (group, thread) in [(0, 0), (1, 63)] {
            assert_eq!(dump_of(&case, group, thread), [64, 0, 10, 640, 49, 0], "{} {group} {thread}", case.name);
        }
    }
}

#[test]
fn the_reference_scans_64_bit_values_and_replicates_bits_as_rdna2_does() {
    let scans: [[i32; 4]; 10] = [
        [0, -1, -1, -1],
        [-1, 0, 0, -1],
        [0, 63, 0, 1],
        [0, 32, 31, 31],
        [0, 31, 32, 32],
        [31, 0, 0, 32],
        [32, 0, 0, 31],
        [1, 0, 63, 63],
        [0, 1, 0, 63],
        [63, 0, 1, 1],
    ];
    let replicated: [[u32; 2]; 10] = [
        [0, 0],
        [u32::MAX, u32::MAX],
        [0, 0],
        [0, 0],
        [0, 0xC000_0000],
        [u32::MAX, 0x3FFF_FFFF],
        [u32::MAX, u32::MAX],
        [3, 0],
        [0xFFFF_FFFC, u32::MAX],
        [u32::MAX, u32::MAX],
    ];
    let mut want = Vec::new();
    for (s, r) in scans.iter().zip(&replicated) {
        want.extend(s.iter().map(|&x| x as u32));
        want.extend(r);
    }
    want.extend([61, 33, 33, 32, 4, 32, 0xC000_0000, 3]);
    assert_eq!(want.len(), BIT_SCAN_VALUES.len() * 6 + BIT_SCAN_CONSTANTS.len() + 1);
    for case in suite().into_iter().filter(|c| c.name.starts_with("bit-scan-")) {
        for t in [0, 63] {
            assert_eq!(dump_of(&case, 0, t), want, "{} thread {t}", case.name);
        }
    }
}

#[test]
fn the_reference_takes_cube_faces_coordinates_and_major_axes_as_rdna2_does() {
    let n = -0.0f32;
    let want: [[f32; 4]; 8] = [
        [4.0, 1.0, -2.0, 6.0],
        [5.0, -1.0, -2.0, -6.0],
        [3.0, 3.0, -1.0, -6.0],
        [4.0, -3.0, -1.0, 6.0],
        [1.0, 2.0, -1.0, -8.0],
        [0.0, -2.0, -1.0, 8.0],
        [5.0, n, n, n],
        [0.0, -2.0, -1.0, f32::NAN],
    ];
    assert_eq!(want.len(), CUBE_DIRECTIONS.len());
    for case in suite().into_iter().filter(|c| c.name.starts_with("cube-")) {
        for t in [0, 37] {
            let got = dump_of(&case, 0, t);
            for (i, w) in want.iter().flatten().enumerate() {
                let same = if w.is_nan() { f32::from_bits(got[i]).is_nan() } else { got[i] == w.to_bits() };
                assert!(same, "{} thread {t}, result {i}: {:#x}, not {w}", case.name, got[i]);
            }
        }
    }
}

#[test]
fn the_reference_permutes_bytes_by_every_selector_as_rdna2_does() {
    assert_eq!(PERM_SOURCES[..2], [0x807F_01FE, 0x0FF0_8142]);
    for case in suite().into_iter().filter(|c| c.name.starts_with("perm-")) {
        for t in [0, 1, 2, 3, 4, 63] {
            let by_lane = [0x0FF0_8142, 0x807F_01FE, 0xFF00_00FF, 0xFFFF_FF00].get(t as usize).copied().unwrap_or(u32::MAX);
            assert_eq!(dump_of(&case, 0, t), vec![by_lane, 0x00FF_FFFE, 0x8001_0F81], "{} thread {t}", case.name);
        }
    }
}

#[test]
fn the_reference_moves_relative_to_m0_and_drops_what_is_out_of_range() {
    const OLD: u32 = 0xDEAD;
    for case in suite().into_iter().filter(|c| c.name.starts_with("relative-")) {
        for t in [0, 1, 30, 63] {
            let w = 16 * t;
            let gap = if t % 2 == 0 { w + 7 } else { OLD };
            assert_eq!(
                dump_of(&case, 0, t),
                vec![w + 3, t, OLD, OLD, w + 2, 0x1234, gap, w + 1, w + 2, t, w + 5],
                "{} thread {t}",
                case.name
            );
        }
    }
}

#[test]
fn the_reference_takes_image_sizes_from_the_t_sharp_as_the_hardware_does() {
    let at_level: [(u32, [[u32; 4]; 7]); 3] = [
        (0, [[6, 3, 1, 3], [9, 5, 4, 3], [4, 4, 5, 1], [16, 4, 4, 1], [8, 8, 12, 1], [0; 4], [6, 6, 1, 3]]),
        (2, [[1, 1, 1, 3], [2, 1, 1, 3], [1, 1, 5, 1], [4, 4, 4, 1], [2, 2, 12, 1], [0; 4], [6, 6, 1, 3]]),
        (7, [[1, 1, 1, 3], [1, 1, 1, 3], [1, 1, 5, 1], [1, 4, 4, 1], [1, 1, 12, 1], [0; 4], [6, 6, 1, 3]]),
    ];
    assert_eq!(RESINFO_IMAGES.len(), at_level[0].1.len());
    for case in suite().into_iter().filter(|c| c.name.starts_with("resinfo-")) {
        for (lod, want) in at_level {
            for t in [lod, lod + 8, lod + 56] {
                let mut want: Vec<u32> = want.iter().flatten().copied().collect();
                want.extend([want[0], want[2]]);
                assert_eq!(dump_of(&case, 0, t), want, "{} thread {t}", case.name);
            }
        }
    }
}

#[test]
fn the_reference_reads_and_writes_each_groups_own_descriptors() {
    for case in suite().into_iter().filter(|c| c.name.starts_with("image-descriptor-")) {
        let ran = case.reference().unwrap();
        let (followed, stored) = if case.name.contains("spills") { (4..8, 2000) } else { (0..4, 1000) };
        assert_ne!(dump_of(&case, 0, 0)[followed.clone()], dump_of(&case, 1, 0)[followed], "{}", case.name);
        for image in [3, 4] {
            for t in 0..64u32 {
                let at = ((t >> 3) * 256 + (t & 7) * 4) as usize;
                let texel = u32::from_le_bytes(ran.memory[image][at..at + 4].try_into().unwrap());
                assert_eq!(texel, stored + t, "{} image {} thread {t}", case.name, image - 1);
            }
        }
    }
}

/// The face (+x, -x, +y, -y, +z, -z) and the coordinates on it, each in [0, 1], that D3D's cube addressing gives a
/// direction.
fn d3d_cube_face(d: [f32; 3]) -> (u32, f32, f32) {
    let [x, y, z] = d;
    let (face, u, v, m) = if x.abs() >= y.abs() && x.abs() >= z.abs() {
        if x > 0.0 { (0, -z, -y, x.abs()) } else { (1, z, -y, x.abs()) }
    } else if y.abs() >= z.abs() {
        if y > 0.0 { (2, x, z, y.abs()) } else { (3, x, -z, y.abs()) }
    } else if z > 0.0 {
        (4, x, -y, z.abs())
    } else {
        (5, -x, -y, z.abs())
    };
    (face, 0.5 * u / m + 0.5, 0.5 * v / m + 0.5)
}

#[test]
fn the_reference_samples_the_cube_face_d3d_names_from_the_cube_operations_coordinates() {
    let directions = cube_sample_directions();
    for case in suite().into_iter().filter(|c| c.name.starts_with("image-cubes-")) {
        for t in [0u32, 1, 4, 13, 22, 35, 47, 63] {
            let (face, u, v) = d3d_cube_face(directions[t as usize]);
            let (x, y) = ((u * 4.0).floor() as u32, (v * 4.0).floor() as u32);
            let layer = ((t >> 3) * 6 + face).min(11);
            let at = layer * 1024 + y * 256 + x * 4;
            let rgba: Vec<u32> = (0..4).map(|c| (f32::from(texel_byte(0, at + c)) / 255.0).to_bits()).collect();
            let got = dump_of(&case, 0, t);
            assert_eq!(got[..4], rgba, "{} thread {t}: point", case.name);
            assert_eq!(got[4..8], rgba, "{} thread {t}: bilinear at the texel's centre", case.name);
            let depth = f32::from_le_bytes(std::array::from_fn(|c| texel_byte(1, at + c as u32)));
            let reference = f32::from_bits(0x2C00_0000 + (t << 20));
            let less = if reference < depth { 1.0f32 } else { 0.0 };
            assert_eq!(got[9], less.to_bits(), "{} thread {t}: compared less", case.name);
        }
    }
}

#[test]
fn the_reference_gathers_offset_texels_by_six_bit_offsets() {
    for case in suite().into_iter().filter(|c| c.name.starts_with("image-offsets-and-compares-")) {
        for t in [0u32, 9, 37, 63] {
            let (ox, oy) = ((t & 63) as i64 - 32, (t >> 3) as i64 - 4);
            let (u, v) = (((t & 7) as f32 + 0.5) / 8.0, (((t >> 3) & 7) as f32 + 0.5) / 8.0);
            let i = (u * 4.0 - 0.5).floor() as i64 + ox;
            let j = (v * 4.0 - 0.5).floor() as i64 + oy;
            let red = |x: i64, y: i64| {
                let at = y.rem_euclid(4) as u32 * 256 + x.rem_euclid(4) as u32 * 4;
                (f32::from(texel_byte(0, at)) / 255.0).to_bits()
            };
            let want = [red(i, j + 1), red(i + 1, j + 1), red(i + 1, j), red(i, j)];
            assert_eq!(dump_of(&case, 0, t)[..4], want, "{} thread {t}", case.name);
        }
    }
}

#[test]
fn the_reference_wraps_a_cube_footprint_onto_the_faces_beside_its_edges_and_corners() {
    let r32 = |slice: u32, x: u32, y: u32| {
        let stored = CUBE_STORES.iter().position(|&(sx, sy, sz)| (sx as u32, sy as u32, sz as u32) == (x, y, slice));
        match stored {
            Some(k) => k as f32 * 0.75 - 2.0,
            None => f32::from_le_bytes(std::array::from_fn(|c| texel_byte(0, slice * 1024 + y * 256 + x * 4 + c as u32))),
        }
    };
    let (fx, fy) = (0.4375f32, 0.8125f32);
    let edge =
        [(1.0 - fx) * (1.0 - fy) * r32(6, 3, 0), (1.0 - fx) * fy * r32(6, 3, 1), fx * (1.0 - fy) * r32(11, 0, 0), fx * fy * r32(11, 0, 1)];
    let w = 0.25f32 + 0.25 * (1.0 / 3.0f32);
    let corner = [w * r32(7, 3, 0), 0.0, w * r32(8, 0, 3), w * r32(10, 0, 0)];
    for case in suite().into_iter().filter(|c| c.name.starts_with("image-written-cubes-")) {
        let edge_got = dump_of(&case, 0, 30)[0];
        assert_eq!(edge_got, (edge[0] + edge[1] + edge[2] + edge[3]).to_bits(), "{}: +x's last column beside -z's first", case.name);
        let got = dump_of(&case, 0, 56);
        assert_eq!(got[0], (corner[0] + corner[1] + corner[2] + corner[3]).to_bits(), "{}: +y's corner by -x and +z", case.name);
        assert_eq!(got[1], r32(8, 0, 3).to_bits(), "{}: point clamped to the face", case.name);
        assert_eq!(got[27..29], [got[0], got[0]], "{}: from the quad's derivatives, on the one level", case.name);
        for t in 0..case.threads {
            let got = dump_of(&case, 0, t);
            assert_eq!(got[33], got[27], "{} thread {t}: from given derivatives as from the quad's, on the one level", case.name);
        }
        let pass = |t: f32| if 1.0 < t { 1.0f32 } else { 0.0 };
        let compared = [w * pass(r32(7, 3, 0)), 0.0, w * pass(r32(8, 0, 3)), w * pass(r32(10, 0, 0))];
        let compared = (compared[0] + compared[1] + compared[2] + compared[3]).to_bits();
        assert_eq!(got[29..32], [compared; 3], "{}: compared percentage-closer across the corner", case.name);
    }
}

#[test]
fn the_reference_reads_a16_addresses_as_their_32_bit_forms() {
    let pairs = [
        ("image-samples-derived-", 24, 0, 12),
        ("image-offsets-and-compares-", 31, 16, 4),
        ("image-offsets-and-compares-", 35, 25, 1),
        ("image-offsets-and-compares-", 36, 12, 4),
        ("image-lod-queries-", 12, 0, 2),
        ("image-lod-queries-", 14, 4, 2),
        ("image-lod-queries-", 16, 7, 2),
    ];
    for (prefix, a16, full, n) in pairs {
        let cases: Vec<Case> = suite().into_iter().filter(|c| c.name.starts_with(prefix)).collect();
        assert!(!cases.is_empty(), "{prefix}");
        for case in cases {
            for t in 0..case.threads {
                let got = dump_of(&case, 0, t);
                assert_eq!(got[a16..a16 + n], got[full..full + n], "{} thread {t}: A16 at {a16}", case.name);
            }
        }
    }
}

#[test]
fn the_reference_samples_given_derivatives_beside_a_store_as_the_quads_on_the_one_level() {
    let cases: Vec<Case> = suite().into_iter().filter(|c| c.name.starts_with("image-samples-derived-")).collect();
    assert!(!cases.is_empty());
    for case in cases {
        for t in 0..case.threads {
            let got = dump_of(&case, 0, t);
            assert_eq!(got[36..40], got[16..20], "{} thread {t}", case.name);
        }
    }
}

/// V#s loaded from a table translate for the words a bind read there: every access is traced to its place, and the
/// typed decodes and range checks written for those words alone come out smaller than the generic ones.
#[test]
fn buffers_read_from_a_table_translate_for_the_words_a_bind_read() {
    let case = suite().into_iter().find(|c| c.name == "formats-from-a-table-64").unwrap();
    let native = case.native();
    let known = case.known(&native);
    assert_eq!(known.buffer_word3.len(), 5, "{known:?}");
    assert_eq!(known.buffer_runs.iter().map(|(_, k)| *k).collect::<Vec<_>>(), [0, 1, 2], "the raw V#s: {known:?}");
    let generic = crate::translate::translate_dumping(&native, &case.dump).unwrap();
    let words = crate::translate::translate_dumping_known(&native, &case.dump, &words_known(&known)).unwrap();
    let specialized = case.translate().unwrap();
    let guarded = Known { buffer_guarded: known.buffer_word3.iter().map(|&(p, _)| p).collect(), ..words_known(&known) };
    let guarded = crate::translate::translate_dumping_known(&native, &case.dump, &guarded).unwrap();
    assert!(
        guarded.container.len() * 10 < generic.container.len() * 9,
        "guarded words stay specialized: {} bytes, {} generic",
        guarded.container.len(),
        generic.container.len()
    );
    eprintln!(
        "{} bytes of DXIL specialized with known runs, {} with words alone, {} generic",
        specialized.container.len(),
        words.container.len(),
        generic.container.len()
    );
    assert!(specialized.container.len() < words.container.len(), "known runs read no directory");
    assert!(
        specialized.container.len() * 10 < generic.container.len() * 9,
        "{} bytes specialized, {} generic",
        specialized.container.len(),
        generic.container.len()
    );
}

fn words_known(known: &Known) -> Known {
    Known { buffer_runs: Vec::new(), ..known.clone() }
}

/// The per-operation tally counts each lowered operation and the instructions it became.
#[test]
fn the_op_cost_tally_counts_each_operation_and_its_instructions() {
    let case = suite().into_iter().find(|c| c.name == "formats-from-a-table-64").unwrap();
    set_op_costs(true);
    take_op_costs();
    case.translate().unwrap();
    set_op_costs(false);
    let costs = take_op_costs();
    let loads = costs.iter().find(|c| c.op == "s_load_dwordx4").copied();
    assert!(loads.is_some_and(|c| c.lowered >= 5), "the program's five, and any a test beside it lowered: {costs:?}");
    assert!(costs.iter().all(|c| c.lowered > 0) && costs.iter().any(|c| c.made > 0), "{costs:?}");
    assert!(costs.iter().all(|c| c.kept <= c.made) && costs.iter().any(|c| c.kept < c.made), "{costs:?}");
}

/// An image access whose T#'s number class a bind read translates for that class alone: smaller than the generic
/// switch over all three, and a guarded one, which works the class out as it runs too, still smaller.
#[test]
fn images_of_a_known_class_translate_for_that_class() {
    let case = suite().into_iter().find(|c| c.name == "image-samples-W32").unwrap();
    let native = case.native();
    let places = crate::translate::image_places(&native);
    assert!(!places.is_empty());
    let generic = crate::translate::translate_dumping_known(&native, &case.dump, &Known::default()).unwrap();
    let classes: Vec<_> = places.iter().map(|&p| (p, 0)).collect();
    let known = Known { image_classes: classes.clone(), ..Known::default() };
    let classed = crate::translate::translate_dumping_known(&native, &case.dump, &known).unwrap();
    let known = Known { image_classes: classes, image_guarded: places, ..Known::default() };
    let guarded = crate::translate::translate_dumping_known(&native, &case.dump, &known).unwrap();
    let (g, c, k) = (generic.container.len(), classed.container.len(), guarded.container.len());
    for (name, t) in [("classed", &classed), ("guarded", &guarded)] {
        if let Some(verdict) = dxv(name, &t.container) {
            verdict.unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }
    eprintln!("{c} bytes of DXIL for known classes, {k} guarded, {g} generic");
    assert!(c < k && k < g, "{c} known, {k} guarded, {g} generic");
}
