//! The console's buffer formats, unpacked in the shader: title memory is only reachable through raw views, so a typed
//! buffer load (`buffer_load_format_*` with the V#'s format, `tbuffer_load_format_*` with the instruction's) reads the
//! element's bytes and converts them itself, whatever the host's typed formats. The format is GFX10's unified 7-bit one:
//! a channel layout and a number format, both looked up at run time from two small tables of constants, so one lowering
//! serves every format a V# can hold. A value with no format (0, or past the last) reads as no channels.
//!
//! Layouts list their channels from the lowest bits: `10_11_11` is x in bits 0-10, y in 11-21, z in 22-31, as AMD names
//! them from the top. Number formats: UNORM `x / (2^n - 1)`, SNORM the same signed and clamped at -1, USCALED and
//! SSCALED the integer as a float, UINT and SINT the integer, FLOAT the IEEE value (16-bit with a sign, 11- and 10-bit
//! without, all with 5 exponent bits; infinities and NaNs keep their payload). Every shift amount is masked to 31, as
//! HLSL's are: a width that makes one larger only feeds a value the number format doesn't pick.

use super::{Ctx, Value};
use crate::dxil::{BinOp, CastOp, Pred};

pub const UNORM: u8 = 0;
pub const SNORM: u8 = 1;
pub const USCALED: u8 = 2;
pub const SSCALED: u8 = 3;
pub const UINT: u8 = 4;
pub const SINT: u8 = 5;
pub const FLOAT: u8 = 6;

/// Each layout's channels, from the lowest bits: bit offset and width. Layout 0 has none.
pub const LAYOUTS: [&[(u8, u8)]; 15] = [
    &[],
    &[(0, 8)],
    &[(0, 16)],
    &[(0, 8), (8, 8)],
    &[(0, 32)],
    &[(0, 16), (16, 16)],
    &[(0, 11), (11, 11), (22, 10)],
    &[(0, 10), (10, 11), (21, 11)],
    &[(0, 2), (2, 10), (12, 10), (22, 10)],
    &[(0, 10), (10, 10), (20, 10), (30, 2)],
    &[(0, 8), (8, 8), (16, 8), (24, 8)],
    &[(0, 32), (32, 32)],
    &[(0, 16), (16, 16), (32, 16), (48, 16)],
    &[(0, 32), (32, 32), (64, 32)],
    &[(0, 32), (32, 32), (64, 32), (96, 32)],
];

/// The layout and number format of each format value: runs of one layout over its number formats.
pub fn format(value: u32) -> Option<(u8, u8)> {
    const RUNS: [(u8, &[u8]); 14] = [
        (1, &[UNORM, SNORM, USCALED, SSCALED, UINT, SINT]),
        (2, &[UNORM, SNORM, USCALED, SSCALED, UINT, SINT, FLOAT]),
        (3, &[UNORM, SNORM, USCALED, SSCALED, UINT, SINT]),
        (4, &[UINT, SINT, FLOAT]),
        (5, &[UNORM, SNORM, USCALED, SSCALED, UINT, SINT, FLOAT]),
        (6, &[UNORM, SNORM, USCALED, SSCALED, UINT, SINT, FLOAT]),
        (7, &[UNORM, SNORM, USCALED, SSCALED, UINT, SINT, FLOAT]),
        (8, &[UNORM, SNORM, USCALED, SSCALED, UINT, SINT]),
        (9, &[UNORM, SNORM, USCALED, SSCALED, UINT, SINT]),
        (10, &[UNORM, SNORM, USCALED, SSCALED, UINT, SINT]),
        (11, &[UINT, SINT, FLOAT]),
        (12, &[UNORM, SNORM, USCALED, SSCALED, UINT, SINT, FLOAT]),
        (13, &[UINT, SINT, FLOAT]),
        (14, &[UINT, SINT, FLOAT]),
    ];
    RUNS.iter().flat_map(|&(layout, nfs)| nfs.iter().map(move |&nf| (layout, nf))).nth(value.checked_sub(1)? as usize)
}

/// The formats there are, 1 to this.
pub const LAST: u32 = 77;

/// A layout's element bytes.
pub fn bytes(layout: u8) -> u32 {
    LAYOUTS[usize::from(layout)].last().map_or(0, |&(at, width)| u32::from(at + width) / 8)
}

