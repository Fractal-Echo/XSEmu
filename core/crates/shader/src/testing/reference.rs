//! A reference interpreter of GFX10 compute programs, for checking what the translator writes against: one console wave
//! at a time, its scalar state and each lane's VGPRs, written from the ISA's description of each operation and not from
//! the translator's lowering. It takes the scalar and vector ALU operations the dispatch tests use and refuses the rest
//! by name. Waves run one after another, lanes in order: a program whose lanes or waves write the same memory gets one
//! order of the writes, so the cases keep such writes to atomics that don't depend on it.

use super::half_float as hf;
use crate::container::Wave;
use crate::container::native::ExportFormat;
use crate::isa::{Buf, Dpp, Ds, Exp, Fields, Flat, Mimg, Op, Operand, Sdwa, Smem, Valu, ValuEnc, decode};

/// What a dispatch runs: groups along x of `threads` console threads each, `user_data` in the user SGPRs, the group's x
/// id in the SGPR after them, a compute program's thread-group info (TG_SIZE: the group's wave count in bits 0-5, the
/// wave's index in bits 6-11 and 20-24) in the next, and the thread's index in `v0`; with `compute`, its
/// COMPUTE_PGM_RSRC2's system SGPRs (the group's id on each enabled axis, y and z 0, then the thread-group info) and
/// its group's thread ids in `v0` to `v2` instead, `threads` being the group's size.
pub struct Dispatch<'a> {
    pub code: &'a [u32],
    pub wave: Wave,
    /// A pixel program: each thread is a pixel in a wave of its own, the only lane of it in EXEC (lane-local programs
    /// alone compute the same whatever other pixels share their wave), with its system values and attributes.
    pub pixel: Option<&'a super::Pixels>,
    /// The host's dump, for a pixel program's seeded VGPRs.
    pub got: Option<&'a [u32]>,
    pub threads: u32,
    pub groups: u32,
    pub user_data: &'a [u32],
    pub dump: &'a [Operand],
    /// Title memory: ranges of bytes at their GPU addresses. Every other byte reads 0 and drops what is written.
    pub memory: &'a [(u64, Vec<u8>)],
    /// The program's LDS allocation: each group's starts as zeros.
    pub lds_bytes: u32,
    pub compute: Option<&'a crate::container::native::ComputeIo>,
}

/// The dump the translated program writes for the same dispatch: `dump[k]` of thread `t` of group `g` at dword
/// `(g * threads + t) * dump.len() + k`; `None` where the program never wrote that register in that thread (its value
/// is undefined, on the console as in the translation).
pub fn run(d: &Dispatch<'_>) -> Result<Ran, String> {
    let lanes = if d.wave == Wave::W64 { 64 } else { 32 };
    let mut memory = d.memory.to_vec();
    let per = d.dump.len();
    let mut out = vec![None; (d.groups * d.threads) as usize * per];
    let mut visited = vec![false; d.code.len()];
    let mut pixels = Vec::new();
    for g in 0..d.groups {
        let (waves, per_wave) = if d.pixel.is_some() { (d.threads, 1) } else { (d.threads.div_ceil(lanes), lanes) };
        let mut states = Vec::new();
        for w in 0..waves {
            let mut st = State::new(lanes as usize);
            if let Some(px) = d.pixel {
                st.attributes = px.attributes.clone();
                st.flat = px.flat;
                st.pixel = true;
                st.export_formats = px.exports;
            }
            let info = (d.pixel.is_none()).then_some(waves | w << 6 | w << 20);
            match d.compute {
                Some(io) => {
                    for (i, &u) in d.user_data.iter().take(io.user_sgprs().into()).enumerate() {
                        st.swrite(Operand::Sgpr(i as u8), u)?;
                    }
                    let (ids, tg_size) = io.system_sgprs();
                    for (s, u) in ids.iter().zip([g, 0, 0]).filter_map(|(s, u)| s.map(|s| (s, u))) {
                        st.swrite(Operand::Sgpr(s), u)?;
                    }
                    if let (Some(s), Some(info)) = (tg_size, info) {
                        st.swrite(Operand::Sgpr(s), info)?;
                    }
                }
                None => {
                    for (i, &u) in d.user_data.iter().chain([g].iter()).chain(info.iter()).enumerate() {
                        st.swrite(Operand::Sgpr(i as u8), u)?;
                    }
                }
            }
            let mut exec = 0u64;
            for l in 0..per_wave {
                let t = w * per_wave + l;
                let ids = match d.compute {
                    Some(io) => {
                        let [x, y, _] = io.threads;
                        [t % x, t / x % y, t / (x * y)]
                    }
                    None => [t, 0, 0],
                };
                let given = d.compute.map_or(1, |io| io.thread_id_vgprs());
                for (axis, id) in ids.into_iter().enumerate().take(given.into()) {
                    st.v[l as usize][axis] = id;
                    st.vdef[l as usize][axis] = true;
                }
                if t < d.threads {
                    exec |= 1 << l;
                }
            }
            if let Some(px) = d.pixel {
                st.pixel_inputs(px, w, d.dump, d.got)?;
            }
            st.set_mask(EXEC, exec);
            states.push(st);
        }
        let mut lds = vec![0u8; d.lds_bytes as usize];
        let mut ended = vec![false; states.len()];
        while ended.contains(&false) {
            for (st, ended) in states.iter_mut().zip(&mut ended).filter(|(_, e)| !**e) {
                *ended = st.run(d.code, &mut memory, &mut lds, &mut visited)?;
            }
        }
        for (w, st) in (0..waves).zip(&states) {
            if d.pixel.is_some() {
                pixels.push(st.exported.clone());
            }
            for l in 0..per_wave {
                let t = w * per_wave + l;
                if t >= d.threads {
                    continue;
                }
                for (k, &o) in d.dump.iter().enumerate() {
                    out[(g * d.threads + t) as usize * per + k] = st.defined(o, l as usize).then(|| st.vread(o, l as usize)).transpose()?;
                }
            }
        }
    }
    let visited = visited.into_iter().filter(|&v| v).count();
    Ok(Ran { dump: out, memory: memory.into_iter().map(|(_, bytes)| bytes).collect(), pixels, visited })
}

/// What a dispatch leaves: the dump, each range of title memory's bytes after it, and a pixel program's exports, by
/// pixel.
pub struct Ran {
    pub dump: Vec<Option<u32>>,
    pub memory: Vec<Vec<u8>>,
    pub pixels: Vec<Exported>,
    /// The instructions any wave ran, each once.
    pub visited: usize,
}

/// What a pixel exports: each colour target's components and depth (`values[8]`), `None` where it never exported that
/// component, and whether it's kept: in EXEC at its last export with the valid-mask bit, or kept if it has none.
#[derive(Clone, Debug, PartialEq)]
pub struct Exported {
    pub values: [[Option<u32>; 4]; 9],
    pub kept: bool,
}

impl Default for Exported {
    fn default() -> Self {
        Exported { values: [[None; 4]; 9], kept: true }
    }
}

/// The dword of title memory at `a`: bytes outside `memory`'s ranges, and every address past 47 bits, read 0.
fn dword(memory: &[(u64, Vec<u8>)], a: u64) -> u32 {
    if a >= 1 << 47 {
        return 0;
    }
    let byte = |a: u64| {
        memory.iter().find(|(at, bytes)| a >= *at && a - at < bytes.len() as u64).map_or(0, |(at, bytes)| bytes[(a - at) as usize])
    };
    u32::from_le_bytes([byte(a), byte(a + 1), byte(a + 2), byte(a + 3)])
}

/// Whether a range holds all four bytes at `a`.
fn held(memory: &[(u64, Vec<u8>)], a: u64) -> bool {
    a < 1 << 47 && memory.iter().any(|(at, bytes)| a >= *at && a + 4 <= at + bytes.len() as u64)
}

/// Writes the dword at `a`, byte by byte where a range holds the byte (none past 47 bits).
fn store(memory: &mut [(u64, Vec<u8>)], a: u64, v: u32) {
    if a >= 1 << 47 {
        return;
    }
    for (k, byte) in v.to_le_bytes().into_iter().enumerate() {
        let a = a + k as u64;
        if let Some((at, bytes)) = memory.iter_mut().find(|(at, bytes)| a >= *at && a - *at < bytes.len() as u64) {
            bytes[(a - *at) as usize] = byte;
        }
    }
}

