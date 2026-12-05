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
//!
//! A typed store packs the other way: UNORM and SNORM clamped to [0, 1] or [-1, 1] (a NaN 0), scaled and rounded to
//! nearest even, exactly, in integers; USCALED and SSCALED rounded to nearest even and clamped to the integer's range (a
//! NaN 0); UINT and SINT the low bits of the integer; FLOAT rounded to nearest even, past the largest finite value
//! infinity, a NaN kept as one with the top bits of its payload, and a negative value 0 in the unsigned 11- and 10-bit
//! ones.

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

/// The element bytes of format `value`; `None` for no format.
pub fn element_bytes(value: u32) -> Option<u32> {
    format(value).map(|(layout, _)| bytes(layout))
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

    /// The width in bits of its channel `c` (i32, below 4), 0 past its channels.
    pub fn width(&self, cx: &mut Ctx<'_, '_>, c: Value) -> Value {
        let k = cx.i32(13);
        let shift = cx.b.bin(BinOp::Mul, c, k);
        let k = cx.i32(15);
        let shift = cx.b.bin(BinOp::Add, shift, k);
        let i64_ty = cx.i64_ty();
        let shift = cx.zext(shift, i64_ty);
        let field = cx.b.bin(BinOp::LShr, self.layout, shift);
        let field = cx.b.cast(CastOp::Trunc, field, cx.t.i32);
        let k = cx.i32(0x3F);
        cx.b.bin(BinOp::And, field, k)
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

    /// The element's four dwords (its first byte at bit 0) holding `values` (i32 bits) as its channels, each packed as
    /// the number format says; values past the layout's channels are dropped.
    pub fn pack(&self, cx: &mut Ctx<'_, '_>, values: &[Value; 4]) -> [Value; 4] {
        let k = cx.i64(7);
        let count = cx.b.bin(BinOp::And, self.layout, k);
        let count = cx.b.cast(CastOp::Trunc, count, cx.t.i32);
        let zero = cx.i32(0);
        let mut out = [zero; 4];
        for (c, &value) in values.iter().enumerate() {
            let k = cx.i64((8 + 13 * c) as i64);
            let field = cx.b.bin(BinOp::LShr, self.layout, k);
            let field = cx.b.cast(CastOp::Trunc, field, cx.t.i32);
            let k = cx.i32(0x7F);
            let at = cx.b.bin(BinOp::And, field, k);
            let k = cx.i32(7);
            let width = cx.b.bin(BinOp::LShr, field, k);
            let k = cx.i32(0x3F);
            let width = cx.b.bin(BinOp::And, width, k);
            let bits = self.convert_out(cx, value, width);
            let k = cx.i32(31);
            let shift = cx.b.bin(BinOp::And, at, k);
            let placed = cx.b.bin(BinOp::Shl, bits, shift);
            let k = cx.i32(5);
            let index = cx.b.bin(BinOp::LShr, at, k);
            let k = cx.i32(c as i64);
            let present = cx.b.cmp(Pred::IUlt, k, count);
            for (i, word) in out.iter_mut().enumerate() {
                let k = cx.i32(i as i64);
                let is = cx.b.cmp(Pred::IEq, index, k);
                let is = cx.b.bin(BinOp::And, is, present);
                let v = cx.b.select(is, placed, zero);
                *word = cx.b.bin(BinOp::Or, *word, v);
            }
        }
        out
    }

    /// Channel value `v` (i32 bits: a float, or an integer for UINT and SINT) as the number format packs it into
    /// `width` bits, in the low bits of an i32 with the rest 0.
    fn convert_out(&self, cx: &mut Ctx<'_, '_>, v: Value, width: Value) -> Value {
        let (zero, one, all) = (cx.i32(0), cx.i32(1), cx.i32(-1));
        let k32 = cx.i32(32);
        let wide = cx.b.cmp(Pred::IEq, width, k32);
        let k31 = cx.i32(31);
        let w31 = cx.b.bin(BinOp::And, width, k31);
        let below = cx.b.bin(BinOp::Shl, one, w31);
        let below = cx.b.bin(BinOp::Sub, below, one);
        let mask = cx.b.select(wide, all, below);
        let half = cx.b.bin(BinOp::LShr, mask, one);
        let negative = cx.b.cmp(Pred::ISlt, v, zero);
        let k = cx.i32(0x7FFF_FFFF);
        let magnitude = cx.b.bin(BinOp::And, v, k);
        let unorm = norm_out(cx, magnitude, mask);
        let unorm = cx.b.select(negative, zero, unorm);
        let snorm = norm_out(cx, magnitude, half);
        let minus = cx.b.bin(BinOp::Sub, zero, snorm);
        let snorm = cx.b.select(negative, minus, snorm);
        let f = cx.bitcast(v, cx.t.f32);
        let rounded = cx.op_call("dx.op.unary.f32", 26, cx.t.f32, &[cx.t.f32], super::RN, &[f]);
        let nan = cx.b.cmp(Pred::FUno, f, f);
        let scaled = |cx: &mut Ctx<'_, '_>, lo: Value, hi: Value, signed: bool| {
            let (from, to) = if signed { (CastOp::SIToFP, CastOp::FPToSI) } else { (CastOp::UIToFP, CastOp::FPToUI) };
            let (lo_f, hi_f) = (cx.b.cast(from, lo, cx.t.f32), cx.b.cast(from, hi, cx.t.f32));
            let under = cx.b.cmp(Pred::FOlt, rounded, lo_f);
            let x = cx.b.select(under, lo_f, rounded);
            let over = cx.b.cmp(Pred::FOgt, x, hi_f);
            let x = cx.b.select(over, hi_f, x);
            let x = cx.b.select(nan, lo_f, x);
            let x = cx.b.cast(to, x, cx.t.i32);
            cx.b.select(nan, zero, x)
        };
        let uscaled = scaled(cx, zero, mask, false);
        let low = cx.b.bin(BinOp::Xor, half, all);
        let sscaled = scaled(cx, low, half, true);
        let float = small_float_out(cx, v, width);
        let options = [(UNORM, unorm), (SNORM, snorm), (USCALED, uscaled), (SSCALED, sscaled), (UINT, v), (SINT, v), (FLOAT, float)];
        let mut out = zero;
        for (nf, x) in options {
            let k = cx.i32(nf.into());
            let is = cx.b.cmp(Pred::IEq, self.nf, k);
            out = cx.b.select(is, x, out);
        }
        cx.b.bin(BinOp::And, out, mask)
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

/// The non-negative float `a` (i32 bits, the sign clear) clamped to [0, 1], times `max` (below 2^16) and rounded to
/// nearest even, exactly: its significand times `max` is at most 40 bits, shifted down by its exponent with the bits
/// shifted out deciding the rounding. A NaN gives 0.
fn norm_out(cx: &mut Ctx<'_, '_>, a: Value, max: Value) -> Value {
    let i64_ty = cx.i64_ty();
    let k = cx.i32(0x7F80_0000);
    let nan = cx.b.cmp(Pred::IUgt, a, k);
    let k = cx.i32(0x3F80_0000);
    let whole = cx.b.cmp(Pred::IUge, a, k);
    let k23 = cx.i32(23);
    let e = cx.b.bin(BinOp::LShr, a, k23);
    let k = cx.i32(0x7F_FFFF);
    let m = cx.b.bin(BinOp::And, a, k);
    let k = cx.i32(0x80_0000);
    let m = cx.b.bin(BinOp::Or, m, k);
    let (m, wide) = (cx.zext(m, i64_ty), cx.zext(max, i64_ty));
    let product = cx.b.bin(BinOp::Mul, m, wide);
    let k = cx.i32(150);
    let shift = cx.b.bin(BinOp::Sub, k, e);
    let k = cx.i32(63);
    let shift = cx.op_call("dx.op.binary.i32", 40, cx.t.i32, &[cx.t.i32, cx.t.i32], super::RN, &[shift, k]);
    let shift = cx.zext(shift, i64_ty);
    let q = cx.b.bin(BinOp::LShr, product, shift);
    let one = cx.i64(1);
    let below = cx.b.bin(BinOp::Shl, one, shift);
    let below = cx.b.bin(BinOp::Sub, below, one);
    let rest = cx.b.bin(BinOp::And, product, below);
    let half = cx.b.bin(BinOp::LShr, below, one);
    let half = cx.b.bin(BinOp::Add, half, one);
    let over = cx.b.cmp(Pred::IUgt, rest, half);
    let tie = cx.b.cmp(Pred::IEq, rest, half);
    let odd = cx.b.bin(BinOp::And, q, one);
    let zero64 = cx.i64(0);
    let odd = cx.b.cmp(Pred::INe, odd, zero64);
    let tie_up = cx.b.bin(BinOp::And, tie, odd);
    let up = cx.b.bin(BinOp::Or, over, tie_up);
    let q = cx.b.cast(CastOp::Trunc, q, cx.t.i32);
    let up = cx.zext(up, cx.t.i32);
    let r = cx.b.bin(BinOp::Add, q, up);
    let r = cx.b.select(whole, max, r);
    let zero = cx.i32(0);
    cx.b.select(nan, zero, r)
}

/// fp32 `v` (i32 bits) as a float of `width` bits (32, or 16, 11 and 10 with 5 exponent bits, a sign only at 16), rounded
/// to nearest even: past the largest finite value infinity, below the smallest denormal's half 0, a NaN a quiet NaN
/// with the top bits of its payload, and a negative value 0 where there is no sign.
fn small_float_out(cx: &mut Ctx<'_, '_>, v: Value, width: Value) -> Value {
    let (zero, one) = (cx.i32(0), cx.i32(1));
    let (k16, k32, k5, k31) = (cx.i32(16), cx.i32(32), cx.i32(5), cx.i32(31));
    let is16 = cx.b.cmp(Pred::IEq, width, k16);
    let ten = cx.i32(10);
    let narrow = cx.b.bin(BinOp::Sub, width, k5);
    let mbits = cx.b.select(is16, ten, narrow);
    let k = cx.i32(0x7FFF_FFFF);
    let a = cx.b.bin(BinOp::And, v, k);
    let negative = cx.b.cmp(Pred::ISlt, v, zero);
    let k = cx.i32(0x7F80_0000);
    let nan = cx.b.cmp(Pred::IUgt, a, k);
    let k23 = cx.i32(23);
    let drop = cx.b.bin(BinOp::Sub, k23, mbits);
    let drop = cx.b.bin(BinOp::And, drop, k31);
    let top = cx.b.bin(BinOp::Shl, k31, mbits);
    let quiet_at = cx.b.bin(BinOp::Sub, mbits, one);
    let quiet_at = cx.b.bin(BinOp::And, quiet_at, k31);
    let quiet = cx.b.bin(BinOp::Shl, one, quiet_at);
    let payload_mask = cx.b.bin(BinOp::Sub, quiet, one);
    let payload = cx.b.bin(BinOp::LShr, a, drop);
    let payload = cx.b.bin(BinOp::And, payload, payload_mask);
    let nan_bits = cx.b.bin(BinOp::Or, top, quiet);
    let nan_bits = cx.b.bin(BinOp::Or, nan_bits, payload);
    let odd = cx.b.bin(BinOp::LShr, a, drop);
    let odd = cx.b.bin(BinOp::And, odd, one);
    let round_at = cx.b.bin(BinOp::Sub, drop, one);
    let round_at = cx.b.bin(BinOp::And, round_at, k31);
    let round = cx.b.bin(BinOp::Shl, one, round_at);
    let round = cx.b.bin(BinOp::Sub, round, one);
    let r = cx.b.bin(BinOp::Add, a, round);
    let r = cx.b.bin(BinOp::Add, r, odd);
    let rebias = cx.i32(0x3800_0000);
    let r = cx.b.bin(BinOp::Sub, r, rebias);
    let normal = cx.b.bin(BinOp::LShr, r, drop);
    let e = cx.b.bin(BinOp::LShr, a, k23);
    let k = cx.i32(0x7F_FFFF);
    let mant = cx.b.bin(BinOp::And, a, k);
    let k = cx.i32(0x80_0000);
    let mant = cx.b.bin(BinOp::Or, mant, k);
    let k = cx.i32(136);
    let shift = cx.b.bin(BinOp::Sub, k, mbits);
    let shift = cx.b.bin(BinOp::Sub, shift, e);
    let shift = cx.op_call("dx.op.binary.i32", 40, cx.t.i32, &[cx.t.i32, cx.t.i32], super::RN, &[shift, k31]);
    let q = cx.b.bin(BinOp::LShr, mant, shift);
    let unit = cx.b.bin(BinOp::Shl, one, shift);
    let below = cx.b.bin(BinOp::Sub, unit, one);
    let rest = cx.b.bin(BinOp::And, mant, below);
    let half = cx.b.bin(BinOp::LShr, unit, one);
    let over = cx.b.cmp(Pred::IUgt, rest, half);
    let tie = cx.b.cmp(Pred::IEq, rest, half);
    let q_odd = cx.b.bin(BinOp::And, q, one);
    let q_odd = cx.b.cmp(Pred::INe, q_odd, zero);
    let tie_up = cx.b.bin(BinOp::And, tie, q_odd);
    let up = cx.b.bin(BinOp::Or, over, tie_up);
    let up = cx.zext(up, cx.t.i32);
    let tiny = cx.b.bin(BinOp::Add, q, up);
    let k = cx.i32(0x3880_0000);
    let is_normal = cx.b.cmp(Pred::IUge, a, k);
    let h = cx.b.select(is_normal, normal, tiny);
    let k = cx.i32(2);
    let ones = cx.b.bin(BinOp::Shl, k, mbits);
    let ones = cx.b.bin(BinOp::Sub, ones, one);
    let ones = cx.b.bin(BinOp::Shl, ones, round_at);
    let k = cx.i32(0x4700_0000);
    let limit = cx.b.bin(BinOp::Or, k, ones);
    let is_inf = cx.b.cmp(Pred::IUge, a, limit);
    let h = cx.b.select(is_inf, top, h);
    let h = cx.b.select(nan, nan_bits, h);
    let sign = cx.b.bin(BinOp::LShr, v, k16);
    let k = cx.i32(0x8000);
    let sign = cx.b.bin(BinOp::And, sign, k);
    let signed = cx.b.bin(BinOp::Or, h, sign);
    let yes = cx.b.module.i1(true);
    let not_nan = cx.b.bin(BinOp::Xor, nan, yes);
    let dropped = cx.b.bin(BinOp::And, negative, not_nan);
    let unsigned = cx.b.select(dropped, zero, h);
    let h = cx.b.select(is16, signed, unsigned);
    let is32 = cx.b.cmp(Pred::IEq, width, k32);
    cx.b.select(is32, v, h)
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

    /// [`norm_out`]'s steps on the CPU, one for one: a mirror that must be kept in step with it.
    fn norm_out_bits(a: u32, max: u32) -> u32 {
        let (nan, whole) = (a > 0x7F80_0000, a >= 0x3F80_0000);
        let (e, m) = (a >> 23, a & 0x7F_FFFF | 0x80_0000);
        let product = u64::from(m) * u64::from(max);
        let shift = 150u32.wrapping_sub(e).min(63);
        let q = product >> shift;
        let below = (1u64 << shift) - 1;
        let (rest, half) = (product & below, (below >> 1) + 1);
        let up = rest > half || (rest == half && q & 1 == 1);
        let r = (q as u32).wrapping_add(up.into());
        if nan {
            0
        } else if whole {
            max
        } else {
            r
        }
    }

    /// [`small_float_out`]'s steps on the CPU, one for one: a mirror that must be kept in step with it.
    fn small_float_out_bits(v: u32, width: u32) -> u32 {
        let mbits = if width == 16 { 10 } else { width.wrapping_sub(5) };
        let a = v & 0x7FFF_FFFF;
        let nan = a > 0x7F80_0000;
        let drop = 23u32.wrapping_sub(mbits) & 31;
        let top = 31u32.wrapping_shl(mbits);
        let quiet = 1u32 << (mbits.wrapping_sub(1) & 31);
        let nan_bits = top | quiet | (a >> drop & (quiet - 1));
        let round_at = drop.wrapping_sub(1) & 31;
        let r = a.wrapping_add((1 << round_at) - 1).wrapping_add(a >> drop & 1).wrapping_sub(0x3800_0000);
        let normal = r >> drop;
        let (e, mant) = (a >> 23, a & 0x7F_FFFF | 0x80_0000);
        let shift = 136u32.wrapping_sub(mbits).wrapping_sub(e).min(31);
        let q = mant >> shift;
        let unit = 1u32 << shift;
        let (rest, half) = (mant & (unit - 1), unit >> 1);
        let tiny = q + u32::from(rest > half || (rest == half && q & 1 == 1));
        let mut h = if a >= 0x3880_0000 { normal } else { tiny };
        let limit = 0x4700_0000 | ((2u32 << mbits) - 1).wrapping_shl(round_at);
        if a >= limit {
            h = top;
        }
        if nan {
            h = nan_bits;
        }
        let h = if width == 16 {
            h | (v >> 16 & 0x8000)
        } else if (v as i32) < 0 && !nan {
            0
        } else {
            h
        };
        if width == 32 { v } else { h }
    }

    /// The float of `mbits` mantissa bits and 5 exponent bits nearest `x`, ties to even, counted in fp64 by its binade's
    /// unit: another method than the one [`small_float_out`] emits.
    fn nearest(x: f32, mbits: i32, signed: bool) -> u32 {
        let sign = if signed && x.is_sign_negative() { 1 << (mbits + 5) } else { 0 };
        if x.is_nan() {
            return sign | 31 << mbits | 1 << (mbits - 1) | (x.to_bits() >> (23 - mbits) & ((1 << (mbits - 1)) - 1));
        }
        if !signed && x.is_sign_negative() {
            return 0;
        }
        let f = f64::from(x).abs();
        if f.is_infinite() {
            return sign | 31 << mbits;
        }
        let normal = f >= 2f64.powi(-14);
        let binade = ((f.to_bits() >> 52) & 0x7FF) as i32 - 1023;
        let unit = 2f64.powi(if normal { binade } else { -14 } - mbits);
        let n = (f / unit).round_ties_even() as u32;
        let bits = if normal { (((binade + 15) as u32) << mbits) + n - (1 << mbits) } else { n };
        sign | bits.min(31 << mbits)
    }

    /// The method [`norm_out`] emits (through its mirror) is fp64 scaling rounded to nearest even, for every UNORM and
    /// SNORM width, at random floats, near every value of 8 and 16 bits and at the ends.
    #[test]
    fn packing_norms_rounds_the_exact_product_to_nearest_even() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u32
        };
        for max in [3u32, 1, 127, 255, 511, 1023, 32767, 65535] {
            let mut inputs: Vec<u32> = (0..20_000).map(|_| next() % 0x3FA0_0000).collect();
            for k in 0..=max.min(4096) {
                let f = (k as f32 / max as f32).to_bits();
                inputs.extend((f.saturating_sub(3)..=f + 3).filter(|&b| b <= 0x3F80_0000));
                let tie = ((k as f64 + 0.5) / max as f64) as f32;
                inputs.extend([tie.to_bits().saturating_sub(1), tie.to_bits(), tie.to_bits() + 1]);
            }
            inputs.extend([0, 1, 0x3F80_0000, 0x3F80_0001, 0x7F80_0000, 0x7FC0_0000, 0x0080_0000]);
            for a in inputs {
                let f = f64::from(f32::from_bits(a));
                let want = if f.is_nan() { 0 } else { (f.clamp(0.0, 1.0) * f64::from(max)).round_ties_even() as u32 };
                assert_eq!(norm_out_bits(a, max), want, "{a:#x} * {max}");
            }
        }
    }

    /// The method [`small_float_out`] emits (through its mirror) gives the nearest 16-, 11- and 10-bit float, ties to
    /// even, at every 1021st fp32 value of both signs and around every boundary of each width's binades.
    #[test]
    fn packing_small_floats_rounds_to_nearest_even() {
        for (width, mbits) in [(16u32, 10i32), (11, 6), (10, 5)] {
            let mut inputs: Vec<u32> = (0..u32::MAX / 1021).map(|i| i * 1021).collect();
            for e in 100u32..=145 {
                for m in [0u32, 1, 0x7F_FFFF, 0x7F_FFFE] {
                    let b = e << 23 | m;
                    inputs.extend([b, b | 0x8000_0000]);
                }
                for k in 0..(1u32 << mbits) {
                    let tie = e << 23 | (2 * k + 1) << (22 - mbits as u32);
                    inputs.extend([tie - 1, tie, tie + 1]);
                }
            }
            for v in inputs {
                assert_eq!(small_float_out_bits(v, width), nearest(f32::from_bits(v), mbits, width == 16), "{v:#x} to {width} bits");
            }
            assert_eq!(small_float_out_bits(0xDEAD_BEEF, 32), 0xDEAD_BEEF);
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