/// The constants the shader looks a format up in: a byte per format (layout, number format above it) eight to a word,
/// and a word per layout (channel count, element bytes, then each channel's offset and width).
fn tables() -> (Vec<i64>, Vec<i64>) {
    let mut formats = vec![0u64; (LAST as usize + 1).div_ceil(8)];
    for v in 1..=LAST {
        let (layout, nf) = format(v).expect("every value to the last is a format");
        formats[v as usize / 8] |= u64::from(layout | nf << 4) << (8 * (v % 8));
    }
    let layouts = (0..LAYOUTS.len() as u8)
        .map(|l| {
            let channels = LAYOUTS[usize::from(l)];
            let mut w = channels.len() as u64 | u64::from(bytes(l)) << 3;
            for (c, &(at, width)) in channels.iter().enumerate() {
                w |= (u64::from(at) | u64::from(width) << 7) << (8 + 13 * c);
            }
            w as i64
        })
        .collect();
    (formats.into_iter().map(|w| w as i64).collect(), layouts)
}

/// `words[index]` for an i32 index, 0 past the end.
fn pick(cx: &mut Ctx<'_, '_>, words: &[i64], index: Value) -> Value {
    let mut out = cx.i64(0);
    for (i, &w) in words.iter().enumerate() {
        let k = cx.i32(i as i64);
        let is = cx.b.cmp(Pred::IEq, index, k);
        let w = cx.i64(w);
        out = cx.b.select(is, w, out);
    }
    out
}

/// A format's element, ready to unpack: its layout's word and its number format.
pub(super) struct Element {
    layout: Value,
    pub nf: Value,
    /// Element bytes (i32).
    pub bytes: Value,
}

/// The element of format `value` (an i32, from a V# or an instruction).
pub(super) fn element(cx: &mut Ctx<'_, '_>, value: Value) -> Element {
    let (formats, layouts) = tables();
    let k = cx.i32(3);
    let word = cx.b.bin(BinOp::LShr, value, k);
    let word = pick(cx, &formats, word);
    let k = cx.i32(7);
    let shift = cx.b.bin(BinOp::And, value, k);
    let k = cx.i32(3);
    let shift = cx.b.bin(BinOp::Shl, shift, k);
    let i64_ty = cx.i64_ty();
    let shift = cx.zext(shift, i64_ty);
    let byte = cx.b.bin(BinOp::LShr, word, shift);
    let byte = cx.b.cast(CastOp::Trunc, byte, cx.t.i32);
    let k = cx.i32(15);
    let layout = cx.b.bin(BinOp::And, byte, k);
    let k = cx.i32(4);
    let nf = cx.b.bin(BinOp::LShr, byte, k);
    let k = cx.i32(7);
    let nf = cx.b.bin(BinOp::And, nf, k);
    let layout = pick(cx, &layouts, layout);
    let k = cx.i64(3);
    let bytes = cx.b.bin(BinOp::LShr, layout, k);
    let bytes = cx.b.cast(CastOp::Trunc, bytes, cx.t.i32);
    let k = cx.i32(31);
    let bytes = cx.b.bin(BinOp::And, bytes, k);
    Element { layout, nf, bytes }
}

impl Element {
    /// Whether the format's number format is an integer one, whose missing alpha is 1 and not 1.0.
    pub fn integer(&self, cx: &mut Ctx<'_, '_>) -> Value {
        let (u, s) = (cx.i32(UINT.into()), cx.i32(SINT.into()));
        let a = cx.b.cmp(Pred::IEq, self.nf, u);
        let b = cx.b.cmp(Pred::IEq, self.nf, s);
        cx.b.bin(BinOp::Or, a, b)
    }

