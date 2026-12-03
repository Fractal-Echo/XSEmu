//! The reference's halves: f16 bits to fp32 and back, and the f16 operations on widened values, computed exactly in
//! fp64 where one fp32 operation wouldn't round correctly, then rounded to the nearest even half.

/// The fp32 value of half bits `h`.
pub fn widen(h: u16) -> f32 {
    let sign = u32::from(h & 0x8000) << 16;
    let (e, m) = (u32::from(h >> 10 & 31), u32::from(h & 0x3FF));
    match e {
        0 => f32::from_bits(sign | (m as f32 / 16_777_216.0).to_bits()),
        31 => f32::from_bits(sign | 0x7F80_0000 | m << 13),
        _ => f32::from_bits(sign | (e + 112) << 23 | m << 13),
    }
}

/// The half nearest `x`, ties to even: a multiple of the half's unit at `x`'s binade, counted in fp64, where every
/// value here is exact. A NaN keeps the top 9 bits of an fp32 payload and is quieted.
pub fn narrow(x: f64) -> u16 {
    let sign = if x.is_sign_negative() { 0x8000 } else { 0 };
    if x.is_nan() {
        return sign | 0x7E00 | ((x as f32).to_bits() >> 13 & 0x1FF) as u16;
    }
    let a = x.abs();
    if a >= 65520.0 {
        return sign | 0x7C00;
    }
    let binade = ((a.to_bits() >> 52) & 0x7FF) as i32 - 1023;
    let normal = a >= 2f64.powi(-14);
    let unit = if normal { 2f64.powi(binade - 10) } else { 2f64.powi(-24) };
    let n = a / unit;
    let (whole, rest) = (n.floor(), n - n.floor());
    let n = if rest > 0.5 || (rest == 0.5 && whole % 2.0 == 1.0) { whole + 1.0 } else { whole } as u16;
    sign | if normal { (((binade + 15) as u16) << 10) + (n - 1024) } else { n }
}

/// An f16 operation on widened sources `s`, its bits, with `d` the destination's old half and `k` the constant of the
/// `k` forms; `None` for one this doesn't take.
pub fn op(name: &str, s: &[f32; 3], d: f32, k: f32, clamp: bool) -> Option<u16> {
    let (a, b, c) = (s[0], s[1], s[2]);
    let fma = |x: f32, y: f32, z: f32| f64::from(x) * f64::from(y) + f64::from(z);
    let med3 = |a: f32, b: f32, c: f32| max(min(a, b), min(max(a, b), c));
    let tau = std::f32::consts::TAU;
    let r: f64 = match &name[2..] {
        "add_f16" => (a + b).into(),
        "sub_f16" => (a - b).into(),
        "subrev_f16" => (b - a).into(),
        "mul_f16" => (a * b).into(),
        "fma_f16" => fma(a, b, c),
        "fmac_f16" => fma(a, b, d),
        "fmamk_f16" => fma(a, k, b),
        "fmaak_f16" => fma(a, b, k),
        "min_f16" => min(a, b).into(),
        "max_f16" => max(a, b).into(),
        "min3_f16" => min(min(a, b), c).into(),
        "max3_f16" => max(max(a, b), c).into(),
        "med3_f16" => med3(a, b, c).into(),
        "rcp_f16" => (1.0 / a).into(),
        "sqrt_f16" => a.sqrt().into(),
        "rsq_f16" => (1.0 / a.sqrt()).into(),
        "log_f16" => a.log2().into(),
        "exp_f16" => a.exp2().into(),
        "floor_f16" => a.floor().into(),
        "ceil_f16" => a.ceil().into(),
        "trunc_f16" => a.trunc().into(),
        "rndne_f16" => a.round_ties_even().into(),
        "fract_f16" => (a - a.floor()).into(),
        "sin_f16" => (a * tau).sin().into(),
        "cos_f16" => (a * tau).cos().into(),
        "frexp_mant_f16" if a == 0.0 || !a.is_finite() => a.into(),
        "frexp_mant_f16" => {
            let mut m = a.abs();
            while m >= 1.0 {
                m /= 2.0;
            }
            while m < 0.5 {
                m *= 2.0;
            }
            m.copysign(a).into()
        }
        _ => return None,
    };
    let r = if clamp { saturate(r) } else { r };
    Some(narrow(r))
}

/// The smaller of `a` and `b`, -0 below +0.
pub fn min(a: f32, b: f32) -> f32 {
    if a == b && a.is_sign_negative() {
        a
    } else if a == b {
        b
    } else {
        a.min(b)
    }
}

/// The larger of `a` and `b`, +0 above -0.
pub fn max(a: f32, b: f32) -> f32 {
    if a == b && a.is_sign_positive() {
        a
    } else if a == b {
        b
    } else {
        a.max(b)
    }
}

