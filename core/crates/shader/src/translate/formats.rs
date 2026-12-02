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
    nf: Value,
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
        let maxf = cx.b.cast(CastOp::UIToFP, mask, f32);
        let unorm = cx.b.bin(BinOp::SDiv, uf, maxf);
        let half = cx.b.bin(BinOp::LShr, mask, one);
        let halff = cx.b.cast(CastOp::UIToFP, half, f32);
        let snorm = cx.b.bin(BinOp::SDiv, sf, halff);
        let least = cx.b.bin(BinOp::Sub, zero, half);
        let below_least = cx.b.cmp(Pred::ISlt, s, least);
        let minus_one = cx.f32(-1.0);
        let snorm = cx.b.select(below_least, minus_one, snorm);
        let float = small_float(cx, u, width);
        let bits = |cx: &mut Ctx<'_, '_>, v| cx.bitcast(v, cx.t.i32);
        let options = [
            (UNORM, bits(cx, unorm)),
            (SNORM, bits(cx, snorm)),
            (USCALED, bits(cx, uf)),
            (SSCALED, bits(cx, sf)),
            (UINT, u),
            (SINT, s),
            (FLOAT, float),
        ];
        let mut out = zero;
        for (nf, v) in options {
            let k = cx.i32(nf.into());
            let is = cx.b.cmp(Pred::IEq, self.nf, k);
            out = cx.b.select(is, v, out);
        }
        out
    }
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