    /// The four channels (i32 bits) of the element in `dwords` (its first byte at bit 0): the missing ones x, y and z 0
    /// and alpha one.
    pub fn unpack(&self, cx: &mut Ctx<'_, '_>, dwords: &[Value; 4]) -> [Value; 4] {
        let k = cx.i64(7);
        let count = cx.b.bin(BinOp::And, self.layout, k);
        let count = cx.b.cast(CastOp::Trunc, count, cx.t.i32);
        let one = self.one(cx);
        std::array::from_fn(|c| {
            let k = cx.i64((8 + 13 * c) as i64);
            let field = cx.b.bin(BinOp::LShr, self.layout, k);
            let field = cx.b.cast(CastOp::Trunc, field, cx.t.i32);
            let k = cx.i32(0x7F);
            let at = cx.b.bin(BinOp::And, field, k);
            let k = cx.i32(7);
            let width = cx.b.bin(BinOp::LShr, field, k);
            let k = cx.i32(0x3F);
            let width = cx.b.bin(BinOp::And, width, k);
            let k = cx.i32(5);
            let index = cx.b.bin(BinOp::LShr, at, k);
            let mut dword = dwords[0];
            for (i, &d) in dwords.iter().enumerate().skip(1) {
                let k = cx.i32(i as i64);
                let is = cx.b.cmp(Pred::IEq, index, k);
                dword = cx.b.select(is, d, dword);
            }
            let k = cx.i32(31);
            let shift = cx.b.bin(BinOp::And, at, k);
            let raw = cx.b.bin(BinOp::LShr, dword, shift);
            let v = self.convert(cx, raw, width);
            let k = cx.i32(c as i64);
            let present = cx.b.cmp(Pred::IUlt, k, count);
            let missing = if c == 3 { one } else { cx.i32(0) };
            cx.b.select(present, v, missing)
        })
    }

    /// The missing alpha: 1 for integer formats, 1.0 for the rest.
    pub fn one(&self, cx: &mut Ctx<'_, '_>) -> Value {
        let integer = self.integer(cx);
        let (a, b) = (cx.i32(1), cx.i32(1.0f32.to_bits().into()));
        cx.b.select(integer, a, b)
    }

    /// Channel bits `raw` (in its low `width` bits) as the number format says, as i32 bits.
    fn convert(&self, cx: &mut Ctx<'_, '_>, raw: Value, width: Value) -> Value {
        let (zero, one, all) = (cx.i32(0), cx.i32(1), cx.i32(-1));
        let k32 = cx.i32(32);
        let wide = cx.b.cmp(Pred::IEq, width, k32);
        let k31 = cx.i32(31);
        let w31 = cx.b.bin(BinOp::And, width, k31);
        let below = cx.b.bin(BinOp::Shl, one, w31);
        let below = cx.b.bin(BinOp::Sub, below, one);
        let mask = cx.b.select(wide, all, below);
        let u = cx.b.bin(BinOp::And, raw, mask);
        let up = cx.b.bin(BinOp::Sub, k32, width);
        let up = cx.b.bin(BinOp::And, up, k31);
        let s = cx.b.bin(BinOp::Shl, u, up);
        let s = cx.b.bin(BinOp::AShr, s, up);
        let f32 = cx.t.f32;
        let uf = cx.b.cast(CastOp::UIToFP, u, f32);
        let sf = cx.b.cast(CastOp::SIToFP, s, f32);
        let unorm = ratio(cx, u, mask);
        let half = cx.b.bin(BinOp::LShr, mask, one);
        let negative = cx.b.cmp(Pred::ISlt, s, zero);
        let minus = cx.b.bin(BinOp::Sub, zero, s);
        let magnitude = cx.b.select(negative, minus, s);
        let over = cx.b.cmp(Pred::IUgt, magnitude, half);
        let magnitude = cx.b.select(over, half, magnitude);
        let snorm = ratio(cx, magnitude, half);
        let sign = cx.i32(i64::from(i32::MIN));
        let signed = cx.b.bin(BinOp::Or, snorm, sign);
        let snorm = cx.b.select(negative, signed, snorm);
        let float = small_float(cx, u, width);
        let bits = |cx: &mut Ctx<'_, '_>, v| cx.bitcast(v, cx.t.i32);
        let options =
            [(UNORM, unorm), (SNORM, snorm), (USCALED, bits(cx, uf)), (SSCALED, bits(cx, sf)), (UINT, u), (SINT, s), (FLOAT, float)];
        let mut out = zero;
        for (nf, v) in options {
            let k = cx.i32(nf.into());
            let is = cx.b.cmp(Pred::IEq, self.nf, k);
            out = cx.b.select(is, v, out);
        }
        out
    }
}