/// `clamp`: `x` in [+0, 1], NaN and -0 as +0.
pub fn saturate(x: f64) -> f64 {
    if x.is_nan() || x <= 0.0 { 0.0 } else { x.min(1.0) }
}

/// `v_ldexp_f16`: `a` times 2 to the signed short `n`.
pub fn ldexp(a: f32, n: i16) -> f64 {
    f64::from(a) * 2f64.powi(i32::from(n).clamp(-64, 64))
}

/// `v_frexp_exp_i16_f16`: the exponent that scales the significand `v_frexp_mant_f16` gives back to `a`, 0 for a zero,
/// an infinity or a NaN.
pub fn frexp_exp(a: f32) -> i32 {
    if a == 0.0 || !a.is_finite() {
        return 0;
    }
    let (mut m, mut e) = (a.abs(), 0);
    while m >= 1.0 {
        m /= 2.0;
        e += 1;
    }
    while m < 0.5 {
        m *= 2.0;
        e -= 1;
    }
    e
}

/// `a` truncated to a short, saturating, a NaN giving 0.
pub fn to_int16(a: f32, signed: bool) -> i32 {
    let (lo, hi) = if signed { (-32768.0, 32767.0) } else { (0.0, 65535.0) };
    if a.is_nan() { 0 } else { a.trunc().clamp(lo, hi) as i32 }
}

/// `a` as a normalized short, rounded to nearest even; a NaN gives the lowest value.
pub fn norm(a: f32, signed: bool) -> i32 {
    let (lo, scale) = if signed { (-1.0, 32767.0) } else { (0.0, 65535.0) };
    let x = if a.is_nan() { lo } else { a.clamp(lo, 1.0) };
    (x * scale).round_ties_even() as i32
}

/// The class of half bits `h` as `v_cmp_class` numbers them.
pub fn class(h: u16) -> u32 {
    let (neg, e, m) = (h >> 15 != 0, h >> 10 & 31, h & 0x3FF);
    match (e, m) {
        (31, 0) => {
            if neg {
                2
            } else {
                9
            }
        }
        (31, _) => {
            if m >> 9 != 0 {
                1
            } else {
                0
            }
        }
        (0, 0) => {
            if neg {
                5
            } else {
                6
            }
        }
        (0, _) => {
            if neg {
                4
            } else {
                7
            }
        }
        _ => {
            if neg {
                3
            } else {
                8
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_half_widens_and_narrows_back() {
        for h in 0..=u16::MAX {
            let x = widen(h);
            if x.is_nan() {
                assert_eq!(narrow(x.into()), h | 0x0200, "{h:#06x} is quieted");
            } else {
                assert_eq!(narrow(x.into()), h, "{h:#06x}");
            }
        }
        assert_eq!([widen(0x3C00), widen(0x0001), widen(0x7BFF), widen(0x8400)], [1.0, 2f32.powi(-24), 65504.0, -(2f32.powi(-14))]);
    }

    #[test]
    fn narrowing_rounds_to_the_nearest_even_half() {
        let p = |e: i32| 2f64.powi(e);
        assert_eq!(narrow(1.0 + p(-11)), 0x3C00, "a tie below goes to the even half");
        assert_eq!(narrow(1.0 + 3.0 * p(-11)), 0x3C02, "a tie above goes to the even half");
        assert_eq!(narrow(1.0 + p(-11) + p(-30)), 0x3C01, "past the tie rounds up");
        assert_eq!(narrow(p(-25)), 0x0000, "half the smallest denormal ties to 0");
        assert_eq!(narrow(-3.0 * p(-25)), 0x8002, "a denormal tie rounds to even");
        assert_eq!(narrow(p(-14) - p(-25)), 0x0400, "the largest denormal's tie rounds up into the normals");
        assert_eq!([narrow(65519.0), narrow(65520.0), narrow(-1e9)], [0x7BFF, 0x7C00, 0xFC00]);
    }

    #[test]
    fn a_fused_multiply_add_rounds_once() {
        let (a, b, c) = (1.0 + 2f32.powi(-10), 1.0 + 2f32.powi(-10), -1.0);
        assert_eq!(op("v_fma_f16", &[a, b, c], 0.0, 0.0, false), Some(narrow(2.0 * 2f64.powi(-10) + 2f64.powi(-20))));
        let tiny = widen(0x0001);
        assert_eq!(op("v_fma_f16", &[1.0 + 2f32.powi(-11) * 2.0, 1.0, tiny], 0.0, 0.0, false), Some(0x3C01));
        assert_eq!(
            op("v_fma_f16", &[1.5, 1.0 + 2f32.powi(-10), tiny], 0.0, 0.0, false),
            Some(0x3E02),
            "the tiny term breaks the tie upward"
        );
    }
}