/// A GFX10 buffer format (the unified 7-bit one): its channels' widths from the lowest bits up, and its number format.
/// AMD names layouts from the top bits down, so `10_11_11` is x 11, y 11, z 10 bits.
pub(super) fn buffer_format(value: u32) -> Option<(&'static [u32], &'static str)> {
    const SIX: &[&str] = &["unorm", "snorm", "uscaled", "sscaled", "uint", "sint"];
    const SEVEN: &[&str] = &["unorm", "snorm", "uscaled", "sscaled", "uint", "sint", "float"];
    const WIDE: &[&str] = &["uint", "sint", "float"];
    let layouts: [(&'static [u32], &'static [&'static str]); 14] = [
        (&[8], SIX),
        (&[16], SEVEN),
        (&[8, 8], SIX),
        (&[32], WIDE),
        (&[16, 16], SEVEN),
        (&[11, 11, 10], SEVEN),
        (&[10, 11, 11], SEVEN),
        (&[2, 10, 10, 10], SIX),
        (&[10, 10, 10, 2], SIX),
        (&[8, 8, 8, 8], SIX),
        (&[32, 32], WIDE),
        (&[16, 16, 16, 16], SEVEN),
        (&[32, 32, 32], WIDE),
        (&[32, 32, 32, 32], WIDE),
    ];
    layouts.into_iter().flat_map(|(w, ns)| ns.iter().map(move |&n| (w, n))).nth(value.checked_sub(1)? as usize)
}

/// A channel's `w` bits as its number format gives them, as 32 bits.
fn convert(x: u32, w: u32, number: &str) -> u32 {
    let signed = ((x << (32 - w)) as i32) >> (32 - w);
    let max = ((1u64 << w) - 1) as f32;
    match number {
        "unorm" => (x as f32 / max).to_bits(),
        "snorm" => (signed as f32 / ((1u64 << (w - 1)) - 1) as f32).max(-1.0).to_bits(),
        "uscaled" => (x as f32).to_bits(),
        "sscaled" => (signed as f32).to_bits(),
        "uint" => x,
        "sint" => signed as u32,
        _ if w == 32 => x,
        _ => {
            let (sign, mantissa) = if w == 16 { (x >> 15, 10) } else { (0, w - 5) };
            let e = x >> mantissa & 31;
            let m = x & ((1 << mantissa) - 1);
            let magnitude = match e {
                0 => (m as f32 * 2f32.powi(-14 - mantissa as i32)).to_bits(),
                31 => 0x7F80_0000 | m << (23 - mantissa),
                _ => (e + 112) << 23 | m << (23 - mantissa),
            };
            magnitude | sign << 31
        }
    }
}

/// A channel value `x` (a float's bits, or an integer for `uint` and `sint`) packed into `w` bits as its number format
/// stores it, in fp64 where the scaling is exact: the norms clamped, scaled and rounded to nearest even, the scaled
/// ones rounded to nearest even and clamped, NaN 0 in all four; integers wrapped to the width; floats rounded to
/// nearest even, past the largest finite value infinity, a NaN quieted with the top of its payload, a negative value 0
/// where there's no sign.
fn pack(x: u32, w: u32, number: &str) -> u32 {
    let mask = ((1u64 << w) - 1) as u32;
    let f = f64::from(f32::from_bits(x));
    let (max, half) = (f64::from(mask), f64::from(mask >> 1));
    let v = match number {
        _ if f.is_nan() && number != "float" && !number.ends_with("int") => 0,
        "unorm" => (f.clamp(0.0, 1.0) * max).round_ties_even() as u32,
        "snorm" => (f.clamp(-1.0, 1.0) * half).round_ties_even() as i32 as u32,
        "uscaled" => f.round_ties_even().clamp(0.0, max) as u32,
        "sscaled" => f.round_ties_even().clamp(-half - 1.0, half) as i32 as u32,
        "uint" | "sint" => x,
        _ if w == 32 => x,
        _ if w == 16 => u32::from(hf::narrow(f)),
        _ => {
            let m = w - 5;
            if f.is_nan() {
                31 << m | 1 << (m - 1) | (x >> (23 - m) & ((1 << (m - 1)) - 1))
            } else if f <= 0.0 {
                0
            } else if f.is_infinite() {
                31 << m
            } else {
                let normal = f >= 2f64.powi(-14);
                let binade = ((f.to_bits() >> 52) & 0x7FF) as i32 - 1023;
                let unit = 2f64.powi(if normal { binade } else { -14 } - m as i32);
                let n = (f / unit).round_ties_even() as u32;
                let bits = if normal { ((binade + 15) as u32) << m } else { 0 } + n - if normal { 1 << m } else { 0 };
                bits.min(31 << m)
            }
        }
    };
    v & mask
}

/// A vector memory operation: loads and stores of `n` dwords, and a 32-bit atomic's new value from the old one, the
/// source and the compare value.
#[derive(Clone, Copy)]
enum Kind {
    Load(u64),
    Store(u64),
    Atomic(fn(u32, u32, u32) -> u32),
    /// A typed load of that many channels: 32 bits each, or 16 two to a VGPR from the low half on, or one in the high
    /// half (none, or whether the high one).
    Format(usize, Option<bool>),
    /// A typed store of that many channels, from VGPRs as a typed load puts them.
    StoreFormat(usize, Option<bool>),
    /// A byte or short load: its bytes, whether it sign-extends, and the half it goes to (none for the whole VGPR, else
    /// whether the high one).
    Part(u64, bool, Option<bool>),
    /// A byte or short store: its bytes, and whether from the VGPR's high half.
    StorePart(u64, bool),
}

fn kind(name: &str, unit: &str) -> Result<Kind, String> {
    let op = name.strip_prefix(unit).ok_or_else(|| missing(name))?;
    let count = |rest: &str| -> Result<u64, String> {
        match rest {
            "" => Ok(1),
            _ => rest.strip_prefix('x').and_then(|n| n.parse().ok()).ok_or_else(|| missing(name)),
        }
    };
    for (prefix, typed) in [("load_format_", Kind::Format as fn(usize, Option<bool>) -> Kind), ("store_format_", Kind::StoreFormat)] {
        if let Some(rest) = op.strip_prefix(prefix) {
            let (half, rest) = match (rest.strip_prefix("d16_hi_"), rest.strip_prefix("d16_")) {
                (Some(rest), _) => (Some(true), rest),
                (None, Some(rest)) => (Some(false), rest),
                (None, None) => (None, rest),
            };
            return ["x", "xy", "xyz", "xyzw"].iter().position(|&c| c == rest).map(|n| typed(n + 1, half)).ok_or_else(|| missing(name));
        }
    }
    if let Some(rest) = op.strip_prefix("load_dword") {
        return count(rest).map(Kind::Load);
    }
    let part = match op {
        "load_ubyte" => Some(Kind::Part(1, false, None)),
        "load_sbyte" => Some(Kind::Part(1, true, None)),
        "load_ushort" => Some(Kind::Part(2, false, None)),
        "load_sshort" => Some(Kind::Part(2, true, None)),
        "load_ubyte_d16" => Some(Kind::Part(1, false, Some(false))),
        "load_ubyte_d16_hi" => Some(Kind::Part(1, false, Some(true))),
        "load_sbyte_d16" => Some(Kind::Part(1, true, Some(false))),
        "load_sbyte_d16_hi" => Some(Kind::Part(1, true, Some(true))),
        "load_short_d16" => Some(Kind::Part(2, false, Some(false))),
        "load_short_d16_hi" => Some(Kind::Part(2, false, Some(true))),
        "store_byte" => Some(Kind::StorePart(1, false)),
        "store_byte_d16_hi" => Some(Kind::StorePart(1, true)),
        "store_short" => Some(Kind::StorePart(2, false)),
        "store_short_d16_hi" => Some(Kind::StorePart(2, true)),
        _ => None,
    };
    if let Some(part) = part {
        return Ok(part);
    }
    if let Some(rest) = op.strip_prefix("store_dword") {
        return count(rest).map(Kind::Store);
    }
    let f: fn(u32, u32, u32) -> u32 = match op {
        "atomic_add" => |o, s, _| o.wrapping_add(s),
        "atomic_sub" => |o, s, _| o.wrapping_sub(s),
        "atomic_and" => |o, s, _| o & s,
        "atomic_or" => |o, s, _| o | s,
        "atomic_xor" => |o, s, _| o ^ s,
        "atomic_smin" => |o, s, _| (o as i32).min(s as i32) as u32,
        "atomic_smax" => |o, s, _| (o as i32).max(s as i32) as u32,
        "atomic_umin" => |o, s, _| o.min(s),
        "atomic_umax" => |o, s, _| o.max(s),
        "atomic_swap" => |_, s, _| s,
        "atomic_cmpswap" => |o, s, c| if o == c { s } else { o },
        "atomic_fmin" => |o, s, _| float_extreme(o, s, false),
        "atomic_fmax" => |o, s, _| float_extreme(o, s, true),
        _ => return err(missing(name)),
    };
    Ok(Kind::Atomic(f))
}

/// The fp32 minimum or maximum of memory's `o` and `s`, -0 below +0; a NaN on either side gives the other.
fn float_extreme(o: u32, s: u32, max: bool) -> u32 {
    let (a, b) = (f32::from_bits(o), f32::from_bits(s));
    if b.is_nan() {
        return o;
    }
    if a.is_nan() {
        return s;
    }
    let below = a < b || (a == b && a.is_sign_negative() && !b.is_sign_negative());
    if below != max { o } else { s }
}

const VCC: usize = 106;
const EXEC: usize = 126;
const STEPS: usize = 1 << 20;

struct State {
    lanes: usize,
    /// Scalar registers by operand code: SGPRs, VCC, trap temporaries, M0, EXEC.
    s: [u32; 128],
    scc: bool,
    v: Vec<[u32; 256]>,
    /// Which registers have been written: scalar ones, and each lane's VGPRs.
    sdef: [bool; 128],
    vdef: Vec<[bool; 256]>,
    /// A pixel program's attributes, at each vertex.
    attributes: Vec<[[f32; 4]; 3]>,
    /// The attributes shaded flat, a bit each: the provoking vertex's value at all three.
    flat: u32,
    /// Whether this is a pixel program's wave, its colour targets' export formats, and its one lane's exports.
    pixel: bool,
    export_formats: [ExportFormat; 8],
    exported: Exported,
    /// Source 0 of the current instruction as its DPP read it in each lane: `None` where the lane isn't written.
    dpp: Option<Vec<Option<u32>>>,
    /// The current instruction's SDWA selections.
    sdwa: Option<Sdwa>,
    /// The float mode (`MODE` bits 0-7) as written so far, and which of its bits a write has set.
    mode: u32,
    mode_known: u32,
    /// Where the wave continues: past the barrier it stopped at.
    pc: usize,
    /// The clock reads the wave has made ([`crate::binding::CLOCK_STEP`]).
    clock_reads: u64,
}

fn err<T>(what: impl std::fmt::Display) -> Result<T, String> {
    Err(what.to_string())
}

fn missing(name: &str) -> String {
    format!("{name} isn't in the reference")
}

/// The lane `ds_swizzle_b32` with `offset` reads for lane `i`.
fn swizzle_source(offset: u32, i: usize) -> usize {
    let i = i as u32;
    let mask = offset & 0x1F;
    let j = if offset >= 0xE000 {
        ((i & 0x1F).reverse_bits() >> 27) >> mask.count_ones() | i & mask
    } else if offset >= 0xC000 {
        let rotate = offset >> 5 & 0x1F;
        let moved = if offset & 0x400 != 0 { i.wrapping_sub(rotate) } else { i + rotate };
        i & mask | moved & !mask & 0x1F
    } else if offset & 0x8000 != 0 {
        i & !3 | offset >> (2 * (i & 3)) & 3
    } else {
        (i & mask | offset >> 5 & 0x1F) ^ (offset >> 10 & 0x1F)
    };
    (j & 0x1F | i & 0x20) as usize
}

/// A VOP3P source's 32 bits with its low and high 16 bits each taken from the low or the high half.
fn halves(x: u32, lo_high: bool, hi_high: bool) -> u32 {
    let lo = if lo_high { x >> 16 } else { x & 0xFFFF };
    let hi = if hi_high { x >> 16 } else { x & 0xFFFF };
    hi << 16 | lo
}

/// The RDNA2 ISA's integer dot products: `acc` plus the products of the `width`-bit elements of `a` and `b`, wrapping.
fn dot(a: u32, b: u32, acc: u32, width: u32, signed: bool) -> u32 {
    (0..32 / width).fold(acc, |sum, k| {
        let element = |x: u32| {
            let x = x >> (k * width) & (u32::MAX >> (32 - width));
            if signed { sext(x, width) } else { x as i32 }
        };
        sum.wrapping_add(element(a).wrapping_mul(element(b)) as u32)
    })
}

fn sext(x: u32, bits: u32) -> i32 {
    ((x << (32 - bits)) as i32) >> (32 - bits)
}

fn reg(o: Operand) -> Option<usize> {
    match o {
        Operand::Sgpr(_) | Operand::VccLo | Operand::VccHi | Operand::Ttmp(_) | Operand::M0 | Operand::ExecLo | Operand::ExecHi => {
            Some(o.code().into())
        }
        _ => None,
    }
}

fn logic(stem: &str, a: u64, b: u64) -> Option<u64> {
    Some(match stem {
        "and" => a & b,
        "or" => a | b,
        "xor" => a ^ b,
        "andn2" => a & !b,
        "orn2" => a | !b,
        "andn1" => !a & b,
        "orn1" => !a | b,
        "nand" => !(a & b),
        "nor" => !(a | b),
        "xnor" => !(a ^ b),
        _ => return None,
    })
}

/// A bit field of a `bits`-wide register: `width` bits from `offset`, sign-extended when `signed`. A signed field
/// reaching past the register's top takes the register's sign bit there.
fn bfe(x: u64, offset: u32, width: u32, signed: bool, bits: u32) -> u64 {
    if width == 0 {
        return 0;
    }
    let v = if signed { ((((x << (64 - bits)) as i64) >> (64 - bits)) >> offset) as u64 } else { x >> offset };
    if width >= 64 {
        return v;
    }
    let v = v & ((1u64 << width) - 1);
    if signed && (v >> (width - 1)) & 1 != 0 { v | (u64::MAX << width) } else { v }
}

fn first_set(x: u32) -> u32 {
    if x == 0 { u32::MAX } else { x.trailing_zeros() }
}

fn last_set(x: u32) -> u32 {
    if x == 0 { u32::MAX } else { x.leading_zeros() }
}

/// An SDWA selection's bit offset and width: bytes 0-3, words 0-1, the dword.
fn sdwa_part(sel: u8) -> Result<(u32, u32), String> {
    match sel {
        0..=3 => Ok((8 * u32::from(sel), 8)),
        4 | 5 => Ok((16 * u32::from(sel - 4), 16)),
        6 => Ok((0, 32)),
        _ => err(format!("SDWA selection {sel}")),
    }
}

/// Whether the operation's result is an fp32 value, which flushes when the float mode says so.
fn float_result(name: &str) -> bool {
    match name.strip_prefix("v_cvt_") {
        Some(rest) => rest.starts_with("f32_"),
        None => name.ends_with("_f32") && !name.starts_with("v_cmp") && !name.starts_with("v_frexp_exp"),
    }
}

/// A sample's or gather's form, from its name: whether it gathers, compares (`_c`) and has texel offsets (`_o`), and how
/// it picks its level: "" from derivatives, "b" with a bias, "d" from given derivatives, "l" at a given level, "lz" at
/// level 0. A level clamp (`_cl`) changes nothing on the one level the reference's images have.
struct SampleForm {
    gather: bool,
    compare: bool,
    offset: bool,
    lod: &'static str,
}

fn sample_form(name: &'static str) -> Option<SampleForm> {
    let (gather, rest) = match name.strip_prefix("image_gather4") {
        Some(rest) => (true, rest),
        None => (false, name.strip_prefix("image_sample")?),
    };
    let rest = rest.strip_prefix('_').unwrap_or(rest);
    let (rest, offset) = match rest.strip_suffix("_o").or(rest.strip_suffix('o').filter(|r| r.is_empty())) {
        Some(r) => (r, true),
        None => (rest, false),
    };
    let rest = match rest.strip_suffix("_cl") {
        Some(r) => r,
        None if rest == "cl" => "",
        None => rest,
    };
    let (lod, compare) = match rest.strip_prefix('c') {
        Some(r) if r.is_empty() || r.starts_with('_') => (r.trim_start_matches('_'), true),
        _ => (rest, false),
    };
    matches!(lod, "" | "b" | "d" | "l" | "lz").then_some(SampleForm { gather, compare, offset, lod })
}

/// A 64-bit scan's result: `found`, the bit's place, or -1 where `x` has no bit set.
fn scan64(x: u64, found: u32) -> u32 {
    if x == 0 { u32::MAX } else { found }
}

/// `v_cubeid_f32`, `v_cubesc_f32`, `v_cubetc_f32` and `v_cubema_f32` of the direction (x, y, z), as the ISA gives them:
/// the major axis z where |z| >= |x| and |z| >= |y|, else y where |y| >= |x|, else x; a coordinate is negative by its
/// sign.
fn cube(name: &str, x: f32, y: f32, z: f32) -> f32 {
    let neg = |c: f32| c.is_sign_negative();
    let face = |c: f32, positive: f32| if neg(c) { positive + 1.0 } else { positive };
    let axis = if z.abs() >= x.abs() && z.abs() >= y.abs() {
        2
    } else if y.abs() >= x.abs() {
        1
    } else {
        0
    };
    match (name, axis) {
        ("v_cubeid_f32", 2) => face(z, 4.0),
        ("v_cubeid_f32", 1) => face(y, 2.0),
        ("v_cubeid_f32", _) => face(x, 0.0),
        ("v_cubesc_f32", 2) => {
            if neg(z) {
                -x
            } else {
                x
            }
        }
        ("v_cubesc_f32", 1) => x,
        ("v_cubesc_f32", _) => {
            if neg(x) {
                z
            } else {
                -z
            }
        }
        ("v_cubetc_f32", 1) => {
            if neg(y) {
                -z
            } else {
                z
            }
        }
        ("v_cubetc_f32", _) => -y,
        (_, 2) => 2.0 * z,
        (_, 1) => 2.0 * y,
        _ => 2.0 * x,
    }
}

/// A cube sample at the face coordinates `at` (each in [0, 1] across the face, clamped to it) of face `face`, `n`
/// texels square, as the console's cube wrap filters it, the S#'s address modes ignored (D3D11.3's TextureCube edge
/// and corner handling, Vulkan's cube map edge handling): point the texel under them; bilinear its four taps, one off
/// the face in one axis the texel beside the edge on the face there ([`beside`]) and one off it in both, a corner the
/// faces don't have, dropped with its weight shared evenly among the other three. `value` reads face, column and row.
fn cube_wrapped(face: u32, n: u32, at: [f32; 2], linear: bool, value: impl Fn(u32, i64, i64) -> [f32; 4]) -> [f32; 4] {
    let n_i = i64::from(n);
    let on = |c: f32| if c.is_nan() { 0.0 } else { c.clamp(0.0, 1.0) * n as f32 };
    let (x, y) = (on(at[0]), on(at[1]));
    if !linear {
        let near = |x: f32| (x.floor() as i64).clamp(0, n_i - 1);
        return value(face, near(x), near(y));
    }
    let corner = |x: f32| {
        let x = x - 0.5;
        let i = x.floor();
        (i as i64, x - i)
    };
    let ((i, fx), (j, fy)) = (corner(x), corner(y));
    let taps: Vec<(i64, i64, f32)> =
        [(i, 1.0 - fx), (i + 1, fx)].into_iter().flat_map(|(i, wx)| [(j, 1.0 - fy), (j + 1, fy)].map(|(j, wy)| (i, j, wx * wy))).collect();
    let off = |i: i64| !(0..n_i).contains(&i);
    let share = taps.iter().find(|&&(i, j, _)| off(i) && off(j)).map_or(0.0, |&(_, _, w)| w * (1.0 / 3.0f32));
    let mut sum = [0.0f32; 4];
    for (k, &(i, j, w)) in taps.iter().enumerate() {
        let c = match (off(i), off(j)) {
            (true, true) => [0.0; 4],
            (false, false) => value(face, i, j).map(|v| (w + share) * v),
            _ => {
                let (face, i, j) = beside(face, i, j, n);
                value(face, i, j).map(|v| (w + share) * v)
            }
        };
        for ch in 0..4 {
            sum[ch] = if k == 0 { c[ch] } else { sum[ch] + c[ch] };
        }
    }
    sum
}

/// The face, column and row a bilinear tap at column `i` and row `j` of cube face `face`, `n` texels square, off the
/// face in one axis only, reads: its centre's direction, from the face's coordinates as `v_cubesc` and `v_cubetc` give
/// them, put through `v_cubeid`, `v_cubesc`, `v_cubetc` and `v_cubema` again, onto the face it points at.
fn beside(face: u32, i: i64, j: i64, n: u32) -> (u32, i64, i64) {
    let n = n as f32;
    let (sc, tc) = ((2 * i + 1) as f32 / n - 1.0, (2 * j + 1) as f32 / n - 1.0);
    let [x, y, z] = match face {
        0 => [1.0, -tc, -sc],
        1 => [-1.0, -tc, sc],
        2 => [sc, 1.0, tc],
        3 => [sc, -1.0, -tc],
        4 => [sc, -tc, 1.0],
        _ => [-sc, -tc, -1.0],
    };
    let ma = cube("v_cubema_f32", x, y, z).abs();
    let at = |c: f32| ((c / ma + 0.5) * n).floor().clamp(0.0, n - 1.0) as i64;
    (cube("v_cubeid_f32", x, y, z) as u32, at(cube("v_cubesc_f32", x, y, z)), at(cube("v_cubetc_f32", x, y, z)))
}

fn sign_bits(x: u32) -> u32 {
    if x == 0 || x == u32::MAX { u32::MAX } else { (x ^ ((x as i32 >> 31) as u32)).leading_zeros() }
}

impl State {
    fn new(lanes: usize) -> Self {
        State {
            lanes,
            s: [0; 128],
            scc: false,
            v: vec![[0; 256]; lanes],
            sdef: [false; 128],
            vdef: vec![[false; 256]; lanes],
            attributes: Vec::new(),
            flat: 0,
            pixel: false,
            export_formats: [ExportFormat::Abgr32; 8],
            exported: Exported::default(),
            dpp: None,
            sdwa: None,
            mode: 0,
            mode_known: 0,
            pc: 0,
            clock_reads: 0,
        }
    }

    fn defined(&self, o: Operand, lane: usize) -> bool {
        match (o, reg(o)) {
            (Operand::Vgpr(n), _) => self.vdef[lane][usize::from(n)],
            (_, Some(r)) => self.sdef[r],
            _ => true,
        }
    }

    fn full(&self) -> u64 {
        if self.lanes == 64 { u64::MAX } else { 0xFFFF_FFFF }
    }

    /// The lane mask at register `code`: a pair in wave64, one register in wave32.
    fn mask(&self, code: usize) -> u64 {
        let lo = u64::from(self.s[code]);
        if self.lanes == 64 { lo | u64::from(self.s[code + 1]) << 32 } else { lo }
    }

    fn set_mask(&mut self, code: usize, m: u64) {
        self.s[code] = m as u32;
        self.sdef[code] = true;
        if self.lanes == 64 {
            self.s[code + 1] = (m >> 32) as u32;
            self.sdef[code + 1] = true;
        }
    }

    fn exec(&self) -> u64 {
        self.mask(EXEC)
    }

    fn sread(&self, o: Operand) -> Result<u32, String> {
        if let Some(r) = reg(o) {
            return Ok(self.s[r]);
        }
        Ok(match o {
            Operand::Null => 0,
            Operand::Int(n) => n as i32 as u32,
            Operand::Float(f) => f.value().to_bits(),
            Operand::Literal(v) => v,
            Operand::Scc => self.scc.into(),
            Operand::Vccz => (self.mask(VCC) == 0).into(),
            Operand::Execz => (self.exec() == 0).into(),
            o => return err(format!("the source {o:?}")),
        })
    }

    fn sread64(&self, o: Operand, signed: bool) -> Result<u64, String> {
        if let Some(r) = reg(o) {
            return Ok(u64::from(self.s[r]) | u64::from(self.s[r + 1]) << 32);
        }
        Ok(match o {
            Operand::Int(n) => n as i64 as u64,
            Operand::Float(f) => f64::from(f.value()).to_bits(),
            Operand::Literal(v) if signed => v as i32 as i64 as u64,
            o => self.sread(o)?.into(),
        })
    }

    fn swrite(&mut self, o: Operand, v: u32) -> Result<(), String> {
        match (o, reg(o)) {
            (Operand::Null, _) => Ok(()),
            (_, Some(r)) => {
                self.s[r] = v;
                self.sdef[r] = true;
                Ok(())
            }
            _ => err(format!("the destination {o:?}")),
        }
    }

    fn swrite64(&mut self, o: Operand, v: u64) -> Result<(), String> {
        match (o, reg(o)) {
            (Operand::Null, _) => Ok(()),
            (_, Some(r)) => {
                self.s[r] = v as u32;
                self.s[r + 1] = (v >> 32) as u32;
                self.sdef[r] = true;
                self.sdef[r + 1] = true;
                Ok(())
            }
            _ => err(format!("the destination {o:?}")),
        }
    }

    fn vread(&self, o: Operand, lane: usize) -> Result<u32, String> {
        match o {
            Operand::Vgpr(n) => Ok(self.v[lane][usize::from(n)]),
            o => self.sread(o),
        }
    }

    /// A lane-mask source: a register's mask, or a constant.
    fn mask_src(&self, o: Operand) -> Result<u64, String> {
        match reg(o) {
            Some(r) => Ok(self.mask(r)),
            None => Ok(self.sread64(o, true)? & self.full()),
        }
    }

    /// Runs the wave from where it stopped to its end (true) or to an `s_barrier`, past which it waits for the group's other
    /// waves (false).
    fn run(&mut self, code: &[u32], memory: &mut [(u64, Vec<u8>)], lds: &mut [u8], visited: &mut [bool]) -> Result<bool, String> {
        let mut pc = self.pc;
        for _ in 0..STEPS {
            let inst = decode(code, pc).map_err(|e| format!("dword {pc}: {e:?}"))?;
            if let Some(v) = visited.get_mut(pc) {
                *v = true;
            }
            let next = pc + inst.words as usize;
            let name = inst.op.name();
            match &inst.fields {
                Fields::Sopp { simm16 } => {
                    let target = (next as i64 + i64::from(*simm16 as i16)) as usize;
                    let taken = match name {
                        "s_endpgm" => return Ok(true),
                        "s_barrier" => {
                            self.pc = next;
                            return Ok(false);
                        }
                        "s_branch" => true,
                        "s_cbranch_scc0" => !self.scc,
                        "s_cbranch_scc1" => self.scc,
                        "s_cbranch_vccz" => self.mask(VCC) == 0,
                        "s_cbranch_vccnz" => self.mask(VCC) != 0,
                        "s_cbranch_execz" => self.exec() == 0,
                        "s_cbranch_execnz" => self.exec() != 0,
                        "s_nop" | "s_waitcnt" | "s_waitcnt_depctr" | "s_sleep" | "s_setprio" | "s_clause" | "s_inst_prefetch" => false,
                        "s_denorm_mode" => self.set_mode(name, 0xF0, u32::from(*simm16 & 0xF) << 4)?,
                        "s_round_mode" => self.set_mode(name, 0xF, u32::from(*simm16 & 0xF))?,
                        _ => return err(missing(name)),
                    };
                    pc = if taken { target } else { next };
                    continue;
                }
                Fields::Sop2 { sdst, src0, src1 } => self.sop2(name, *sdst, *src0, *src1)?,
                Fields::Sop1 { sdst, .. } if name == "s_getpc_b64" => self.swrite64(*sdst, super::CODE_ADDRESS + 4 * next as u64)?,
                Fields::Sop1 { sdst, src0 } => self.sop1(name, *sdst, *src0)?,
                Fields::Sopk { sdst, simm16, imm32 } if name.contains("etreg") => self.hwreg(name, *sdst, *simm16, *imm32)?,
                Fields::Sopk { sdst, simm16, .. } => self.sopk(name, *sdst, *simm16)?,
                Fields::Sopc { src0, src1 } => self.sopc(name, *src0, *src1)?,
                Fields::Valu(v) => self.valu(inst.op, v)?,
                Fields::Smem(s) => self.smem(name, s, memory)?,
                Fields::Buf(b) if name.starts_with("buffer_") || name.starts_with("tbuffer_") => self.buffer(name, b, memory)?,
                Fields::Flat(f) if name.starts_with("global_") => self.global(name, f, memory)?,
                Fields::Mimg(m) => self.image(inst.op, m, memory)?,
                Fields::Vintrp { vdst, vsrc, attr, chan } => self.interp(name, *vdst, *vsrc, *attr, *chan)?,
                Fields::Exp(e) => self.export(e)?,
                Fields::Ds(ds) => self.ds(inst.op, ds, lds)?,
                _ => return err(missing(name)),
            }
            pc = next;
        }
        err("the program ran too long")
    }

    /// Lane 0's system values: `v0` gets `x` for `POS_FIXED_PT` alone; with more, the seeded VGPRs come from the host's
    /// dump of pixel `x` (0 without one).
    fn pixel_inputs(&mut self, px: &super::Pixels, x: u32, dump: &[Operand], got: Option<&[u32]>) -> Result<(), String> {
        if px.input_addr == 1 << 15 {
            return Ok(());
        }
        for &n in &px.seeded {
            let k = dump.iter().position(|&o| o == Operand::Vgpr(n)).ok_or_else(|| format!("v{n} is seeded but not dumped"))?;
            self.v[0][usize::from(n)] = got.and_then(|g| g.get(x as usize * dump.len() + k).copied()).unwrap_or(0);
            self.vdef[0][usize::from(n)] = true;
        }
        Ok(())
    }

    /// The DS instructions on LDS, from the RDNA2 ISA, lane by lane in order: a dword access ignores the address's low
    /// two bits and a 16-bit one its low bit, and bytes past the allocation read 0 and drop what is written.
    fn ds(&mut self, op: Op, d: &Ds, lds: &mut [u8]) -> Result<(), String> {
        let name = op.name();
        if name == "ds_nop" {
            return Ok(());
        }
        if d.gds {
            return err(format!("{name} on GDS"));
        }
        let n = &name[3..];
        let offset = u32::from(d.offset1) << 8 | u32::from(d.offset0);
        if matches!(n, "swizzle_b32" | "permute_b32" | "bpermute_b32") {
            return self.lane_permute(n, d, offset);
        }
        if matches!(n, "append" | "consume") {
            let exec = self.exec();
            let a = (self.sread(Operand::M0)?.wrapping_add(offset) & !3) as usize;
            let old = match lds.get_mut(a..a + 4) {
                Some(b) if exec != 0 => {
                    let old = u32::from_le_bytes((&*b).try_into().unwrap());
                    let count = exec.count_ones();
                    let new = if n == "append" { old.wrapping_add(count) } else { old.wrapping_sub(count) };
                    b.copy_from_slice(&new.to_le_bytes());
                    old
                }
                _ => 0,
            };
            for l in (0..self.lanes).filter(|l| exec >> l & 1 != 0) {
                self.v[l][usize::from(d.vdst)] = old;
            }
            return Ok(());
        }
        let get = |lds: &[u8], a: u32| {
            let a = (a & !3) as usize;
            lds.get(a..a + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
        };
        let put = |lds: &mut [u8], a: u32, v: u32| {
            let a = (a & !3) as usize;
            if let Some(b) = lds.get_mut(a..a + 4) {
                b.copy_from_slice(&v.to_le_bytes());
            }
        };
        let dwords = |n: &str| match n.rsplit('_').next() {
            Some("b64") => 2,
            Some("b96") => 3,
            Some("b128") => 4,
            _ => 1,
        };
        let exec = self.exec();
        for l in (0..self.lanes).filter(|l| exec >> l & 1 != 0) {
            let addr = self.v[l][usize::from(d.addr)];
            let data = |i: u8| self.v[l][usize::from(d.data0 + i)];
            let data1 = |i: u8| self.v[l][usize::from(d.data1 + i)];
            let old_dst = self.v[l][usize::from(d.vdst)];
            let a = addr.wrapping_add(offset);
            let stride = |n: &str| 4 * dwords(n) * if n.contains("st64") { 64 } else { 1 };
            let pair = |n: &str| (addr.wrapping_add(u32::from(d.offset0) * stride(n)), addr.wrapping_add(u32::from(d.offset1) * stride(n)));
            let out: Vec<u32> = if n.starts_with("read2") {
                let (a0, a1) = pair(n);
                (0..dwords(n))
                    .map(|i| get(lds, a0.wrapping_add(4 * i)))
                    .chain((0..dwords(n)).map(|i| get(lds, a1.wrapping_add(4 * i))))
                    .collect()
            } else if n.starts_with("write2") {
                let (a0, a1) = pair(n);
                for i in 0..dwords(n) {
                    put(lds, a0.wrapping_add(4 * i), data(i as u8));
                    put(lds, a1.wrapping_add(4 * i), data1(i as u8));
                }
                Vec::new()
            } else if n.starts_with("wrxchg2") {
                let (a0, a1) = pair(n);
                let r = vec![get(lds, a0), get(lds, a1)];
                put(lds, a0, data(0));
                put(lds, a1, data1(0));
                r
            } else if n.starts_with("read_b") {
                (0..dwords(n)).map(|i| get(lds, a.wrapping_add(4 * i))).collect()
            } else if n.starts_with("write_b") && !n.contains("b8") && !n.contains("b16") {
                for i in 0..dwords(n) {
                    put(lds, a.wrapping_add(4 * i), data(i as u8));
                }
                Vec::new()
            } else if n.starts_with("read_") {
                let bits = if n.contains('8') { 8 } else { 16 };
                let at = (if bits == 8 { a } else { a & !1 }) as usize;
                let raw = (0..bits / 8).fold(0u32, |x, i| x | u32::from(*lds.get(at + i as usize).unwrap_or(&0)) << (8 * i));
                let x = if n.starts_with("read_i") { sext(raw, bits) as u32 } else { raw };
                vec![match (n.contains("d16"), n.ends_with("_hi")) {
                    (false, _) => x,
                    (true, false) => old_dst & 0xFFFF_0000 | x & 0xFFFF,
                    (true, true) => (x & 0xFFFF) << 16 | old_dst & 0xFFFF,
                }]
            } else if n.starts_with("write_b") {
                let bits = if n.contains("b8") { 8 } else { 16 };
                let v = if n.ends_with("_hi") { data(0) >> 16 } else { data(0) };
                let at = (if bits == 8 { a } else { a & !1 }) as usize;
                if at + bits / 8 <= lds.len() {
                    for i in 0..bits / 8 {
                        lds[at + i] = (v >> (8 * i)) as u8;
                    }
                }
                Vec::new()
            } else {
                let old = get(lds, a);
                let (d0, d1) = (data(0), data1(0));
                let f = f32::from_bits;
                let new = match n.replace("_rtn", "").as_str() {
                    "add_u32" => old.wrapping_add(d0),
                    "sub_u32" => old.wrapping_sub(d0),
                    "rsub_u32" => d0.wrapping_sub(old),
                    "inc_u32" => {
                        if old >= d0 {
                            0
                        } else {
                            old + 1
                        }
                    }
                    "dec_u32" => {
                        if old == 0 || old > d0 {
                            d0
                        } else {
                            old - 1
                        }
                    }
                    "min_i32" => (old as i32).min(d0 as i32) as u32,
                    "max_i32" => (old as i32).max(d0 as i32) as u32,
                    "min_u32" => old.min(d0),
                    "max_u32" => old.max(d0),
                    "and_b32" => old & d0,
                    "or_b32" => old | d0,
                    "xor_b32" => old ^ d0,
                    "mskor_b32" => old & !d0 | d1,
                    "wrxchg_b32" => d0,
                    "cmpst_b32" => {
                        if old == d0 {
                            d1
                        } else {
                            old
                        }
                    }
                    "cmpst_f32" => {
                        if f(old) == f(d0) {
                            d1
                        } else {
                            old
                        }
                    }
                    "wrap_b32" => {
                        if old >= d0 {
                            old - d0
                        } else {
                            old.wrapping_add(d1)
                        }
                    }
                    "min_f32" => {
                        if f(d0) < f(old) {
                            d0
                        } else {
                            old
                        }
                    }
                    "max_f32" => {
                        if f(d0) > f(old) {
                            d0
                        } else {
                            old
                        }
                    }
                    "add_f32" => (f(old) + f(d0)).to_bits(),
                    _ => return err(missing(name)),
                };
                put(lds, a, new);
                if n.contains("_rtn") { vec![old] } else { Vec::new() }
            };
            for (i, v) in out.into_iter().enumerate() {
                let r = usize::from(d.vdst) + i;
                (self.v[l][r], self.vdef[l][r]) = (v, true);
            }
        }
        Ok(())
    }

    /// `ds_swizzle_b32`, `ds_bpermute_b32` and `ds_permute_b32`, from the RDNA2 ISA's pseudocode: a source lane off in
    /// EXEC reads 0, and a rotation stays within its 32 lanes, as the ISA's examples show.
    fn lane_permute(&mut self, n: &str, d: &Ds, offset: u32) -> Result<(), String> {
        let (lanes, exec) = (self.lanes, self.exec());
        let data: Vec<u32> = (0..lanes).map(|l| self.v[l][usize::from(d.data0)]).collect();
        let to: Vec<usize> = (0..lanes).map(|l| (self.v[l][usize::from(d.addr)].wrapping_add(offset) / 4) as usize % lanes).collect();
        let valid = |j: usize| exec >> j & 1 != 0;
        let read = |j: usize| if valid(j) { data[j] } else { 0 };
        let out: Vec<u32> = match n {
            "swizzle_b32" => (0..lanes).map(|i| read(swizzle_source(offset, i))).collect(),
            "bpermute_b32" => (0..lanes).map(|i| read(to[i])).collect(),
            _ => {
                let mut t = vec![0; lanes];
                for i in (0..lanes).filter(|&i| valid(i)) {
                    t[to[i]] = data[i];
                }
                t
            }
        };
        for (l, v) in out.into_iter().enumerate().filter(|&(l, _)| valid(l)) {
            let r = usize::from(d.vdst);
            (self.v[l][r], self.vdef[l][r]) = (v, true);
        }
        Ok(())
    }

    /// `v_interp_p1_f32`, `v_interp_p2_f32` and `v_interp_mov_f32` from the attribute at the three vertices, as the
    /// console's parameter cache holds it: `P0`, `P10 = V1 - V0`, `P20 = V2 - V0`, or for a flat one `V0` at all three.
    fn interp(&mut self, name: &str, vdst: u8, vsrc: u8, attr: u8, chan: u8) -> Result<(), String> {
        let a = self.attributes.get(usize::from(attr)).ok_or_else(|| format!("{name} of attribute {attr}, which isn't there"))?;
        let c = usize::from(chan);
        let (p0, p10, p20) = match self.flat >> attr & 1 {
            0 => (a[0][c], a[1][c] - a[0][c], a[2][c] - a[0][c]),
            _ => (a[0][c], 0.0, 0.0),
        };
        let exec = self.exec();
        for l in 0..self.lanes {
            if exec & (1 << l) == 0 {
                continue;
            }
            let s = self.input(self.v[l][usize::from(vsrc)]);
            let d = self.input(self.v[l][usize::from(vdst)]);
            let r = match (name, vsrc) {
                ("v_interp_p1_f32", _) => p10.mul_add(s, p0),
                ("v_interp_p2_f32", _) => p20.mul_add(s, d),
                ("v_interp_mov_f32", 0) => p10,
                ("v_interp_mov_f32", 1) => p20,
                ("v_interp_mov_f32", 2) => p0,
                _ => return err(missing(name)),
            };
            self.v[l][usize::from(vdst)] = r.to_bits();
            self.vdef[l][usize::from(vdst)] = true;
        }
        Ok(())
    }

    /// `exp` to a colour target, depth or null, of a pixel program's one lane: the enabled components where it's in
    /// EXEC, and with the valid-mask bit, whether it's kept.
    fn export(&mut self, e: &Exp) -> Result<(), String> {
        if !self.pixel {
            return err("exp outside a pixel program");
        }
        if e.target > 9 || (e.compr && e.target > 7) {
            return err(format!("exp to target {}{}", e.target, if e.compr { ", compressed" } else { "" }));
        }
        let active = self.exec() & 1 != 0;
        if active && e.target < 9 {
            for c in (0..4).filter(|c| e.enable & (1 << c) != 0) {
                let value = if e.compr {
                    let half = (self.v[0][usize::from(e.src[c / 2])] >> (16 * (c % 2))) as u16;
                    match self.export_formats[usize::from(e.target)] {
                        ExportFormat::Fp16 => hf::widen(half).to_bits(),
                        ExportFormat::Unorm16 => (f32::from(half) / 65535.0).to_bits(),
                        ExportFormat::Snorm16 => (f32::from(half as i16) / 32767.0).max(-1.0).to_bits(),
                        ExportFormat::Uint16 => half.into(),
                        ExportFormat::Sint16 => i32::from(half as i16) as u32,
                        f => return err(format!("a compressed export to a target exported as {f:?}")),
                    }
                } else {
                    self.v[0][usize::from(e.src[c])]
                };
                self.exported.values[usize::from(e.target)][c] = Some(value);
            }
        }
        if e.valid_mask {
            self.exported.kept = active;
        }
        Ok(())
    }

    /// `s_load_dword*` and `s_buffer_load_dword*`.
    fn smem(&mut self, name: &str, s: &Smem, memory: &[(u64, Vec<u8>)]) -> Result<(), String> {
        if matches!(name, "s_dcache_inv" | "s_gl1_inv" | "s_dcache_wb" | "s_dcache_discard") {
            return Ok(());
        }
        if matches!(name, "s_memtime" | "s_memrealtime") {
            use crate::binding::{CLOCK_HZ, CLOCK_STEP, REALTIME_HZ};
            self.clock_reads += 1;
            let mut ticks = self.clock_reads * CLOCK_STEP;
            if name == "s_memrealtime" {
                ticks = ticks * (REALTIME_HZ / 1_000_000) / (CLOCK_HZ / 1_000_000);
            }
            let d = usize::from(s.sdata);
            for (i, w) in [ticks as u32, (ticks >> 32) as u32].into_iter().enumerate() {
                self.s[d + i] = w;
                self.sdef[d + i] = true;
            }
            return Ok(());
        }
        let rest = name.strip_prefix("s_load_dword").or_else(|| name.strip_prefix("s_buffer_load_dword")).ok_or_else(|| missing(name))?;
        let n: u64 = if rest.is_empty() { 1 } else { rest[1..].parse().map_err(|_| missing(name))? };
        let soffset = match s.soffset {
            Some(o) => self.sread(o)?,
            None => 0,
        };
        let b = usize::from(s.sbase);
        let base = u64::from(self.s[b]) | u64::from(self.s[b + 1] & 0xFFFF) << 32;
        let dword = |a: u64| dword(memory, a);
        let values: Vec<u32> = if name.starts_with("s_buffer_") {
            let offset = (s.offset as u32).wrapping_add(soffset);
            let stride = u64::from((self.s[b + 1] >> 16) & 0x3FFF);
            let records = u64::from(self.s[b + 2]);
            let bytes = if stride == 0 { records } else { records * stride };
            let address = base.wrapping_add(offset.into()) & !3;
            (0..n).map(|i| if u64::from(offset) + 4 * i < bytes { dword(address.wrapping_add(4 * i)) } else { 0 }).collect()
        } else {
            let address = base.wrapping_add(i64::from(s.offset) as u64).wrapping_add(soffset.into()) & !3;
            (0..n).map(|i| dword(address.wrapping_add(4 * i))).collect()
        };
        for (i, v) in values.into_iter().enumerate() {
            self.swrite(Operand::from_code(u16::from(s.sdata) + i as u16, 0).ok_or("an SMEM destination")?, v)?;
        }
        Ok(())
    }

    /// `buffer_load_dword*`, `buffer_store_dword*` and `buffer_atomic_*`: in each lane EXEC enables, at the V#'s base,
    /// the SGPR offset, the stride times the index and the offsets, each dword checked as the V#'s OOB_SELECT says: a raw
    /// buffer (3) counts the SGPR offset and not the index, the structured ones the index and the VGPR and immediate
    /// offsets.
    fn buffer(&mut self, name: &str, b: &Buf, memory: &mut [(u64, Vec<u8>)]) -> Result<(), String> {
        if matches!(name, "buffer_gl0_inv" | "buffer_gl1_inv") {
            return Ok(());
        }
        let kind = kind(name, if name.starts_with('t') { "tbuffer_" } else { "buffer_" })?;
        let r = usize::from(b.srsrc);
        let word3 = self.s[r + 3];
        let format = b.format.map_or(word3 >> 12 & 0x7F, u32::from);
        let (w1, records) = (self.s[r + 1], u64::from(self.s[r + 2]));
        let base = u64::from(self.s[r]) | u64::from(w1 & 0xFFFF) << 32;
        let stride = u64::from((w1 >> 16) & 0x3FFF);
        let oob = self.s[r + 3] >> 28 & 3;
        let soffset = u64::from(self.sread(b.soffset)?);
        let exec = self.exec();
        for l in (0..self.lanes).filter(|l| exec >> l & 1 != 0) {
            let index = if b.idxen { u64::from(self.v[l][usize::from(b.vaddr)]) } else { 0 };
            let voffset = if b.offen { self.v[l][usize::from(b.vaddr + u8::from(b.idxen))] } else { 0 };
            let offset = u64::from(voffset.wrapping_add(b.offset.into()));
            let address = base.wrapping_add(soffset).wrapping_add(stride * index).wrapping_add(offset);
            let inside = |end: u64| match oob {
                0 => index < records && offset + end <= stride,
                1 => index < records,
                2 => records != 0,
                _ => offset + soffset + end <= records,
            };
            if let Kind::Format(n, half) = kind {
                self.format_load(l, n, half, format, word3, address, inside, b.vdata, memory);
            } else if let Kind::StoreFormat(n, half) = kind {
                self.format_store(l, n, half, format, word3, address, inside, b.vdata, memory);
            } else {
                self.lane_access(l, kind, address, inside, b.vdata, b.vdata, b.glc, memory);
            }
        }
        Ok(())
    }

    /// `image_load`, `image_load_mip` and `image_store` of a linear image laid out as [`super::linear_pitches`] has it,
    /// with the identity DST_SEL and one mip: in each lane EXEC enables, at the texel its address VGPRs name, nothing
    /// outside the image. Outside it a load reads 0 in the format's channels and the defaults in the missing ones (0,
    /// and 1 for alpha), as D3D defines it and WARP gives it; the console's hardware is assumed to agree. A load gives
    /// the channels `dmask` picks; a store writes four, packed as integers (wrapped to the channel's width) or 32-bit
    /// floats. A compared sample or gather compares as D3D's comparison filter does: for a UNORM format, the reference
    /// clamped to [0, 1], and it and each texel as the integers of the channel DST_SEL's x picks; a compared sample's
    /// border colour is picked by DST_SEL as a texel is.
    fn image(&mut self, op: Op, m: &Mimg, memory: &mut [(u64, Vec<u8>)]) -> Result<(), String> {
        let name = op.name();
        let form = sample_form(name);
        let sampling = form.is_some();
        let atomic = name.strip_prefix("image_atomic_");
        if !(sampling
            || atomic.is_some()
            || matches!(name, "image_load" | "image_load_mip" | "image_store" | "image_get_resinfo" | "image_get_lod"))
            || m.nsa
            || m.tfe
            || m.lwe
        {
            return err(format!("{name} in this form isn't in the reference"));
        }
        let r = usize::from(m.srsrc);
        let t: Vec<u32> = (0..8).map(|k| self.s.get(r + k).copied().ok_or("a T# past the SGPRs")).collect::<Result<_, _>>()?;
        if name == "image_get_resinfo" {
            return self.resinfo(m, &t);
        }
        if name == "image_get_lod" {
            return self.lod_query(m, &t);
        }
        let dst_sel: [u32; 4] = std::array::from_fn(|c| t[3] >> (3 * c) & 7);
        if dst_sel.iter().any(|&s| matches!(s, 2 | 3)) || t[3] >> 12 & 0xFF != 0 || t[3] >> 20 & 0x1F != 0 {
            return err("an image with a DST_SEL, mips or a swizzle mode the reference doesn't take");
        }
        let address = u64::from(t[0]) << 8 | u64::from(t[1] & 0xFF) << 40;
        let format = t[1] >> 20 & 0x1FF;
        let width = (t[1] >> 30 | (t[2] & 0xFFF) << 2) + 1;
        let height = (t[2] >> 14 & 0x3FFF) + 1;
        let depth = (t[4] & 0x1FFF) + 1;
        let (widths, number) = buffer_format(format).ok_or_else(|| format!("format {format} isn't in the reference"))?;
        let bytes = widths.iter().sum::<u32>() / 8;
        let (row, slice) = super::linear_pitches(width, height, bytes);
        let coords = match m.dim {
            0 => 1,
            1 | 4 => 2,
            2 | 5 => 3,
            3 if sampling => 3,
            _ => return err("a cube or multisampled image"),
        };
        let one = if number.ends_with("int") { 1 } else { 1.0f32.to_bits() };
        let texel = |memory: &[(u64, Vec<u8>)], x: u32, y: u32, z: u32| -> [u32; 4] {
            let at = address + u64::from(z) * u64::from(slice) + u64::from(y) * u64::from(row) + u64::from(x) * u64::from(bytes);
            let mut bits = 0u128;
            for k in 0..u64::from(bytes) {
                let b = at + k;
                bits |= u128::from(dword(memory, b & !3) >> (8 * (b & 3)) & 0xFF) << (8 * k);
            }
            let mut channels = [0, 0, 0, one];
            let mut shift = 0;
            for (c, &w) in widths.iter().enumerate() {
                channels[c] = convert((bits >> shift) as u32 & (((1u64 << w) - 1) as u32), w, number);
                shift += w;
            }
            channels
        };
        if let Some(form) = form {
            let s: Vec<u32> =
                (0..4).map(|k| self.s.get(usize::from(m.ssamp) + k).copied().ok_or("an S# past the SGPRs")).collect::<Result<_, _>>()?;
            let clamp = [s[0] & 7, s[0] >> 3 & 7, s[0] >> 6 & 7];
            let border: [f32; 4] = match s[3] >> 30 {
                0 => [0.0; 4],
                1 => [0.0, 0.0, 0.0, 1.0],
                2 => [1.0; 4],
                _ => return err("a border colour from the table"),
            };
            let filters = [s[2] >> 20 & 3, s[2] >> 22 & 3];
            let compare = s[0] >> 12 & 7;
            let integer = number.ends_with("int");
            let cube = m.dim == 3;
            let taken = match (form.gather, form.lod) {
                (true, "lz" | "l") => !form.compare || !integer,
                (true, _) => false,
                (false, "" | "lz" | "l") => !form.offset && !(form.compare && integer) && !(cube && integer),
                (false, "b" | "d") => !form.offset && !form.compare && !(cube && integer),
                _ => false,
            };
            if !taken
                || m.unorm
                || (compare != 0 && !form.compare)
                || s[0] >> 15 & 1 != 0
                || (form.gather && (m.d16 || m.dmask.count_ones() != 1 || !matches!(m.dim, 1 | 5)))
                || s[0] >> 29 & 3 != 0
                || clamp.iter().any(|c| !matches!(c, 0 | 1 | 2 | 6))
                || filters.iter().any(|&f| f > 1)
            {
                return err("an S# or a sample the reference doesn't take");
            }
            let (spatial, layer) = match m.dim {
                0 => (1, None),
                1 => (2, None),
                2 => (3, None),
                3 => (2, None),
                4 => (1, Some(1)),
                _ => (2, Some(2)),
            };
            let size = [width, height, depth];
            // A sample whose level comes from derivatives reads the image's one level, filtered as both filters say
            // alike. The address holds the offsets, the bias, the reference and the derivatives before the
            // coordinates.
            let derived = matches!(form.lod, "" | "b" | "d");
            if derived && filters[0] != filters[1] {
                return err("a sample with derivatives the reference can't place on the image's one level");
            }
            let (offset, bias, compared) = (usize::from(form.offset), usize::from(form.lod == "b"), usize::from(form.compare));
            let lead = offset + bias + compared + if form.lod == "d" { 2 * spatial } else { 0 };
            let base = usize::from(m.vaddr[0]);
            let exec = self.exec();
            for l in (0..self.lanes).filter(|l| exec >> l & 1 != 0) {
                let f = |k: usize| match m.a16 {
                    true => hf::widen((self.v[l][base + lead + k / 2] >> (16 * (k % 2))) as u16),
                    false => f32::from_bits(self.v[l][base + lead + k]),
                };
                let reference = f32::from_bits(self.v[l][base + offset + bias]);
                let passes = |t: f32| {
                    let width = dst_sel[0].checked_sub(4).and_then(|c| widths.get(c as usize));
                    let (reference, t) = match (number, width) {
                        ("unorm", Some(&width)) => {
                            let max = ((1u64 << width) - 1) as f32;
                            let clamped = if reference > 0.0 { reference.min(1.0) } else { 0.0 };
                            ((clamped * max).round_ties_even(), (t * max).round_ties_even())
                        }
                        _ => (reference, t),
                    };
                    match compare {
                        0 => false,
                        1 => reference < t,
                        2 => reference == t,
                        3 => reference <= t,
                        4 => reference > t,
                        5 => reference != t,
                        6 => reference >= t,
                        _ => true,
                    }
                };
                let shift = if form.offset {
                    let o = self.v[l][base];
                    [sext(o & 0x3F, 6), sext(o >> 8 & 0x3F, 6)].map(i64::from)
                } else {
                    [0, 0]
                };
                let mapped = |texel: [u32; 4]| {
                    dst_sel.map(|s| match s {
                        0 => 0,
                        1 => one,
                        s => texel[s as usize - 4],
                    })
                };
                if form.gather {
                    let layer_at = layer.map(|k| (f(k).round_ties_even().max(0.0) as u32).min(depth - 1));
                    let corner: Vec<[Option<u32>; 2]> = (0..2)
                        .map(|d| {
                            let n = i64::from(size[d]);
                            let i = (f(d) * n as f32 - 0.5).floor() as i64 + shift[d];
                            [i, i + 1].map(|i| match clamp[d] {
                                0 => Some(i.rem_euclid(n) as u32),
                                1 => {
                                    let m = i.rem_euclid(2 * n);
                                    Some(if m >= n { 2 * n - 1 - m } else { m } as u32)
                                }
                                2 => Some(i.clamp(0, n - 1) as u32),
                                _ => (0..n).contains(&i).then_some(i as u32),
                            })
                        })
                        .collect();
                    let channel = m.dmask.trailing_zeros() as usize;
                    let value = |x: Option<u32>, y: Option<u32>| -> u32 {
                        let texel = match (x, y) {
                            (Some(x), Some(y)) => texel(memory, x, y, layer_at.unwrap_or(0)),
                            _ if number.ends_with("int") => border.map(|b| b as u32),
                            _ => border.map(f32::to_bits),
                        };
                        mapped(texel)[channel]
                    };
                    let [x0, x1] = corner[0];
                    let [y0, y1] = corner[1];
                    let mut four = [value(x0, y1), value(x1, y1), value(x1, y0), value(x0, y0)];
                    if form.compare {
                        four = four.map(|t| if passes(f32::from_bits(t)) { 1.0f32.to_bits() } else { 0 });
                    }
                    for (k, v) in four.into_iter().enumerate() {
                        self.vload(l, m.vdata + k as u8, v);
                    }
                    continue;
                }
                let lod = if form.lod == "l" { f(if cube { 3 } else { coords }) } else { 0.0 };
                let linear = filters[usize::from(lod > 0.0)] == 1;
                // A cube's face and layer: the third coordinate's nearest integer, eight to a layer, past face 5 face
                // 5; its slice, six to a layer, clamped to the last whole cube's last slice, so a layer past the last
                // cube reads that cube's face 5; s and t run from 1 to 2 across the face. With DISABLE_CUBE_WRAP each
                // face is addressed alone as a 2D array's slice, by the S#'s modes.
                let (at, layer_at) = if cube {
                    let id = f(2).round_ties_even().max(0.0) as u32;
                    let z = ((id >> 3) * 6 + (id & 7).min(5)).min((depth / 6 * 6).max(1) - 1);
                    ([f(0) - 1.0, f(1) - 1.0], Some(z))
                } else {
                    ([f(0), f(1)], layer.map(|k| (f(k).round_ties_even().max(0.0) as u32).min(depth - 1)))
                };
                let coordinate = |d: usize| if d < 2 { at[d] } else { f(d) };
                let as_float = |t: Option<[u32; 4]>| -> [f32; 4] {
                    let t = match t {
                        Some(t) => t.map(f32::from_bits),
                        None if form.compare => mapped(border.map(f32::to_bits)).map(f32::from_bits),
                        None => border,
                    };
                    if form.compare { [if passes(t[0]) { 1.0 } else { 0.0 }; 4] } else { t }
                };
                if cube && s[0] >> 28 & 1 == 0 {
                    let z = layer_at.unwrap_or(0);
                    let value = |face: u32, i: i64, j: i64| as_float(Some(mapped(texel(memory, i as u32, j as u32, z - z % 6 + face))));
                    let channels = cube_wrapped(z % 6, width, at, linear, value);
                    self.image_result(l, m, channels.map(f32::to_bits), true);
                    continue;
                }
                let mut taps: Vec<(Vec<Option<u32>>, f32)> = vec![(Vec::new(), 1.0)];
                for d in 0..spatial {
                    let n = size[d];
                    let place = |i: i64| -> Option<u32> {
                        let n = i64::from(n);
                        match clamp[d] {
                            0 => Some(i.rem_euclid(n) as u32),
                            1 => {
                                let m = i.rem_euclid(2 * n);
                                Some(if m >= n { 2 * n - 1 - m } else { m } as u32)
                            }
                            2 => Some(i.clamp(0, n - 1) as u32),
                            _ => (0..n).contains(&i).then_some(i as u32),
                        }
                    };
                    let along: Vec<(Option<u32>, f32)> = if integer {
                        vec![(Some(((coordinate(d) * n as f32).floor() as i64).clamp(0, i64::from(n) - 1) as u32), 1.0)]
                    } else if linear {
                        let x = coordinate(d) * n as f32 - 0.5;
                        let i = x.floor();
                        let fr = x - i;
                        vec![(place(i as i64), 1.0 - fr), (place(i as i64 + 1), fr)]
                    } else {
                        vec![(place((coordinate(d) * n as f32).floor() as i64), 1.0)]
                    };
                    taps = taps.iter().flat_map(|(at, w)| along.iter().map(move |&(i, v)| ([&at[..], &[i]].concat(), w * v))).collect();
                }
                let fetch = |at: &[Option<u32>]| -> Option<[u32; 4]> {
                    let c = |k: usize| at.get(k).copied().unwrap_or(Some(0));
                    let (x, y) = (c(0)?, c(1)?);
                    let z = match layer_at {
                        Some(z) => z,
                        None => c(2)?,
                    };
                    Some(mapped(texel(memory, x, y, z)))
                };
                let channels: [u32; 4] = if integer {
                    fetch(&taps[0].0).unwrap_or(border.map(f32::to_bits))
                } else if !linear {
                    as_float(fetch(&taps[0].0)).map(f32::to_bits)
                } else {
                    let mut sum = [0.0f32; 4];
                    for (k, (at, w)) in taps.iter().enumerate() {
                        let v = as_float(fetch(at));
                        for c in 0..4 {
                            sum[c] = if k == 0 { w * v[c] } else { sum[c] + w * v[c] };
                        }
                    }
                    sum.map(f32::to_bits)
                };
                self.image_result(l, m, channels, !integer);
            }
            return Ok(());
        }
        let exec = self.exec();
        for l in (0..self.lanes).filter(|l| exec >> l & 1 != 0) {
            let a = |k: usize| match m.a16 {
                true => self.v[l][usize::from(m.vaddr[0]) + k / 2] >> (16 * (k % 2)) & 0xFFFF,
                false => self.v[l][usize::from(m.vaddr[0]) + k],
            };
            let x = a(0);
            let (y, z) = match m.dim {
                0 => (0, 0),
                4 => (0, a(1)),
                1 => (a(1), 0),
                _ => (a(1), a(2)),
            };
            let mip = if name == "image_load_mip" { a(coords) } else { 0 };
            let inside = x < width && y < height && z < depth && mip == 0;
            let at = address + u64::from(z) * u64::from(slice) + u64::from(y) * u64::from(row) + u64::from(x) * u64::from(bytes);
            if let Some(atomic) = atomic {
                if widths != [32] || m.d16 {
                    return err("an image atomic on other than a 32-bit format");
                }
                let src = self.v[l][usize::from(m.vdata)];
                let cmp = self.v[l][usize::from(m.vdata) + 1];
                let old = if inside { dword(memory, at) } else { 0 };
                let new = match atomic {
                    "add" => old.wrapping_add(src),
                    "sub" => old.wrapping_sub(src),
                    "and" => old & src,
                    "or" => old | src,
                    "xor" => old ^ src,
                    "smin" => (old as i32).min(src as i32) as u32,
                    "smax" => (old as i32).max(src as i32) as u32,
                    "umin" => old.min(src),
                    "umax" => old.max(src),
                    "swap" => src,
                    "cmpswap" => {
                        if old == cmp {
                            src
                        } else {
                            old
                        }
                    }
                    _ => return err(missing(name)),
                };
                if inside {
                    store(memory, at, new);
                }
                if m.glc {
                    self.vload(l, m.vdata, old);
                }
                continue;
            }
            if name == "image_store" {
                if !inside {
                    continue;
                }
                let mut data = [0u32; 4];
                for (next, (_, d)) in data.iter_mut().enumerate().filter(|(c, _)| m.dmask >> c & 1 != 0).enumerate() {
                    let v = match m.d16 {
                        true => self.v[l][usize::from(m.vdata) + next / 2] >> (16 * (next % 2)) & 0xFFFF,
                        false => self.v[l][usize::from(m.vdata) + next],
                    };
                    *d = match (m.d16, number) {
                        (false, _) => v,
                        (true, "sint") => ((v << 16) as i32 >> 16) as u32,
                        (true, "uint") => v,
                        (true, _) => hf::widen(v as u16).to_bits(),
                    };
                }
                let mut bits = 0u128;
                let mut shift = 0;
                for (c, &w) in widths.iter().enumerate() {
                    let v = data[c];
                    if !(number.ends_with("int") || w == 32) {
                        return err(format!("storing {w}-bit {number} channels isn't in the reference"));
                    }
                    bits |= u128::from(v & (((1u64 << w) - 1) as u32)) << shift;
                    shift += w;
                }
                for k in 0..u64::from(bytes) {
                    let b = at + k;
                    let word = dword(memory, b & !3) & !(0xFF << (8 * (b & 3))) | ((bits >> (8 * k)) as u32 & 0xFF) << (8 * (b & 3));
                    store(memory, b & !3, word);
                }
                continue;
            }
            let mut channels = [0, 0, 0, one];
            let mut bits = 0u128;
            for k in (0..u64::from(bytes)).filter(|_| inside) {
                let b = at + k;
                bits |= u128::from(dword(memory, b & !3) >> (8 * (b & 3)) & 0xFF) << (8 * k);
            }
            let mut shift = 0;
            for (c, &w) in widths.iter().enumerate() {
                channels[c] = convert((bits >> shift) as u32 & (((1u64 << w) - 1) as u32), w, number);
                shift += w;
            }
            let channels = dst_sel.map(|s| match s {
                0 => 0,
                1 => one,
                s => channels[s as usize - 4],
            });
            self.image_result(l, m, channels, !number.ends_with("int"));
        }
        Ok(())
    }

    /// `image_get_resinfo` of the T# `t` at the level in each lane's first address VGPR past BASE_LEVEL, from the T#'s
    /// fields: the width, the height (a 1D array's layers) and the depth (an array's or cube's layers), the sizes halved
    /// per level down to 1 but a multisampled image's, then the levels; all 0 for a null T#.
    fn resinfo(&mut self, m: &Mimg, t: &[u32]) -> Result<(), String> {
        if m.d16 || m.a16 || m.nsa {
            return err("image_get_resinfo in this form isn't in the reference");
        }
        let width = (t[1] >> 30 | (t[2] & 0xFFF) << 2) + 1;
        let height = (t[2] >> 14 & 0x3FFF) + 1;
        let (last_array, base_array) = ((t[4] & 0x1FFF) + 1, t[4] >> 16 & 0x1FFF);
        let (base_level, last_level) = (t[3] >> 12 & 0xF, t[3] >> 16 & 0xF);
        let layers = last_array.wrapping_sub(base_array);
        let exec = self.exec();
        for l in (0..self.lanes).filter(|l| exec >> l & 1 != 0) {
            let level = u64::from(base_level) + u64::from(self.v[l][usize::from(m.vaddr[0])]);
            let minified = |x: u32| if matches!(m.dim, 6 | 7) { x } else { (u64::from(x) >> level.min(63)).max(1) as u32 };
            let z = match m.dim {
                2 => minified(last_array),
                3 | 4 | 5 | 7 => layers,
                _ => 1,
            };
            let all = [
                minified(width),
                if m.dim == 4 { layers } else { minified(height) },
                z,
                last_level.wrapping_sub(base_level).wrapping_add(1),
            ];
            let picked: Vec<u32> = (0..4).filter(|c| m.dmask >> c & 1 != 0).map(|c| if t[1] == 0 { 0 } else { all[c] }).collect();
            for (k, v) in picked.into_iter().enumerate() {
                self.vload(l, m.vdata + k as u8, v);
            }
        }
        Ok(())
    }

    /// `image_get_lod` of the T# `t` and the S# in SGPRs from `ssamp`, in a compute program's quads (lanes 4k to 4k + 3,
    /// two by two), as the translation works it out: each spatial coordinate's coarse differences across the quad (lanes
    /// 1 and 2 less lane 0) scaled by the T#'s size (not with unnormalized coordinates), the level half the log2 of the
    /// larger squared length less the log2 of the anisotropic ratio (the major length over the minor rounded up, at most
    /// MAX_ANISO_RATIO's, where the S# filters anisotropically and ANISO_OVERRIDE with one level doesn't stop it), plus
    /// the S#'s LOD_BIAS, less BASE_LEVEL (-FLT_MAX at zero derivatives); x that clamped to the S#'s MIN_LOD and MAX_LOD,
    /// the T#'s MIN_LOD less BASE_LEVEL and the levels from BASE_LEVEL to LAST_LEVEL (0 with MIP_FILTER none), y the
    /// level, z and w 0.
    fn lod_query(&mut self, m: &Mimg, t: &[u32]) -> Result<(), String> {
        let r = usize::from(m.ssamp);
        let s: Vec<u32> = (0..4).map(|k| self.s.get(r + k).copied().ok_or("an S# past the SGPRs")).collect::<Result<_, _>>()?;
        let spatial = match m.dim {
            0 | 4 => 1,
            1 | 3 | 5 => 2,
            2 => 3,
            _ => return err("image_get_lod of a multisampled image"),
        };
        if m.d16 {
            return err("image_get_lod in this form isn't in the reference");
        }
        let width = (t[1] >> 30 | (t[2] & 0xFFF) << 2) + 1;
        let height = (t[2] >> 14 & 0x3FFF) + 1;
        let depth = if m.r128 { 1 } else { (t[4] & 0x1FFF) + 1 };
        let unnormalized = m.unorm || s[0] >> 15 & 1 != 0;
        let size = [width, height, depth].map(|x| if unnormalized { 1.0 } else { x as f32 });
        let fixed = |w: u32, at: u32| (w >> at & 0xFFF) as f32 * (1.0 / 256.0);
        let (base, last) = (t[3] >> 12 & 0xF, t[3] >> 16 & 0xF);
        let overridden = s[2] >> 29 & 1 != 0 && base == last;
        let aniso = (s[2] >> 20 & 3 >= 2 || s[2] >> 22 & 3 >= 2) && !overridden;
        let ratio = if aniso { (1u32 << (s[0] >> 9 & 7).min(4)) as f32 } else { 1.0 };
        let bias = ((s[2] << 18) as i32 >> 18) as f32 * (1.0 / 256.0);
        let unmipped = s[2] >> 26 & 3 == 0;
        let (base, last) = (base as f32, last as f32);
        let low = fixed(s[1], 0).max(fixed(t[1], 8) - base).max(0.0);
        let high = fixed(s[1], 12).min(last - base);
        let exec = self.exec();
        let mut results = Vec::new();
        for l in (0..self.lanes).filter(|l| exec >> l & 1 != 0) {
            let quad = l & !3;
            if (0..4).any(|k| exec >> (quad + k) & 1 == 0) {
                return err("image_get_lod without its whole quad");
            }
            let at = |lane: usize, c: usize| match m.a16 {
                true => hf::widen((self.v[lane][usize::from(m.vaddr[0]) + c / 2] >> (16 * (c % 2))) as u16),
                false => f32::from_bits(self.v[lane][usize::from(m.vaddr[0]) + c]),
            };
            let length = |other: usize| {
                (0..spatial).fold(0.0f32, |sum, c| {
                    let d = (at(other, c) - at(quad, c)) * size[c];
                    sum + d * d
                })
            };
            let (x, y) = (length(quad + 1), length(quad + 2));
            let (major, minor) = (x.max(y), x.min(y));
            let n = ((major / minor).sqrt() - 1.0 / 65536.0).ceil().min(ratio);
            let unclamped = if major == 0.0 { -f32::MAX } else { major.log2() * 0.5 - n.log2() + bias - base };
            let clamped = if unmipped { 0.0 } else { unclamped.max(low).min(high) };
            results.push((l, [clamped.to_bits(), unclamped.to_bits(), 0, 0]));
        }
        for (l, channels) in results {
            self.image_result(l, m, channels, true);
        }
        Ok(())
    }

    /// Lane `l`'s image result: the channels `dmask` picks, from `v[vdata]` on; with D16 16 bits each, two to a VGPR,
    /// the first in the low half (a float format's as the nearest half, an integer one's low 16 bits).
    fn image_result(&mut self, l: usize, m: &Mimg, channels: [u32; 4], float: bool) {
        let picked: Vec<u32> = (0..4).filter(|c| m.dmask >> c & 1 != 0).map(|c| channels[c]).collect();
        if !m.d16 {
            for (k, v) in picked.into_iter().enumerate() {
                self.vload(l, m.vdata + k as u8, v);
            }
            return;
        }
        let half = |v: u32| if float { u32::from(hf::narrow(f64::from(f32::from_bits(v)))) } else { v & 0xFFFF };
        for (k, pair) in picked.chunks(2).enumerate() {
            let hi = pair.get(1).map_or(0, |&v| half(v));
            self.vload(l, m.vdata + k as u8, half(pair[0]) | hi << 16);
        }
    }

    /// `global_load_dword*`, `global_store_dword*` and `global_atomic_*`: in each lane EXEC enables, at a VGPR pair's
    /// address, or an SGPR pair's plus a VGPR's.
    fn global(&mut self, name: &str, f: &Flat, memory: &mut [(u64, Vec<u8>)]) -> Result<(), String> {
        let kind = kind(name, "global_")?;
        let base = match f.saddr {
            Some(Operand::Sgpr(r)) => Some(u64::from(self.s[usize::from(r)]) | u64::from(self.s[usize::from(r) + 1]) << 32),
            Some(o) => return err(format!("{name} with a scalar base in {o:?}")),
            None => None,
        };
        let exec = self.exec();
        for l in (0..self.lanes).filter(|l| exec >> l & 1 != 0) {
            let v = |k: u8| u64::from(self.v[l][usize::from(f.addr + k)]);
            let address = match base {
                Some(b) => b.wrapping_add(v(0)),
                None => v(0) | v(1) << 32,
            };
            let address = address.wrapping_add(i64::from(f.offset) as u64);
            if let Kind::Format(..) | Kind::StoreFormat(..) = kind {
                return err(missing(name));
            }
            self.lane_access(l, kind, address, |_| true, f.data, f.vdst, f.glc, memory);
        }
        Ok(())
    }

    /// One lane's access at `address`, dword `i` where `inside(4 * (i + 1))` (the bytes up to its end are in range): data
    /// from `v[data]` on, results to `v[vdst]` on.
    /// Stores and atomics are dropped where no range holds the bytes; an atomic there gives 0.
    #[allow(clippy::too_many_arguments)]
    fn lane_access(
        &mut self,
        l: usize,
        kind: Kind,
        address: u64,
        inside: impl Fn(u64) -> bool,
        data: u8,
        vdst: u8,
        glc: bool,
        memory: &mut [(u64, Vec<u8>)],
    ) {
        let at = |i: u64| address.wrapping_add(4 * i) & !3;
        match kind {
            Kind::Format(..) | Kind::StoreFormat(..) => {}
            Kind::Load(n) => {
                for i in 0..n {
                    let v = if inside(4 * (i + 1)) { dword(memory, at(i)) } else { 0 };
                    self.vload(l, vdst + i as u8, v);
                }
            }
            Kind::Store(n) => {
                for i in (0..n).filter(|&i| inside(4 * (i + 1))) {
                    store(memory, at(i), self.v[l][usize::from(data) + i as usize]);
                }
            }
            Kind::Part(bytes, signed, half) => {
                let mut v = 0u32;
                for k in (0..bytes).filter(|_| inside(bytes)) {
                    let b = address.wrapping_add(k);
                    v |= (dword(memory, b & !3) >> (8 * (b & 3)) & 0xFF) << (8 * k);
                }
                let up = 32 - 8 * bytes as u32;
                let v = if signed { ((v << up) as i32 >> up) as u32 } else { v };
                let old = self.v[l][usize::from(vdst)];
                let v = match half {
                    None => v,
                    Some(false) => old & 0xFFFF_0000 | v & 0xFFFF,
                    Some(true) => old & 0xFFFF | v << 16,
                };
                self.vload(l, vdst, v);
            }
            Kind::StorePart(bytes, high) => {
                let v = self.v[l][usize::from(data)] >> if high { 16 } else { 0 };
                for k in (0..bytes).filter(|_| inside(bytes)) {
                    let b = address.wrapping_add(k);
                    let shift = 8 * (b & 3);
                    let word = dword(memory, b & !3) & !(0xFF << shift) | (v >> (8 * k) & 0xFF) << shift;
                    store(memory, b & !3, word);
                }
            }
            Kind::Atomic(f) => {
                let (src, cmp) = (self.v[l][usize::from(data)], self.v[l][(usize::from(data) + 1) & 255]);
                let mut old = 0;
                if inside(4) && held(memory, at(0)) {
                    old = dword(memory, at(0));
                    store(memory, at(0), f(old, src, cmp));
                }
                if glc {
                    self.vload(l, vdst, old);
                }
            }
        }
    }

    /// One lane's typed load of format `format` at `address`, the whole element in range or none of it: its channels
    /// unpacked, the missing ones x, y, z 0 and w one, then the first `n` picked by the V#'s DST_SEL (word 3). With D16
    /// (`half`) each is 16 bits, a float format's the nearest half and an integer one's low bits, two to a VGPR, the other
    /// half of a VGPR only partly written kept.
    #[allow(clippy::too_many_arguments)]
    fn format_load(
        &mut self,
        l: usize,
        n: usize,
        half: Option<bool>,
        format: u32,
        word3: u32,
        address: u64,
        inside: impl Fn(u64) -> bool,
        vdata: u8,
        memory: &[(u64, Vec<u8>)],
    ) {
        let (widths, number) = buffer_format(format).unwrap_or((&[], "unorm"));
        let bytes: u32 = widths.iter().sum::<u32>() / 8;
        let one = if number.ends_with("int") { 1 } else { 1.0f32.to_bits() };
        let mut channels = [0, 0, 0, one];
        if inside(bytes.into()) {
            let mut bits = 0u128;
            for k in 0..u64::from(bytes) {
                let a = address.wrapping_add(k);
                bits |= u128::from(dword(memory, a & !3) >> (8 * (a & 3)) & 0xFF) << (8 * k);
            }
            let mut at = 0;
            for (c, &w) in widths.iter().enumerate() {
                channels[c] = convert((bits >> at) as u32 & (((1u64 << w) - 1) as u32), w, number);
                at += w;
            }
        } else {
            channels = [0; 4];
        }
        let picked: Vec<u32> = (0..n)
            .map(|k| match word3 >> (3 * k) & 7 {
                1 => one,
                c @ 4..=7 => channels[c as usize - 4],
                _ => 0,
            })
            .collect();
        let narrow = |v: u32| if number.ends_with("int") { v & 0xFFFF } else { u32::from(hf::narrow(f64::from(f32::from_bits(v)))) };
        match half {
            None => {
                for (k, v) in picked.into_iter().enumerate() {
                    self.vload(l, vdata + k as u8, v);
                }
            }
            Some(true) => {
                let v = self.v[l][usize::from(vdata)] & 0xFFFF | narrow(picked[0]) << 16;
                self.vload(l, vdata, v);
            }
            Some(false) => {
                for (k, pair) in picked.chunks(2).enumerate() {
                    let r = vdata + k as u8;
                    let high = pair.get(1).map_or(self.v[l][usize::from(r)] & 0xFFFF_0000, |&v| narrow(v) << 16);
                    self.vload(l, r, narrow(pair[0]) | high);
                }
            }
        }
    }

    /// One lane's typed store of format `format` at `address`, the whole element in range or none of it: data channel `k`
    /// (with D16 16 bits, an f16 for a float format, zero- or sign-extended for an integer one) goes to the element's
    /// channel the V#'s DST_SEL entry `k` selects, the channels none selects 0; each is packed as its number format says
    /// and the element's bytes written, the rest of their dwords kept.
    #[allow(clippy::too_many_arguments)]
    fn format_store(
        &mut self,
        l: usize,
        n: usize,
        half: Option<bool>,
        format: u32,
        word3: u32,
        address: u64,
        inside: impl Fn(u64) -> bool,
        vdata: u8,
        memory: &mut [(u64, Vec<u8>)],
    ) {
        let Some((widths, number)) = buffer_format(format) else { return };
        let bytes: u32 = widths.iter().sum::<u32>() / 8;
        if !inside(bytes.into()) {
            return;
        }
        let data: Vec<u32> = (0..n)
            .map(|k| {
                let r = |i: usize| self.v[l][usize::from(vdata) + i];
                let h = match half {
                    None => return r(k),
                    Some(false) => r(k / 2) >> (16 * (k % 2)) & 0xFFFF,
                    Some(true) => r(0) >> 16,
                };
                match number {
                    "uint" => h,
                    "sint" => h as u16 as i16 as i32 as u32,
                    _ => hf::widen(h as u16).to_bits(),
                }
            })
            .collect();
        let mut channels = [0u32; 4];
        for (k, &d) in data.iter().enumerate() {
            if let c @ 4..=7 = word3 >> (3 * k) & 7 {
                channels[c as usize - 4] = d;
            }
        }
        let mut bits = 0u128;
        let mut at = 0;
        for (c, &w) in widths.iter().enumerate() {
            bits |= u128::from(pack(channels[c], w, number)) << at;
            at += w;
        }
        for k in 0..u64::from(bytes) {
            let b = address.wrapping_add(k);
            let shift = 8 * (b & 3);
            let word = dword(memory, b & !3) & !(0xFF << shift) | ((bits >> (8 * k)) as u32 & 0xFF) << shift;
            store(memory, b & !3, word);
        }
    }

    fn vload(&mut self, lane: usize, r: u8, v: u32) {
        self.v[lane][usize::from(r)] = v;
        self.vdef[lane][usize::from(r)] = true;
    }

    fn sop2(&mut self, name: &str, d: Operand, s0: Operand, s1: Operand) -> Result<(), String> {
        let stem = &name[2..];
        match stem {
            "ashr_i64" => {
                let (a, b) = (self.sread64(s0, true)?, self.sread(s1)?);
                let r = ((a as i64) >> (b & 63)) as u64;
                self.scc = r != 0;
                return self.swrite64(d, r);
            }
            "bfe_u64" | "bfe_i64" => {
                let (a, b) = (self.sread64(s0, false)?, self.sread(s1)?);
                let r = bfe(a, b & 63, (b >> 16) & 0x7F, stem == "bfe_i64", 64);
                self.scc = r != 0;
                return self.swrite64(d, r);
            }
            "lshl_b64" | "lshr_b64" => {
                let (a, b) = (self.sread64(s0, false)?, self.sread(s1)?);
                let r = if stem == "lshl_b64" { a << (b & 63) } else { a >> (b & 63) };
                self.scc = r != 0;
                return self.swrite64(d, r);
            }
            "bfm_b64" => {
                let (a, b) = (self.sread(s0)?, self.sread(s1)?);
                return self.swrite64(d, (1u64 << (a & 63)).wrapping_sub(1) << (b & 63));
            }
            _ => {}
        }
        if let Some(op) = stem.strip_suffix("_b64") {
            let (a, b) = (self.sread64(s0, false)?, self.sread64(s1, false)?);
            let r = match (op, logic(op, a, b)) {
                (_, Some(r)) => {
                    self.scc = r != 0;
                    r
                }
                ("cselect", _) => {
                    if self.scc {
                        a
                    } else {
                        b
                    }
                }
                _ => return err(missing(name)),
            };
            return self.swrite64(d, r);
        }
        let (a, b) = (self.sread(s0)?, self.sread(s1)?);
        let (ai, bi) = (a as i32, b as i32);
        let r = match stem {
            "add_u32" => {
                let t = u64::from(a) + u64::from(b);
                self.scc = t >> 32 != 0;
                t as u32
            }
            "sub_u32" => {
                self.scc = b > a;
                a.wrapping_sub(b)
            }
            "addc_u32" => {
                let t = u64::from(a) + u64::from(b) + u64::from(self.scc);
                self.scc = t >> 32 != 0;
                t as u32
            }
            "subb_u32" => {
                let t = u64::from(a).wrapping_sub(u64::from(b)).wrapping_sub(u64::from(self.scc));
                self.scc = t >> 32 != 0;
                t as u32
            }
            "add_i32" => {
                let (r, o) = ai.overflowing_add(bi);
                self.scc = o;
                r as u32
            }
            "sub_i32" => {
                let (r, o) = ai.overflowing_sub(bi);
                self.scc = o;
                r as u32
            }
            "min_i32" | "max_i32" | "min_u32" | "max_u32" => {
                let first = match stem {
                    "min_i32" => ai < bi,
                    "max_i32" => ai > bi,
                    "min_u32" => a < b,
                    _ => a > b,
                };
                self.scc = first;
                if first { a } else { b }
            }
            "lshl_b32" | "lshr_b32" | "ashr_i32" => {
                let r = match stem {
                    "lshl_b32" => a << (b & 31),
                    "lshr_b32" => a >> (b & 31),
                    _ => (ai >> (b & 31)) as u32,
                };
                self.scc = r != 0;
                r
            }
            "lshl1_add_u32" | "lshl2_add_u32" | "lshl3_add_u32" | "lshl4_add_u32" => {
                let n = u32::from(stem.as_bytes()[4] - b'0');
                let t = (u64::from(a) << n) + u64::from(b);
                self.scc = t >> 32 != 0;
                t as u32
            }
            "bfm_b32" => (1u32 << (a & 31)).wrapping_sub(1) << (b & 31),
            "cselect_b32" => {
                if self.scc {
                    a
                } else {
                    b
                }
            }
            "mul_i32" => a.wrapping_mul(b),
            "mul_hi_u32" => ((u64::from(a) * u64::from(b)) >> 32) as u32,
            "mul_hi_i32" => ((i64::from(ai) * i64::from(bi)) >> 32) as u32,
            "bfe_u32" | "bfe_i32" => {
                let r = bfe(a.into(), b & 31, (b >> 16) & 0x7F, stem == "bfe_i32", 32) as u32;
                self.scc = r != 0;
                r
            }
            "absdiff_i32" => {
                let r = ai.wrapping_sub(bi).unsigned_abs();
                self.scc = r != 0;
                r
            }
            "pack_ll_b32_b16" => (a & 0xFFFF) | b << 16,
            "pack_lh_b32_b16" => (a & 0xFFFF) | (b & 0xFFFF_0000),
            "pack_hh_b32_b16" => a >> 16 | (b & 0xFFFF_0000),
            _ => {
                let op = stem.strip_suffix("_b32").ok_or_else(|| missing(name))?;
                let r = logic(op, a.into(), b.into()).ok_or_else(|| missing(name))? as u32;
                self.scc = r != 0;
                r
            }
        };
        self.swrite(d, r)
    }

    fn sop1(&mut self, name: &str, d: Operand, s0: Operand) -> Result<(), String> {
        let stem = &name[2..];
        for (suffix, wide) in [("_saveexec_b64", true), ("_wrexec_b64", true), ("_saveexec_b32", false), ("_wrexec_b32", false)] {
            let Some(op) = stem.strip_suffix(suffix) else { continue };
            if wide != (self.lanes == 64) {
                return err(format!("{name} in a wave of {}", self.lanes));
            }
            let s = if wide { self.sread64(s0, false)? } else { self.sread(s0)?.into() };
            let old = self.exec();
            let new = logic(op, s, old).ok_or_else(|| missing(name))? & self.full();
            self.set_mask(EXEC, new);
            self.scc = new != 0;
            let written = if suffix.starts_with("_saveexec") { old } else { new };
            return if wide { self.swrite64(d, written) } else { self.swrite(d, written as u32) };
        }
        match stem {
            "mov_b64" => {
                let a = self.sread64(s0, false)?;
                return self.swrite64(d, a);
            }
            "cmov_b64" => {
                let a = self.sread64(s0, false)?;
                return if self.scc { self.swrite64(d, a) } else { Ok(()) };
            }
            "not_b64" | "wqm_b64" => {
                let a = self.sread64(s0, false)?;
                let r = if stem == "not_b64" { !a } else { whole_quads(a) };
                self.scc = r != 0;
                return self.swrite64(d, r);
            }
            "bcnt1_i32_b64" | "bcnt0_i32_b64" => {
                let a = self.sread64(s0, false)?;
                let r = if stem.starts_with("bcnt1") { a.count_ones() } else { a.count_zeros() };
                self.scc = r != 0;
                return self.swrite(d, r);
            }
            "ff1_i32_b64" | "ff0_i32_b64" | "flbit_i32_b64" | "flbit_i32_i64" => {
                let a = self.sread64(s0, stem == "flbit_i32_i64")?;
                let r = match stem {
                    "ff1_i32_b64" => scan64(a, a.trailing_zeros()),
                    "ff0_i32_b64" => scan64(!a, (!a).trailing_zeros()),
                    "flbit_i32_b64" => scan64(a, a.leading_zeros()),
                    _ => {
                        let unlike = a ^ ((a as i64 >> 63) as u64);
                        scan64(unlike, unlike.leading_zeros())
                    }
                };
                return self.swrite(d, r);
            }
            "bitreplicate_b64_b32" => {
                let a = self.sread(s0)?;
                let r = (0..32).filter(|i| (a >> i) & 1 != 0).fold(0u64, |r, i| r | 3 << (2 * i));
                return self.swrite64(d, r);
            }
            _ => {}
        }
        let a = self.sread(s0)?;
        let r = match stem {
            "mov_b32" => a,
            "cmov_b32" => {
                if !self.scc {
                    return Ok(());
                }
                a
            }
            "not_b32" | "wqm_b32" | "bcnt1_i32_b32" | "bcnt0_i32_b32" | "abs_i32" => {
                let r = match stem {
                    "not_b32" => !a,
                    "wqm_b32" => whole_quads(a.into()) as u32,
                    "bcnt1_i32_b32" => a.count_ones(),
                    "bcnt0_i32_b32" => a.count_zeros(),
                    _ => (a as i32).unsigned_abs(),
                };
                self.scc = r != 0;
                r
            }
            "brev_b32" => a.reverse_bits(),
            "ff1_i32_b32" => first_set(a),
            "ff0_i32_b32" => first_set(!a),
            "flbit_i32_b32" => last_set(a),
            "flbit_i32" => sign_bits(a),
            "sext_i32_i8" => sext(a, 8) as u32,
            "sext_i32_i16" => sext(a, 16) as u32,
            "bitset0_b32" | "bitset1_b32" => {
                let old = self.sread(d)?;
                let bit = 1u32 << (a & 31);
                if stem == "bitset1_b32" { old | bit } else { old & !bit }
            }
            _ => return err(missing(name)),
        };
        self.swrite(d, r)
    }

    fn sopk(&mut self, name: &str, d: Operand, imm: u16) -> Result<(), String> {
        let k = imm as i16 as i32;
        let r = match &name[2..] {
            "movk_i32" => k as u32,
            "cmovk_i32" => {
                if !self.scc {
                    return Ok(());
                }
                k as u32
            }
            "addk_i32" => {
                let (r, o) = (self.sread(d)? as i32).overflowing_add(k);
                self.scc = o;
                r as u32
            }
            "mulk_i32" => (self.sread(d)? as i32).wrapping_mul(k) as u32,
            _ => return err(missing(name)),
        };
        self.swrite(d, r)
    }

    /// `s_setreg_b32`, `s_setreg_imm32_b32` and `s_getreg_b32`: the float mode, and the flat scratch base, which nothing
    /// the reference runs reads.
    fn hwreg(&mut self, name: &str, d: Operand, simm16: u16, imm32: Option<u32>) -> Result<(), String> {
        let (id, offset, size) = (simm16 & 0x3F, u32::from(simm16 >> 6 & 0x1F), u32::from(simm16 >> 11) + 1);
        let mask = ((1u64 << size) - 1) as u32;
        match (name, id) {
            ("s_getreg_b32", 1) if (self.mode_known >> offset) & mask == mask => self.swrite(d, (self.mode >> offset) & mask),
            ("s_setreg_b32" | "s_setreg_imm32_b32", 1) => {
                let v = match imm32 {
                    Some(v) => v,
                    None => self.sread(d)?,
                };
                self.set_mode(name, mask << offset, (v & mask) << offset).map(drop)
            }
            ("s_setreg_b32" | "s_setreg_imm32_b32", 20 | 21) => Ok(()),
            _ => err(format!("{name} of hwreg {id} [{offset}:{}]", offset + size)),
        }
    }

    /// Sets the float mode's `bits` to `value`: fp32 rounding to nearest even, fp16 rounding of any kind, and fp32
    /// denormals kept or flushed both ways.
    fn set_mode(&mut self, name: &str, bits: u32, value: u32) -> Result<bool, String> {
        self.mode = (self.mode & !bits) | value;
        self.mode_known |= bits;
        let (mode, known) = (self.mode, self.mode_known);
        if known & !0xFF != 0 || mode & 0x3 != 0 || (known & 0x30 != 0 && known & 0x30 != 0x30) || !matches!(mode & 0x30, 0 | 0x30) {
            return err(format!("{name} sets a float mode the reference doesn't take ({mode:#x})"));
        }
        Ok(false)
    }

    /// An fp32 operand as an operation reads it: flushed to zero where the mode says.
    fn input(&self, bits: u32) -> f32 {
        let x = f32::from_bits(bits);
        if self.flushes() && x.is_subnormal() { 0.0f32.copysign(x) } else { x }
    }

    /// How fp16 results round: the float mode's bits 2-3.
    fn round16(&self) -> u32 {
        self.mode >> 2 & 3
    }

    /// Whether fp32 denormals flush to zero.
    fn flushes(&self) -> bool {
        self.mode_known & 0x30 == 0x30 && self.mode & 0x30 == 0
    }

    fn sopc(&mut self, name: &str, s0: Operand, s1: Operand) -> Result<(), String> {
        let stem = &name[2..];
        self.scc = if let Some(rest) = stem.strip_prefix("cmp_") {
            let (cond, ty) = rest.split_at(2);
            let (a, b) = match ty {
                "_u64" => (i128::from(self.sread64(s0, false)?), i128::from(self.sread64(s1, false)?)),
                "_i32" => (i128::from(self.sread(s0)? as i32), i128::from(self.sread(s1)? as i32)),
                _ => (i128::from(self.sread(s0)?), i128::from(self.sread(s1)?)),
            };
            match cond {
                "eq" => a == b,
                "lg" => a != b,
                "lt" => a < b,
                "ge" => a >= b,
                "gt" => a > b,
                "le" => a <= b,
                _ => return err(missing(name)),
            }
        } else if let Some(rest) = stem.strip_prefix("bitcmp") {
            let bit = if rest.ends_with("_b64") {
                (self.sread64(s0, false)? >> (self.sread(s1)? & 63)) & 1
            } else {
                u64::from((self.sread(s0)? >> (self.sread(s1)? & 31)) & 1)
            };
            (bit != 0) == rest.starts_with('1')
        } else {
            return err(missing(name));
        };
        Ok(())
    }

    fn valu(&mut self, op: Op, v: &Valu) -> Result<(), String> {
        let name = op.name();
        if matches!(name, "v_nop" | "v_pipeflush" | "v_clrexcp") {
            return Ok(());
        }
        let permlane = matches!(name, "v_permlane16_b32" | "v_permlanex16_b32");
        let dot = name.starts_with("v_dot") && !name.contains("f16");
        let packed = name.starts_with("v_pk_") || name.starts_with("v_fma_mix");
        let sixteen = integer16(name) || float16(name) || packed || (name.starts_with("v_cmp") && name.ends_with("_f16"));
        let saturates = matches!(
            name,
            "v_add_nc_u16"
                | "v_add_nc_i16"
                | "v_sub_nc_u16"
                | "v_sub_nc_i16"
                | "v_add_nc_u32"
                | "v_add_nc_i32"
                | "v_sub_nc_u32"
                | "v_sub_nc_i32"
                | "v_subrev_nc_u32"
        ) || float16(name)
            || packed;
        if (v.opsel != 0 && !permlane && !dot && !sixteen) || (v.clamp && !saturates) || v.omod != 0 {
            return err(format!("{name} with a modifier the reference doesn't take"));
        }
        self.dpp = None;
        self.sdwa = v.sdwa;
        if v.sdwa.is_some() && (name.contains("f64") || name.contains("lane")) {
            return err(format!("{name} with SDWA isn't in the reference"));
        }
        if let Some(dpp) = &v.dpp {
            let vop = matches!(v.enc, Some(ValuEnc::Vop1 | ValuEnc::Vop2 | ValuEnc::Vopc));
            if !vop || name.contains("_co_") || name.contains("lane") || name.contains("f64") || name.ends_with("64") {
                return err(format!("{name} with DPP isn't in the reference"));
            }
            self.dpp = Some(self.dpp_source(dpp, v.src[0].ok_or("DPP without source 0")?)?);
        }
        let src = |i: usize| v.src[i].ok_or_else(|| format!("{name} without source {i}"));
        if permlane {
            let (fetch_inactive, bound_ctrl) = (v.opsel & 1 != 0, v.opsel & 2 != 0);
            let Operand::Vgpr(x) = src(0)? else { return err(format!("{name} of a source that isn't a VGPR")) };
            let (lo, hi) = (self.sread(src(1)?)?, self.sread(src(2)?)?);
            let (exec, d) = (self.exec(), usize::from(v.vdst));
            let mut out = vec![None; self.lanes];
            for l in (0..self.lanes).filter(|l| (exec >> l) & 1 != 0) {
                let k = l % 16;
                let sel = ((if k < 8 { lo } else { hi }) >> (4 * (k % 8))) & 15;
                let row = if name == "v_permlanex16_b32" { (l / 16) ^ 1 } else { l / 16 };
                let from = row * 16 + sel as usize;
                out[l] =
                    if fetch_inactive || (exec >> from) & 1 != 0 { Some(self.v[from][usize::from(x)]) } else { bound_ctrl.then_some(0) };
            }
            for (l, r) in out.into_iter().enumerate() {
                if let Some(r) = r {
                    (self.v[l][d], self.vdef[l][d]) = (r, true);
                }
            }
            return Ok(());
        }
        if matches!(name, "v_movrels_b32" | "v_movreld_b32" | "v_movrelsd_b32" | "v_movrelsd_2_b32") {
            if self.dpp.is_some() || self.sdwa.is_some() || v.abs | v.neg != 0 || v.clamp {
                return err(format!("{name} with a modifier the reference doesn't take"));
            }
            let m0 = u64::from(self.sread(Operand::M0)?);
            let (from, to) = match name {
                "v_movrels_b32" => (Some(m0), None),
                "v_movreld_b32" => (None, Some(m0)),
                "v_movrelsd_b32" => (Some(m0), Some(m0)),
                _ => (Some(m0 & 0x3FF), Some(m0 >> 16 & 0x3FF)),
            };
            let source = src(0)?;
            let read = match (from, source) {
                (Some(index), Operand::Vgpr(base)) => Some(u64::from(base) + index),
                (Some(_), _) => return err(format!("{name} of a relative source that isn't a VGPR")),
                (None, _) => None,
            };
            let d = to.map_or(Some(usize::from(v.vdst)), |index| {
                let at = u64::from(v.vdst) + index;
                (at < super::CASE_VGPRS as u64).then_some(at as usize)
            });
            let exec = self.exec();
            for l in (0..self.lanes).filter(|l| exec >> l & 1 != 0) {
                let x = match read {
                    Some(at) if at < super::CASE_VGPRS as u64 => self.v[l][at as usize],
                    Some(_) => self.v[l][0],
                    None => self.vread(source, l)?,
                };
                if let Some(d) = d {
                    (self.v[l][d], self.vdef[l][d]) = (x, true);
                }
            }
            return Ok(());
        }
        if matches!(name, "v_lshlrev_b64" | "v_lshrrev_b64" | "v_ashrrev_i64") {
            let (exec, d) = (self.exec(), usize::from(v.vdst));
            for l in (0..self.lanes).filter(|l| (exec >> l) & 1 != 0) {
                let s = self.vread(src(0)?, l)? & 63;
                let a = match src(1)? {
                    Operand::Vgpr(n) => u64::from(self.v[l][usize::from(n)]) | u64::from(self.v[l][usize::from(n) + 1]) << 32,
                    o => self.sread64(o, name == "v_ashrrev_i64")?,
                };
                let r = match name {
                    "v_lshlrev_b64" => a << s,
                    "v_lshrrev_b64" => a >> s,
                    _ => ((a as i64) >> s) as u64,
                };
                (self.v[l][d], self.v[l][d + 1]) = (r as u32, (r >> 32) as u32);
                (self.vdef[l][d], self.vdef[l][d + 1]) = (true, true);
            }
            return Ok(());
        }
        let sdst = || Operand::scalar(v.vdst).ok_or_else(|| format!("{name}'s destination"));
        let exec = self.exec();
        match name {
            "v_readfirstlane_b32" => {
                let lane = if exec == 0 { 0 } else { exec.trailing_zeros() as usize };
                let x = self.vread(src(0)?, lane)?;
                return self.swrite(sdst()?, x);
            }
            "v_readlane_b32" => {
                let lane = self.sread(src(1)?)? as usize & (self.lanes - 1);
                let x = self.vread(src(0)?, lane)?;
                return self.swrite(sdst()?, x);
            }
            "v_writelane_b32" => {
                let lane = self.sread(src(1)?)? as usize & (self.lanes - 1);
                let x = self.sread(src(0)?)?;
                self.v[lane][usize::from(v.vdst)] = x;
                self.vdef[lane][usize::from(v.vdst)] = true;
                return Ok(());
            }
            _ => {}
        }
        let compare = name.starts_with("v_cmp");
        let mut bits = 0u64;
        let mut results = Vec::with_capacity(self.lanes);
        for l in 0..self.lanes {
            let written = self.dpp.as_ref().is_none_or(|d| d[l].is_some());
            if (exec >> l) & 1 == 0 || !written {
                results.push(None);
                continue;
            }
            let (mut r, bit) = if compare { (None, self.cmp(name, v, l)?) } else { self.lane(name, v, l)? };
            if self.flushes() && float_result(name) {
                r = r.map(|x| if f32::from_bits(x).is_subnormal() { x & 0x8000_0000 } else { x });
            }
            if bit {
                bits |= 1 << l;
            }
            results.push(r);
        }
        for (l, r) in results.into_iter().enumerate() {
            if let Some(mut r) = r {
                if let Some(s) = self.sdwa {
                    let (offset, width) = sdwa_part(s.dst_sel)?;
                    let field = bfe(u64::from(r), 0, width, s.dst_unused == 1, 32) as u32;
                    let ones = if width == 32 { u32::MAX } else { (1 << width) - 1 };
                    r = match s.dst_unused {
                        2 => (field & ones) << offset | self.v[l][usize::from(v.vdst)] & !(ones << offset),
                        1 => field << offset,
                        _ => (field & ones) << offset,
                    };
                }
                if op.half_result() && self.sdwa.is_none() && !name.starts_with("v_fma_mix") {
                    let old = self.v[l][usize::from(v.vdst)];
                    r = if v.opsel & 8 != 0 { old & 0xFFFF | r << 16 } else { old & 0xFFFF_0000 | r & 0xFFFF };
                }
                self.v[l][usize::from(v.vdst)] = r;
                self.vdef[l][usize::from(v.vdst)] = true;
            }
        }
        let mask_dst = if compare {
            match v.enc {
                Some(ValuEnc::Vop3) => v.sdst,
                _ => v.sdst.or(Some(Operand::VccLo)),
            }
        } else if name.contains("_co_") {
            v.sdst
        } else {
            None
        };
        match mask_dst {
            None | Some(Operand::Null) => Ok(()),
            Some(o) => {
                let r = reg(o).ok_or_else(|| format!("{name} writing {o:?}"))?;
                self.set_mask(r, bits);
                Ok(())
            }
        }
    }

    /// Source `i` of lane `l`: as DPP read it, or the byte or word SDWA selects, zero- or sign-extended.
    fn u(&self, v: &Valu, i: usize, l: usize) -> Result<u32, String> {
        let x = match &self.dpp {
            Some(d) if i == 0 => d[l].ok_or("a lane DPP doesn't write")?,
            _ => self.vread(v.src[i].ok_or("a missing source")?, l)?,
        };
        let Some(s) = self.sdwa.filter(|_| i < 2) else { return Ok(x) };
        let (sel, sext) = if i == 0 { (s.src0_sel, s.src0_sext) } else { (s.src1_sel, s.src1_sext) };
        let (offset, width) = sdwa_part(sel)?;
        Ok(bfe(u64::from(x), offset, width, sext, 32) as u32)
    }

    /// DPP's source 0 in each lane, from the RDNA2 ISA: DPP16 reads within rows of 16 lanes by its control, a source
    /// past the row or off in EXEC without `fetch_inactive` reading 0 with `bound_ctrl` and leaving the lane unwritten
    /// without it, and lanes off in `row_mask` or `bank_mask` unwritten; DPP8 reads within groups of 8 by 3-bit
    /// selectors and writes every lane, an inactive source reading 0 without `fetch_inactive`.
    fn dpp_source(&self, dpp: &Dpp, src0: Operand) -> Result<Vec<Option<u32>>, String> {
        let Operand::Vgpr(r) = src0 else { return err("DPP of a source that isn't a VGPR") };
        let exec = self.exec();
        let mut out = Vec::with_capacity(self.lanes);
        for l in 0..self.lanes {
            let (row, i) = (l / 16, l % 16);
            let (from, fetch_inactive, zero, written) = match *dpp {
                Dpp::Lanes { selectors, fetch_inactive } => {
                    (Some(l / 8 * 8 + (selectors as usize >> (3 * (l % 8)) & 7)), fetch_inactive, true, true)
                }
                Dpp::Row { ctrl, fetch_inactive, bound_ctrl, bank_mask, row_mask } => {
                    let n = usize::from(ctrl & 15);
                    let from = match ctrl {
                        0..=0xFF => Some(l / 4 * 4 + (usize::from(ctrl) >> (2 * (l % 4)) & 3)),
                        0x101..=0x10F => (i + n < 16).then_some(l + n),
                        0x111..=0x11F => (i >= n).then(|| l - n),
                        0x121..=0x12F => Some(row * 16 + (i + 16 - n) % 16),
                        0x140 => Some(row * 16 + 15 - i),
                        0x141 => Some(l / 8 * 8 + 7 - l % 8),
                        0x150..=0x15F => Some(row * 16 + n),
                        0x160..=0x16F => Some(row * 16 + (i ^ n)),
                        _ => return err(format!("DPP control {ctrl:#x}")),
                    };
                    let written = (row_mask >> row) & 1 != 0 && (bank_mask >> (i / 4)) & 1 != 0;
                    (from, fetch_inactive, bound_ctrl, written)
                }
            };
            let valid = from.filter(|&f| fetch_inactive || (exec >> f) & 1 != 0);
            let value = match valid {
                Some(f) => Some(self.v[f][usize::from(r)]),
                None => zero.then_some(0),
            };
            out.push(if written { value } else { None });
        }
        Ok(out)
    }

    /// Source `i`'s low half, or its high half where `opsel` picks it, zero- or sign-extended.
    fn half16(&self, v: &Valu, i: usize, l: usize, signed: bool) -> Result<i64, String> {
        if ((v.abs | v.neg) >> i) & 1 != 0 {
            return err("float modifiers on a 16-bit integer source");
        }
        let x = self.u(v, i, l)? >> if (v.opsel >> i) & 1 != 0 { 16 } else { 0 };
        Ok(if signed { i64::from(x as u16 as i16) } else { i64::from(x as u16) })
    }

    /// Source `i`'s half bits: the half `opsel` picks, an inline float as its half, with `abs` and `neg` on the sign bit
    /// where `float`.
    fn h16(&self, v: &Valu, i: usize, l: usize, float: bool) -> Result<u16, String> {
        let x = match v.src[i] {
            Some(Operand::Float(f)) => u32::from(f.half_bits()),
            _ => self.u(v, i, l)?,
        };
        let mut x = (x >> if (v.opsel >> i) & 1 != 0 { 16 } else { 0 }) as u16;
        let (abs, neg) = ((v.abs >> i) & 1 != 0, (v.neg >> i) & 1 != 0);
        if (abs || neg) && !float {
            return err("float modifiers on a 16-bit integer source");
        }
        if abs {
            x &= 0x7FFF;
        }
        if neg {
            x ^= 0x8000;
        }
        Ok(x)
    }

    /// A packed operation's dword: the low half from each source's half `opsel` picks, the high from the one `opsel_hi`
    /// picks (VOP2's `v_pk_fmac_f16` the low and the high halves), with `neg` and `neg_hi` on f16 halves' signs. An inline
    /// float is an f16 operation's half in the low half and 0 in the high one.
    fn packed(&self, name: &str, v: &Valu, l: usize) -> Result<u32, String> {
        let stem = &name[5..];
        let float = name.ends_with("_f16");
        let (opsel, opsel_hi) = if v.enc == Some(ValuEnc::Vop3p) { (v.opsel, v.opsel_hi) } else { (0, 0b111) };
        if !float && (v.neg | v.neg_hi) != 0 {
            return err("negated integer halves");
        }
        let word = |i: usize| match v.src[i] {
            Some(Operand::Float(f)) if float => Ok(u32::from(f.half_bits())),
            _ => self.u(v, i, l),
        };
        let mut out = 0;
        for (part, picks, negs) in [(0, opsel, v.neg), (1, opsel_hi, v.neg_hi)] {
            let mut h = [0u16; 3];
            for (i, x) in h.iter_mut().enumerate().filter(|(i, _)| v.src[*i].is_some()) {
                *x = (word(i)? >> if (picks >> i) & 1 != 0 { 16 } else { 0 }) as u16
                    ^ if float && (negs >> i) & 1 != 0 { 0x8000 } else { 0 };
            }
            let r = if float {
                let d = hf::widen((self.v[l][usize::from(v.vdst)] >> (16 * part)) as u16);
                hf::op(&format!("v_{stem}"), &h.map(hf::widen), d, 0.0, v.clamp, self.round16()).ok_or_else(|| missing(name))?
            } else {
                let signed = stem.ends_with("i16");
                let [a, b, c] = h.map(|x| if signed { i64::from(x as i16) } else { i64::from(x) });
                let r = match stem {
                    "add_u16" | "add_i16" => a + b,
                    "sub_u16" | "sub_i16" => a - b,
                    "mul_lo_u16" => a * b,
                    "mad_u16" | "mad_i16" => a * b + c,
                    "lshlrev_b16" => b << (a & 15),
                    "lshrrev_b16" | "ashrrev_i16" => b >> (a & 15),
                    "max_u16" | "max_i16" => a.max(b),
                    "min_u16" | "min_i16" => a.min(b),
                    _ => return err(missing(name)),
                };
                let r = match (v.clamp, stem.starts_with("add") || stem.starts_with("sub")) {
                    (false, _) => r,
                    (true, true) if signed => r.clamp(-0x8000, 0x7FFF),
                    (true, true) => r.clamp(0, 0xFFFF),
                    (true, false) => return err(format!("{name} with clamp")),
                };
                r as u16
            };
            out |= u32::from(r) << (16 * part);
        }
        Ok(out)
    }

    /// `v_fma_mix_f32` and its f16 forms: each source an fp32 register, or where `opsel_hi` sets its bit the f16 half
    /// `opsel` picks (an inline float's half in the low half and 0 in the high one), with `neg_hi` its `abs`; one fused multiply-add in fp32, then for mixlo and mixhi narrowed into the
    /// destination's low or high half.
    fn mix(&self, name: &str, v: &Valu, l: usize) -> Result<u32, String> {
        let mut s = [0.0f32; 3];
        for (i, x) in s.iter_mut().enumerate() {
            let half = (v.opsel_hi >> i) & 1 != 0;
            let word = |l| match v.src[i] {
                Some(Operand::Float(f)) => Ok(u32::from(f.half_bits())),
                _ => self.u(v, i, l),
            };
            *x = match v.src[i] {
                _ if half => hf::widen((word(l)? >> if (v.opsel >> i) & 1 != 0 { 16 } else { 0 }) as u16),
                _ => self.input(self.u(v, i, l)?),
            };
            if (v.neg_hi >> i) & 1 != 0 {
                *x = x.abs();
            }
            if (v.neg >> i) & 1 != 0 {
                *x = -*x;
            }
        }
        let mode = if name == "v_fma_mix_f32" { 0 } else { self.round16() };
        let (p, c) = (f64::from(s[0]) * f64::from(s[1]), f64::from(s[2]));
        let exact = if mode == 0 { s[0].mul_add(s[1], s[2]).into() } else { hf::zero_sign(hf::odd_sum(p, c), p, c, mode) };
        let exact = if v.clamp { hf::saturate(exact) } else { exact };
        let r = exact as f32;
        let old = self.v[l][usize::from(v.vdst)];
        let h = u32::from(hf::round(exact, mode));
        Ok(match name {
            "v_fma_mix_f32" => r.to_bits(),
            "v_fma_mixlo_f16" => old & 0xFFFF_0000 | h,
            _ => old & 0xFFFF | h << 16,
        })
    }

    /// An f16 operation's result: its 16 bits, or the 32 of the packing ones and `v_cvt_f32_f16`.
    fn f16_lane(&self, name: &str, v: &Valu, l: usize) -> Result<u32, String> {
        let w = |i: usize| -> Result<f32, String> { Ok(hf::widen(self.h16(v, i, l, true)?)) };
        let int = |r: i32| if v.clamp { err(format!("{name} with clamp")) } else { Ok(r as u32 & 0xFFFF) };
        let pack = |lo: i32, hi: i32| (lo as u32 & 0xFFFF) | (hi as u32) << 16;
        let saturate = |x: f64| if v.clamp { hf::saturate(x) } else { x };
        let signed = name.contains("i16");
        Ok(match name {
            "v_ldexp_f16" => hf::round(saturate(hf::ldexp(w(0)?, self.h16(v, 1, l, false)? as i16)), self.round16()).into(),
            "v_frexp_exp_i16_f16" => int(hf::frexp_exp(w(0)?))?,
            "v_cvt_f16_u16" | "v_cvt_f16_i16" => hf::round(saturate(self.half16(v, 0, l, signed)? as f64), self.round16()).into(),
            "v_cvt_u16_f16" | "v_cvt_i16_f16" => int(hf::to_int16(w(0)?, signed))?,
            "v_cvt_norm_i16_f16" | "v_cvt_norm_u16_f16" => int(hf::norm(w(0)?, signed))?,
            "v_cvt_pknorm_i16_f16" | "v_cvt_pknorm_u16_f16" => pack(hf::norm(w(0)?, signed), hf::norm(w(1)?, signed)),
            "v_pack_b32_f16" => u32::from(self.h16(v, 0, l, true)?) | u32::from(self.h16(v, 1, l, true)?) << 16,
            "v_cvt_f16_f32" => hf::round(saturate(self.f(v, 0, l)?.into()), self.round16()).into(),
            "v_cvt_f32_f16" => (saturate(w(0)?.into()) as f32).to_bits(),
            "v_fmac_f16" if v.opsel & 0b1100 != 0 => return err(format!("{name} with a half-selected accumulator")),
            _ => {
                let mut s = [0.0; 3];
                for (i, x) in s.iter_mut().enumerate().filter(|(i, _)| v.src[*i].is_some()) {
                    *x = w(i)?;
                }
                let d = hf::widen(self.v[l][usize::from(v.vdst)] as u16);
                let k = hf::widen(v.k.unwrap_or(0) as u16);
                hf::op(name, &s, d, k, v.clamp, self.round16()).ok_or_else(|| missing(name))?.into()
            }
        })
    }

    /// A 16-bit integer operation's result: its 16 bits, or the 32 of `v_mad_u32_u16` and `v_mad_i32_i16`.
    fn int16(&self, name: &str, v: &Valu, l: usize) -> Result<u32, String> {
        let signed = name.contains("i16");
        let h = |i: usize| self.half16(v, i, l, signed);
        let sorted = || -> Result<[i64; 3], String> {
            let mut x = [h(0)?, h(1)?, h(2)?];
            x.sort();
            Ok(x)
        };
        let r = match &name[2..] {
            "add_nc_u16" | "add_nc_i16" | "sub_nc_u16" | "sub_nc_i16" => {
                let r = if name.contains("add") { h(0)? + h(1)? } else { h(0)? - h(1)? };
                if v.clamp { if signed { r.clamp(-0x8000, 0x7FFF) } else { r.clamp(0, 0xFFFF) } } else { r }
            }
            "mul_lo_u16" => h(0)? * h(1)?,
            "lshlrev_b16" => h(1)? << (self.half16(v, 0, l, false)? & 15),
            "lshrrev_b16" | "ashrrev_i16" => h(1)? >> (self.half16(v, 0, l, false)? & 15),
            "max_u16" | "max_i16" => h(0)?.max(h(1)?),
            "min_u16" | "min_i16" => h(0)?.min(h(1)?),
            "max3_u16" | "max3_i16" => sorted()?[2],
            "min3_u16" | "min3_i16" => sorted()?[0],
            "med3_u16" | "med3_i16" => sorted()?[1],
            "mad_u16" | "mad_i16" => h(0)? * h(1)? + h(2)?,
            "mad_u32_u16" | "mad_i32_i16" => h(0)? * h(1)? + i64::from(self.u(v, 2, l)?),
            _ => return err(missing(name)),
        };
        Ok(r as u32)
    }

    fn f(&self, v: &Valu, i: usize, l: usize) -> Result<f32, String> {
        if self.sdwa.is_some_and(|s| [s.src0_sext, s.src1_sext].get(i) == Some(&true)) {
            return err("SDWA sign extension of a float source");
        }
        let mut x = self.input(self.u(v, i, l)?);
        if (v.abs >> i) & 1 != 0 {
            x = x.abs();
        }
        if (v.neg >> i) & 1 != 0 {
            x = -x;
        }
        Ok(x)
    }

    fn cmp(&self, name: &str, v: &Valu, l: usize) -> Result<bool, String> {
        let rest = name.strip_prefix("v_cmpx_").or_else(|| name.strip_prefix("v_cmp_")).unwrap_or(name);
        let (cond, ty) = rest.rsplit_once('_').ok_or_else(|| missing(name))?;
        Ok(match ty {
            "f32" => {
                let (a, b) = (self.f(v, 0, l)?, self.f(v, 1, l)?);
                float_compare(cond, a, b).ok_or_else(|| missing(name))?
            }
            "f16" if cond == "class" => {
                let m = self.h16(v, 1, l, false)?;
                (m >> hf::class(self.h16(v, 0, l, true)?)) & 1 != 0
            }
            "f16" => {
                let (a, b) = (hf::widen(self.h16(v, 0, l, true)?), hf::widen(self.h16(v, 1, l, true)?));
                float_compare(cond, a, b).ok_or_else(|| missing(name))?
            }
            "i32" | "u32" | "i16" | "u16" => {
                let (a, b) = if ty.ends_with("16") {
                    (self.half16(v, 0, l, ty == "i16")?, self.half16(v, 1, l, ty == "i16")?)
                } else {
                    let (a, b) = (self.u(v, 0, l)?, self.u(v, 1, l)?);
                    if ty == "i32" { (i64::from(a as i32), i64::from(b as i32)) } else { (a.into(), b.into()) }
                };
                match cond {
                    "f" => false,
                    "t" => true,
                    "eq" => a == b,
                    "ne" | "lg" => a != b,
                    "lt" => a < b,
                    "le" => a <= b,
                    "gt" => a > b,
                    "ge" => a >= b,
                    _ => return err(missing(name)),
                }
            }
            _ => return err(missing(name)),
        })
    }

    /// One lane of a vector operation: its result and its lane-mask bit (a carry out).
    fn lane(&self, name: &str, v: &Valu, l: usize) -> Result<(Option<u32>, bool), String> {
        let u = |i: usize| self.u(v, i, l);
        let f = |i: usize| self.f(v, i, l);
        let k = || v.k.map(|k| self.input(k)).ok_or("a missing constant");
        let u24 = |x: u32| u64::from(x & 0xFF_FFFF);
        let i24 = |x: u32| i64::from(sext(x & 0xFF_FFFF, 24));
        let lane_bit = |o: Option<Operand>| -> Result<bool, String> { Ok((self.mask_src(o.ok_or("a missing mask")?)? >> l) & 1 != 0) };
        let med3 = |a: f32, b: f32, c: f32| a.min(b).max(a.max(b).min(c));
        if integer16(name) && !name.starts_with("v_cmp") {
            return Ok((Some(self.int16(name, v, l)?), false));
        }
        if float16(name) {
            return Ok((Some(self.f16_lane(name, v, l)?), false));
        }
        if name.starts_with("v_pk_") {
            return Ok((Some(self.packed(name, v, l)?), false));
        }
        if name.starts_with("v_fma_mix") {
            return Ok((Some(self.mix(name, v, l)?), false));
        }
        let r: u32 = match name {
            "v_mov_b32" => u(0)?,
            "v_not_b32" => !u(0)?,
            "v_bfrev_b32" => u(0)?.reverse_bits(),
            "v_ffbl_b32" => first_set(u(0)?),
            "v_ffbh_u32" => last_set(u(0)?),
            "v_ffbh_i32" => sign_bits(u(0)?),
            "v_add_nc_u32" if v.clamp => u(0)?.saturating_add(u(1)?),
            "v_add_nc_i32" if v.clamp => (u(0)? as i32).saturating_add(u(1)? as i32) as u32,
            "v_sub_nc_u32" if v.clamp => u(0)?.saturating_sub(u(1)?),
            "v_sub_nc_i32" if v.clamp => (u(0)? as i32).saturating_sub(u(1)? as i32) as u32,
            "v_subrev_nc_u32" if v.clamp => u(1)?.saturating_sub(u(0)?),
            "v_add_nc_u32" | "v_add_nc_i32" => u(0)?.wrapping_add(u(1)?),
            "v_sub_nc_u32" | "v_sub_nc_i32" => u(0)?.wrapping_sub(u(1)?),
            "v_subrev_nc_u32" => u(1)?.wrapping_sub(u(0)?),
            "v_mul_lo_u32" | "v_mul_lo_i32" => u(0)?.wrapping_mul(u(1)?),
            "v_mul_hi_u32" => ((u64::from(u(0)?) * u64::from(u(1)?)) >> 32) as u32,
            "v_mul_hi_i32" => ((i64::from(u(0)? as i32) * i64::from(u(1)? as i32)) >> 32) as u32,
            "v_mul_u32_u24" => (u24(u(0)?) * u24(u(1)?)) as u32,
            "v_mul_hi_u32_u24" => ((u24(u(0)?) * u24(u(1)?)) >> 32) as u32,
            "v_mul_i32_i24" => (i24(u(0)?) * i24(u(1)?)) as u32,
            "v_mul_hi_i32_i24" => ((i24(u(0)?) * i24(u(1)?)) >> 32) as u32,
            "v_dot4c_i32_i8" => dot(u(0)?, u(1)?, self.vread(Operand::Vgpr(v.vdst), l)?, 8, true),
            "v_dot4_i32_i8" | "v_dot4_u32_u8" | "v_dot2_i32_i16" | "v_dot2_u32_u16" | "v_dot8_i32_i4" | "v_dot8_u32_u4" => {
                let h = |i: usize| -> Result<u32, String> { Ok(halves(u(i)?, (v.opsel >> i) & 1 != 0, (v.opsel_hi >> i) & 1 != 0)) };
                let width = match name.as_bytes()[5] {
                    b'2' => 16,
                    b'4' => 8,
                    _ => 4,
                };
                dot(h(0)?, h(1)?, h(2)?, width, name.contains("_i32_"))
            }
            "v_mad_u32_u24" => ((u24(u(0)?) * u24(u(1)?)) as u32).wrapping_add(u(2)?),
            "v_mad_i32_i24" => ((i24(u(0)?) * i24(u(1)?)) as u32).wrapping_add(u(2)?),
            "v_and_b32" => u(0)? & u(1)?,
            "v_or_b32" => u(0)? | u(1)?,
            "v_xor_b32" => u(0)? ^ u(1)?,
            "v_xnor_b32" => !(u(0)? ^ u(1)?),
            "v_lshlrev_b32" => u(1)? << (u(0)? & 31),
            "v_lshrrev_b32" => u(1)? >> (u(0)? & 31),
            "v_ashrrev_i32" => ((u(1)? as i32) >> (u(0)? & 31)) as u32,
            "v_min_u32" => u(0)?.min(u(1)?),
            "v_max_u32" => u(0)?.max(u(1)?),
            "v_min_i32" => (u(0)? as i32).min(u(1)? as i32) as u32,
            "v_max_i32" => (u(0)? as i32).max(u(1)? as i32) as u32,
            "v_bfm_b32" => (1u32 << (u(0)? & 31)).wrapping_sub(1) << (u(1)? & 31),
            "v_bcnt_u32_b32" => u(0)?.count_ones().wrapping_add(u(1)?),
            "v_mbcnt_lo_u32_b32" => {
                let m = if l >= 32 { u32::MAX } else { (1u32 << l) - 1 };
                (u(0)? & m).count_ones().wrapping_add(u(1)?)
            }
            "v_mbcnt_hi_u32_b32" => {
                let m = if l < 32 { 0 } else { (1u32 << (l - 32)) - 1 };
                (u(0)? & m).count_ones().wrapping_add(u(1)?)
            }
            "v_add3_u32" => u(0)?.wrapping_add(u(1)?).wrapping_add(u(2)?),
            "v_xor3_b32" => u(0)? ^ u(1)? ^ u(2)?,
            "v_or3_b32" => u(0)? | u(1)? | u(2)?,
            "v_and_or_b32" => (u(0)? & u(1)?) | u(2)?,
            "v_lshl_or_b32" => (u(0)? << (u(1)? & 31)) | u(2)?,
            "v_lshl_add_u32" => (u(0)? << (u(1)? & 31)).wrapping_add(u(2)?),
            "v_add_lshl_u32" => u(0)?.wrapping_add(u(1)?) << (u(2)? & 31),
            "v_xad_u32" => (u(0)? ^ u(1)?).wrapping_add(u(2)?),
            "v_bfe_u32" | "v_bfe_i32" => bfe(u(0)?.into(), u(1)? & 31, u(2)? & 31, name == "v_bfe_i32", 32) as u32,
            "v_bfi_b32" => (u(0)? & u(1)?) | (!u(0)? & u(2)?),
            "v_alignbit_b32" => ((u64::from(u(0)?) << 32 | u64::from(u(1)?)) >> (u(2)? & 31)) as u32,
            "v_alignbyte_b32" => ((u64::from(u(0)?) << 32 | u64::from(u(1)?)) >> ((u(2)? & 3) * 8)) as u32,
            "v_min3_u32" => u(0)?.min(u(1)?).min(u(2)?),
            "v_max3_u32" => u(0)?.max(u(1)?).max(u(2)?),
            "v_med3_u32" => {
                let (a, b, c) = (u(0)?, u(1)?, u(2)?);
                a.min(b).max(a.max(b).min(c))
            }
            "v_min3_i32" => (u(0)? as i32).min(u(1)? as i32).min(u(2)? as i32) as u32,
            "v_max3_i32" => (u(0)? as i32).max(u(1)? as i32).max(u(2)? as i32) as u32,
            "v_med3_i32" => {
                let (a, b, c) = (u(0)? as i32, u(1)? as i32, u(2)? as i32);
                a.min(b).max(a.max(b).min(c)) as u32
            }
            "v_sad_u32" => u(0)?.abs_diff(u(1)?).wrapping_add(u(2)?),
            "v_perm_b32" => {
                let (both, sel) = (u64::from(u(0)?) << 32 | u64::from(u(1)?), u(2)?);
                (0..4).fold(0, |r, i| {
                    let byte = match sel >> (8 * i) & 0xFF {
                        s @ 0..=7 => (both >> (8 * s) & 0xFF) as u32,
                        s @ 8..=11 => 0xFF * (both >> (16 * (s - 8) + 15) & 1) as u32,
                        12 => 0,
                        _ => 0xFF,
                    };
                    r | byte << (8 * i)
                })
            }
            "v_sad_u8" | "v_sad_hi_u8" | "v_sad_u16" => {
                let (a, b, width) = (u(0)?, u(1)?, if name == "v_sad_u16" { 16 } else { 8 });
                let part = |x: u32, k: u32| (x >> (width * k)) & ((1 << width) - 1);
                let sum: u32 = (0..32 / width).map(|k| part(a, k).abs_diff(part(b, k))).sum();
                (if name == "v_sad_hi_u8" { sum << 16 } else { sum }).wrapping_add(u(2)?)
            }
            "v_cndmask_b32" => {
                if lane_bit(v.src[2])? {
                    u(1)?
                } else {
                    u(0)?
                }
            }
            "v_add_co_u32" | "v_sub_co_u32" | "v_subrev_co_u32" | "v_add_co_ci_u32" | "v_sub_co_ci_u32" | "v_subrev_co_ci_u32" => {
                let (mut a, mut b) = (u64::from(u(0)?), u64::from(u(1)?));
                if name.starts_with("v_subrev") {
                    std::mem::swap(&mut a, &mut b);
                }
                let c = if name.contains("_ci_") { u64::from(lane_bit(v.src[2])?) } else { 0 };
                let t = if name.starts_with("v_add") { a + b + c } else { a.wrapping_sub(b).wrapping_sub(c) };
                return Ok((Some(t as u32), t >> 32 != 0));
            }
            "v_add_f32" => (f(0)? + f(1)?).to_bits(),
            "v_sub_f32" => (f(0)? - f(1)?).to_bits(),
            "v_subrev_f32" => (f(1)? - f(0)?).to_bits(),
            "v_mul_f32" => (f(0)? * f(1)?).to_bits(),
            "v_fma_f32" => f(0)?.mul_add(f(1)?, f(2)?).to_bits(),
            "v_cubeid_f32" | "v_cubesc_f32" | "v_cubetc_f32" | "v_cubema_f32" => cube(name, f(0)?, f(1)?, f(2)?).to_bits(),
            "v_mad_f32" => (f(0)? * f(1)? + f(2)?).to_bits(),
            "v_fmac_f32" | "v_mac_f32" => {
                let d = self.input(self.v[l][usize::from(v.vdst)]);
                if name == "v_fmac_f32" { f(0)?.mul_add(f(1)?, d) } else { f(0)? * f(1)? + d }.to_bits()
            }
            "v_madmk_f32" => (f(0)? * k()? + f(1)?).to_bits(),
            "v_madak_f32" => (f(0)? * f(1)? + k()?).to_bits(),
            "v_fmamk_f32" => f(0)?.mul_add(k()?, f(1)?).to_bits(),
            "v_fmaak_f32" => f(0)?.mul_add(f(1)?, k()?).to_bits(),
            "v_min_f32" => f(0)?.min(f(1)?).to_bits(),
            "v_max_f32" => f(0)?.max(f(1)?).to_bits(),
            "v_min3_f32" => f(0)?.min(f(1)?).min(f(2)?).to_bits(),
            "v_max3_f32" => f(0)?.max(f(1)?).max(f(2)?).to_bits(),
            "v_med3_f32" => med3(f(0)?, f(1)?, f(2)?).to_bits(),
            "v_floor_f32" => f(0)?.floor().to_bits(),
            "v_ceil_f32" => f(0)?.ceil().to_bits(),
            "v_trunc_f32" => f(0)?.trunc().to_bits(),
            "v_rndne_f32" => f(0)?.round_ties_even().to_bits(),
            "v_fract_f32" => {
                let x = f(0)?;
                (x - x.floor()).min(f32::from_bits(0x3F7F_FFFF)).to_bits()
            }
            "v_ldexp_f32" => ((f64::from(f(0)?) * 2f64.powi(u(1)? as i32)) as f32).to_bits(),
            "v_cvt_f32_i32" => (u(0)? as i32 as f32).to_bits(),
            "v_cvt_f32_u32" => (u(0)? as f32).to_bits(),
            "v_cvt_i32_f32" => f(0)? as i32 as u32,
            "v_cvt_u32_f32" => f(0)? as u32,
            "v_cvt_pknorm_i16_f32" | "v_cvt_pknorm_u16_f32" => {
                let signed = name == "v_cvt_pknorm_i16_f32";
                (hf::norm(f(0)?, signed) as u32 & 0xFFFF) | (hf::norm(f(1)?, signed) as u32 & 0xFFFF) << 16
            }
            "v_cvt_pk_u16_u32" => u(0)?.min(0xFFFF) | u(1)?.min(0xFFFF) << 16,
            "v_cvt_pk_i16_i32" => {
                let s = |x: u32| (x as i32).clamp(-0x8000, 0x7FFF) as u32 & 0xFFFF;
                s(u(0)?) | s(u(1)?) << 16
            }
            "v_cvt_flr_i32_f32" => f(0)?.floor() as i32 as u32,
            "v_cvt_rpi_i32_f32" => (f(0)? + 0.5).floor() as i32 as u32,
            "v_cvt_f32_ubyte0" | "v_cvt_f32_ubyte1" | "v_cvt_f32_ubyte2" | "v_cvt_f32_ubyte3" => {
                let byte = u32::from(name.as_bytes()[name.len() - 1] - b'0');
                (((u(0)? >> (8 * byte)) & 0xFF) as f32).to_bits()
            }
            _ => return err(missing(name)),
        };
        Ok((Some(r), false))
    }
}

/// Every bit of a quad (four bits) of which any is set.
fn whole_quads(m: u64) -> u64 {
    (0..16).filter(|q| (m >> (4 * q)) & 0xF != 0).fold(0, |r, q| r | 0xF << (4 * q))
}

/// A float compare by its condition, `None` for one there isn't.
fn float_compare(cond: &str, a: f32, b: f32) -> Option<bool> {
    let un = a.is_nan() || b.is_nan();
    Some(match cond {
        "f" => false,
        "lt" => a < b,
        "eq" => a == b,
        "le" => a <= b,
        "gt" => a > b,
        "lg" => !un && a != b,
        "ge" => a >= b,
        "o" => !un,
        "u" => un,
        "nge" => un || a < b,
        "nlg" => un || a == b,
        "ngt" => un || a <= b,
        "nle" => un || a > b,
        "neq" => un || a != b,
        "nlt" => un || a >= b,
        "tru" => true,
        _ => return None,
    })
}

/// The f16 operations, which read halves as the translator's `f16.rs` takes them.
fn float16(name: &str) -> bool {
    name.contains("f16")
        && !name.starts_with("v_cmp")
        && !name.contains("pkrtz")
        && !name.starts_with("v_pk_")
        && !name.contains("mix")
        && !name.starts_with("v_dot")
        && !name.starts_with("v_interp")
        && name != "v_div_fixup_f16"
}

/// The 16-bit integer operations: their sources are halves, zero- or sign-extended.
fn integer16(name: &str) -> bool {
    let compare = name.starts_with("v_cmp") && (name.ends_with("_u16") || name.ends_with("_i16"));
    let ops = [
        "add_nc_u16",
        "add_nc_i16",
        "sub_nc_u16",
        "sub_nc_i16",
        "mul_lo_u16",
        "lshlrev_b16",
        "lshrrev_b16",
        "ashrrev_i16",
        "max_u16",
        "max_i16",
        "min_u16",
        "min_i16",
        "max3_u16",
        "max3_i16",
        "min3_u16",
        "min3_i16",
        "med3_u16",
        "med3_i16",
        "mad_u16",
        "mad_i16",
        "mad_u32_u16",
        "mad_i32_i16",
    ];
    compare || name.strip_prefix("v_").is_some_and(|n| ops.contains(&n))
}

#[cfg(test)]
mod tests {
    use super::{bfe, buffer_format, convert, dot, halves, pack, swizzle_source};

    #[test]
    fn swizzles_read_the_lanes_the_isas_examples_show() {
        let out = |offset: u32| -> Vec<usize> { (0..32).map(|i| swizzle_source(offset, i) + 1).collect() };
        let fft0 = [
            1, 0x11, 9, 0x19, 5, 0x15, 0xd, 0x1d, 3, 0x13, 0xb, 0x1b, 7, 0x17, 0xf, 0x1f, 2, 0x12, 0xa, 0x1a, 6, 0x16, 0xe, 0x1e, 4, 0x14,
            0xc, 0x1c, 8, 0x18, 0x10, 0x20,
        ];
        assert_eq!(out(0xE000), fft0);
        let fft16 = [
            1, 9, 5, 0xd, 3, 0xb, 7, 0xf, 2, 0xa, 6, 0xe, 4, 0xc, 8, 0x10, 0x11, 0x19, 0x15, 0x1d, 0x13, 0x1b, 0x17, 0x1f, 0x12, 0x1a,
            0x16, 0x1e, 0x14, 0x1c, 0x18, 0x20,
        ];
        assert_eq!(out(0xE010), fft16);
        assert_eq!(out(0xE01F), (1..=32).collect::<Vec<_>>(), "no swizzle");
        assert_eq!(out(0xC000 | 1 << 5), (2..=32).chain([1]).collect::<Vec<_>>(), "rotate left by 1");
        assert_eq!(out(0xC400 | 1 << 5), [32].into_iter().chain(1..=31).collect::<Vec<_>>(), "rotate right by 1");
        assert_eq!(swizzle_source(0x8000 | 0b00_01_10_11, 6), 5, "lane 2 of its quad reads selector 1");
        assert_eq!(swizzle_source(0x10 << 10 | 0x1F, 3), 19, "SWAPX16");
        assert_eq!(swizzle_source(5 << 5 | 0x18, 13), 13, "BCASTX8 of lane 5 of each 8");
        assert_eq!(swizzle_source(0x1F << 10 | 0x1F, 33), 62, "REVERSEX32 in the upper 32");
    }

    #[test]
    fn dot_products_sum_their_elements_products_as_rdna2_says() {
        let (a, b) = (0x80FF_7F01, 0x7F80_01FF);
        assert_eq!(dot(a, b, 5, 8, true) as i32, -1 + 127 + 128 - 128 * 127 + 5, "bytes 1, 127, -1, -128 by -1, 1, -128, 127");
        assert_eq!(dot(a, b, 5, 8, false), 255 + 127 + 255 * 128 + 128 * 127 + 5, "the same bytes unsigned");
        assert_eq!(dot(0xFFFF_0002, 0x0003_0004, 0, 16, true), 5);
        assert_eq!(dot(0xF000_0001, 0x1000_0001, 0, 4, true), 0);
        assert_eq!(dot(0xF000_0001, 0x1000_0001, 0, 4, false), 16);
        assert_eq!(dot(0x7F7F_7F7F, 0x7F7F_7F7F, u32::MAX - 1, 8, true), (4 * 127 * 127 - 2) as u32, "wrapping");
        assert_eq!(halves(0x1234_5678, false, true), 0x1234_5678);
        assert_eq!(halves(0x1234_5678, true, false), 0x5678_1234);
        assert_eq!(halves(0x1234_5678, true, true), 0x1234_1234);
        assert_eq!(halves(0x1234_5678, false, false), 0x5678_5678);
    }

    #[test]
    fn channels_convert_as_their_number_formats_say() {
        let f = |bits: u32| f32::from_bits(bits);
        assert_eq!(f(convert(255, 8, "unorm")), 1.0);
        assert_eq!(f(convert(0, 16, "unorm")), 0.0);
        assert_eq!(f(convert(0x80, 8, "snorm")), -1.0, "the most negative clamps to -1");
        assert_eq!(f(convert(0x81, 8, "snorm")), -1.0);
        assert_eq!(f(convert(0x7F, 8, "snorm")), 1.0);
        assert_eq!(f(convert(3, 2, "uscaled")), 3.0);
        assert_eq!(f(convert(2, 2, "sscaled")), -2.0);
        assert_eq!(convert(0xFF, 8, "sint"), u32::MAX);
        assert_eq!(f(convert(0x3C00, 16, "float")), 1.0);
        assert_eq!(f(convert(0xC000, 16, "float")), -2.0);
        assert_eq!(f(convert(0x0001, 16, "float")), 2f32.powi(-24), "a half denormal");
        assert_eq!(convert(0xFC00, 16, "float"), 0xFF80_0000, "-infinity");
        assert_eq!(f(convert(15 << 6, 11, "float")), 1.0);
        assert_eq!(f(convert(15 << 5 | 16, 10, "float")), 1.5);
        assert_eq!(convert(0xDEAD_BEEF, 32, "float"), 0xDEAD_BEEF);
    }

    #[test]
    fn channels_pack_as_their_number_formats_say() {
        let b = |x: f32| x.to_bits();
        assert_eq!(pack(b(0.5), 8, "unorm"), 128, "127.5 rounds to the even 128");
        assert_eq!(pack(b(1.5 / 255.0), 8, "unorm"), 2);
        assert_eq!(pack(b(-3.0), 8, "unorm"), 0);
        assert_eq!(pack(b(9.0), 16, "unorm"), 0xFFFF);
        assert_eq!(pack(0x7FC0_0000, 8, "unorm"), 0, "NaN");
        assert_eq!(pack(b(-1.5), 8, "snorm"), 0x81, "clamped to -1, not the most negative");
        assert_eq!(pack(b(-0.0), 10, "snorm"), 0);
        assert_eq!(pack(b(2.5), 8, "uscaled"), 2);
        assert_eq!(pack(b(-300.0), 8, "sscaled"), 0x80);
        assert_eq!(pack(b(70000.0), 16, "uscaled"), 0xFFFF);
        assert_eq!(pack(0x1234_5678, 8, "uint"), 0x78, "integers wrap");
        assert_eq!(pack(u32::MAX, 2, "sint"), 3);
        assert_eq!(pack(b(1.0), 16, "float"), 0x3C00);
        assert_eq!(pack(b(65520.0), 16, "float"), 0x7C00, "past the largest half");
        assert_eq!(pack(b(1.0), 11, "float"), 15 << 6);
        assert_eq!(pack(b(1.5), 10, "float"), 15 << 5 | 16);
        assert_eq!(pack(b(-2.0), 11, "float"), 0, "no sign");
        assert_eq!(pack(b(1e9), 10, "float"), 31 << 5);
        assert_eq!(pack(0x7FC0_0000, 11, "float"), 31 << 6 | 1 << 5);
        assert_eq!(pack(b(2f32.powi(-20)), 11, "float"), 1 << 0, "an 11-bit denormal");
        assert_eq!(pack(0xDEAD_BEEF, 32, "float"), 0xDEAD_BEEF);
    }

    /// Every channel value of every width and number format a format has but 32 bits packs back to its bits from what
    /// it unpacks to, but the SNORM value below -1 and NaNs without the quiet bit, which come back as others.
    #[test]
    fn packing_undoes_unpacking() {
        let pairs = [(8u32, "unorm"), (8, "snorm"), (8, "uscaled"), (8, "sscaled"), (8, "uint"), (8, "sint"), (2, "unorm"), (2, "sint")];
        let more = [(10, "unorm"), (10, "snorm"), (10, "sscaled"), (16, "unorm"), (16, "snorm"), (16, "uscaled"), (16, "sint")];
        let floats = [(16, "float"), (11, "float"), (10, "float")];
        for (w, number) in pairs.into_iter().chain(more).chain(floats) {
            for x in 0..1u32 << w {
                let m = if w == 16 { 10 } else { w.saturating_sub(5) };
                let quiet_nan = number == "float" && x >> m & 31 == 31 && x & ((1 << m) - 1) != 0 && x >> (m - 1) & 1 == 0;
                if quiet_nan || (number == "snorm" && x == 1 << (w - 1)) {
                    continue;
                }
                assert_eq!(pack(convert(x, w, number), w, number), x, "{w}-bit {number} {x:#x}");
            }
        }
    }

    #[test]
    fn formats_name_their_layouts_from_the_top_bits() {
        assert_eq!(buffer_format(36), Some((&[11, 11, 10][..], "float")), "10_11_11_FLOAT is R11G11B10");
        assert_eq!(buffer_format(50), Some((&[10, 10, 10, 2][..], "unorm")), "2_10_10_10_UNORM is R10G10B10A2");
        assert_eq!(buffer_format(77), Some((&[32, 32, 32, 32][..], "float")));
        assert_eq!((buffer_format(0), buffer_format(78)), (None, None));
    }

    #[test]
    fn signed_fields_past_the_top_take_the_sign_bit() {
        assert_eq!(bfe(0x8000_0000, 31, 2, true, 32) as u32, 0xFFFF_FFFF);
        assert_eq!(bfe(0x8000_0000, 31, 2, false, 32) as u32, 1);
        assert_eq!(bfe(0x8000_0000, 28, 4, true, 32) as u32, 0xFFFF_FFF8);
        assert_eq!(bfe(0x4000_0000, 30, 8, true, 32) as u32, 1);
        assert_eq!(bfe(0x8000_0000, 4, 40, true, 32) as u32, 0xF800_0000);
        assert_eq!(bfe(0x0000_00F0, 4, 4, true, 32) as u32, 0xFFFF_FFFF);
        assert_eq!(bfe(0x0000_00F0, 4, 4, false, 32) as u32, 0xF);
        assert_eq!(bfe(1 << 63, 63, 2, true, 64), u64::MAX);
        assert_eq!(bfe(1 << 63, 63, 2, false, 64), 1);
        assert_eq!(bfe(1 << 63, 60, 0x7F, true, 64), u64::MAX << 3);
        assert_eq!(bfe(0xABCD, 4, 8, false, 64), 0xBC);
    }
}