/// `num / den` as f32 bits, rounded to nearest even as the console's conversion is, for `num <= den < 2^16` (a UNORM or
/// SNORM channel), in integers: a host's float division may be off by an ulp or two.
pub(super) fn ratio(cx: &mut Ctx<'_, '_>, num: Value, den: Value) -> Value {
    let (zero, one) = (cx.i32(0), cx.i32(1));
    let none = cx.b.cmp(Pred::IEq, den, zero);
    let den = cx.b.select(none, one, den);
    let i64_ty = cx.i64_ty();
    let n = cx.zext(num, i64_ty);
    let k40 = cx.i64(40);
    let n = cx.b.bin(BinOp::Shl, n, k40);
    let d = cx.zext(den, i64_ty);
    // q = num * 2^40 / den is at least 2^24 for num >= 1: its top bit, then 24 bits of it rounded on what's below.
    let q = cx.b.bin(BinOp::UDiv, n, d);
    let r = cx.b.bin(BinOp::URem, n, d);
    let (lo, hi) = cx.split(q);
    let top = |cx: &mut Ctx<'_, '_>, v: Value, at: i64| {
        let lead = cx.op_call("dx.op.unaryBits.i32", 33, cx.t.i32, &[cx.t.i32], super::RN, &[v]);
        let at = cx.i32(at);
        cx.b.bin(BinOp::Sub, at, lead)
    };
    let in_hi = cx.b.cmp(Pred::INe, hi, zero);
    let (t_hi, t_lo) = (top(cx, hi, 63), top(cx, lo, 31));
    let msb = cx.b.select(in_hi, t_hi, t_lo);
    let k23 = cx.i32(23);
    let shift = cx.b.bin(BinOp::Sub, msb, k23);
    let shift64 = cx.zext(shift, i64_ty);
    let m = cx.b.bin(BinOp::LShr, q, shift64);
    let one64 = cx.i64(1);
    let below = cx.b.bin(BinOp::Shl, one64, shift64);
    let below = cx.b.bin(BinOp::Sub, below, one64);
    let rem = cx.b.bin(BinOp::And, q, below);
    let half = cx.b.bin(BinOp::LShr, below, one64);
    let half = cx.b.bin(BinOp::Add, half, one64);
    let zero64 = cx.i64(0);
    let above = cx.b.cmp(Pred::IUgt, rem, half);
    let at_half = cx.b.cmp(Pred::IEq, rem, half);
    let inexact = cx.b.cmp(Pred::INe, r, zero64);
    let odd = cx.b.bin(BinOp::And, m, one64);
    let odd = cx.b.cmp(Pred::INe, odd, zero64);
    let tie_up = cx.b.bin(BinOp::Or, inexact, odd);
    let tie_up = cx.b.bin(BinOp::And, at_half, tie_up);
    let up = cx.b.bin(BinOp::Or, above, tie_up);
    let m = cx.b.cast(CastOp::Trunc, m, cx.t.i32);
    let up = cx.zext(up, cx.t.i32);
    let m = cx.b.bin(BinOp::Add, m, up);
    // m * 2^(shift - 40), m in [2^23, 2^24]: exponent shift - 17, and a carry out of the mantissa goes into it.
    let k110 = cx.i32(110);
    let exp = cx.b.bin(BinOp::Add, shift, k110);
    let exp = cx.b.bin(BinOp::Shl, exp, k23);
    let hidden = cx.i32(1 << 23);
    let m = cx.b.bin(BinOp::Sub, m, hidden);
    let v = cx.b.bin(BinOp::Add, exp, m);
    let empty = cx.b.cmp(Pred::IEq, num, zero);
    cx.b.select(empty, zero, v)
}

/// A float of `width` bits (32, or 16, 11 and 10 with 5 exponent bits, a sign only at 16) as f32 bits.
fn small_float(cx: &mut Ctx<'_, '_>, u: Value, width: Value) -> Value {
    let (k16, k32, k5) = (cx.i32(16), cx.i32(32), cx.i32(5));
    let is16 = cx.b.cmp(Pred::IEq, width, k16);
    let ten = cx.i32(10);
    let narrow = cx.b.bin(BinOp::Sub, width, k5);
    let mbits = cx.b.select(is16, ten, narrow);
    let k15 = cx.i32(15);
    let sign = cx.b.bin(BinOp::LShr, u, k15);
    let one = cx.i32(1);
    let sign = cx.b.bin(BinOp::And, sign, one);
    let zero = cx.i32(0);
    let sign = cx.b.select(is16, sign, zero);
    let k31 = cx.i32(31);
    let sign = cx.b.bin(BinOp::Shl, sign, k31);
    let mshift = cx.b.bin(BinOp::And, mbits, k31);
    let e = cx.b.bin(BinOp::LShr, u, mshift);
    let e = cx.b.bin(BinOp::And, e, k31);
    let mmask = cx.b.bin(BinOp::Shl, one, mshift);
    let mmask = cx.b.bin(BinOp::Sub, mmask, one);
    let m = cx.b.bin(BinOp::And, u, mmask);
    let k23 = cx.i32(23);
    let up = cx.b.bin(BinOp::Sub, k23, mbits);
    let up = cx.b.bin(BinOp::And, up, k31);
    let mant = cx.b.bin(BinOp::Shl, m, up);
    let k112 = cx.i32(112);
    let exp = cx.b.bin(BinOp::Add, e, k112);
    let exp = cx.b.bin(BinOp::Shl, exp, k23);
    let normal = cx.b.bin(BinOp::Or, exp, mant);
    let inf = cx.i32(0x7F80_0000);
    let special = cx.b.bin(BinOp::Or, inf, mant);
    let mf = cx.b.cast(CastOp::UIToFP, m, cx.t.f32);
    let k = cx.i32(-14i64 + 127);
    let scale = cx.b.bin(BinOp::Sub, k, mbits);
    let scale = cx.b.bin(BinOp::Shl, scale, k23);
    let scale = cx.bitcast(scale, cx.t.f32);
    let tiny = cx.b.bin(BinOp::Mul, mf, scale);
    let tiny = cx.bitcast(tiny, cx.t.i32);
    let is_zero = cx.b.cmp(Pred::IEq, e, zero);
    let is_top = cx.b.cmp(Pred::IEq, e, k31);
    let v = cx.b.select(is_top, special, normal);
    let v = cx.b.select(is_zero, tiny, v);
    let v = cx.b.bin(BinOp::Or, v, sign);
    let is32 = cx.b.cmp(Pred::IEq, width, k32);
    cx.b.select(is32, u, v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`ratio`]'s steps on the CPU, one for one: a mirror that must be kept in step with it. The emitted IR is checked
    /// by the `norm-values` dispatch cases, which run every 8- and 16-bit value through it.
    fn ratio_bits(num: u32, den: u32) -> u32 {
        if num == 0 {
            return 0;
        }
        let den = den.max(1);
        let n = u64::from(num) << 40;
        let (q, r) = (n / u64::from(den), n % u64::from(den));
        let (lo, hi) = (q as u32, (q >> 32) as u32);
        let msb = if hi != 0 { 63 - hi.leading_zeros() } else { 31 - lo.leading_zeros() };
        let shift = msb.wrapping_sub(23);
        let m = q >> shift;
        let below = (1u64 << shift) - 1;
        let (rem, half) = (q & below, (below >> 1) + 1);
        let up = rem > half || (rem == half && (r != 0 || m & 1 == 1));
        let m = (m as u32).wrapping_add(up.into());
        shift.wrapping_add(110).wrapping_shl(23).wrapping_add(m.wrapping_sub(1 << 23))
    }

    /// Every UNORM value of 2 to 16 bits and every SNORM magnitude: the method [`ratio`] emits (through its mirror) is
    /// IEEE division, rounded to nearest even.
    #[test]
    fn the_integer_conversion_is_correctly_rounded_division() {
        for n in 2..=16u32 {
            for den in [(1u32 << n) - 1, (1u32 << (n - 1)) - 1] {
                for num in 0..=den {
                    assert_eq!(ratio_bits(num, den), (num as f32 / den as f32).to_bits(), "{num} / {den}");
                }
            }
        }
    }

    #[test]
    fn every_format_has_a_layout_that_fits_its_tables() {
        assert_eq!(format(1), Some((1, UNORM)));
        assert_eq!(format(22), Some((4, FLOAT)));
        assert_eq!(format(36), Some((6, FLOAT)));
        assert_eq!(format(50), Some((9, UNORM)));
        assert_eq!(format(56), Some((10, UNORM)));
        assert_eq!(format(77), Some((14, FLOAT)));
        assert_eq!((format(0), format(LAST + 1)), (None, None));
        for l in 0..LAYOUTS.len() as u8 {
            let end = LAYOUTS[usize::from(l)].iter().map(|&(at, w)| at + w).max().unwrap_or(0);
            assert!(end <= 128 && LAYOUTS[usize::from(l)].iter().all(|&(at, w)| at / 32 == (at + w - 1) / 32));
            assert_eq!(bytes(l) * 8, u32::from(end));
        }
        let (formats, layouts) = tables();
        assert_eq!((formats.len(), layouts.len()), (10, 15));
    }
}
