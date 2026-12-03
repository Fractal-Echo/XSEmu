//! Random compute programs from the operations the translator and the [`super::reference`] both take, with known inputs.
//! [`lane_local`] keeps to what each lane computes alone (compares and selects, carries, branch-free masked regions,
//! scalar arithmetic), which runs as halves in wave64; [`any`] adds what reaches across lanes: EXEC skips, loops whose
//! trip count differs per lane, `v_cmpx`, lane reads and writes, `v_mbcnt` and masks used as data, which runs as pairs.
//!
//! Registers: `s0`-`s3` user data, `s4` the group id, `v0` the thread; integers in `v1`-`v8`, floats in `v9`-`v12`
//! (kept within ±65536, so nothing overflows and nothing is denormal), a scalar pool in `s5`-`s12` and `s[14:19]`
//! (scalar loads write it from two ranges of title memory and a V#, set up in `s[44:51]`), lane
//! masks in VCC, `s[20:21]` and `s[22:23]`; each region depth has its own saved EXEC (from `s[24:27]` by four), loop
//! counter (from `s40`) and loop VGPR (from `v13`).

use super::{Asm, Case};
use crate::container::Wave;
use crate::isa::Dpp;
use crate::isa::Fields;
use crate::isa::Operand::{self, *};

/// A small deterministic generator (SplitMix64).
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed)
    }

    pub fn word(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.word() % n as u64) as usize
    }

    pub fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.word() % 100 < percent
    }
}

const INTS: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
const FLOATS: [u8; 4] = [9, 10, 11, 12];
const SCALARS: [u8; 8] = [5, 6, 7, 8, 9, 10, 11, 12];
const PAIRS: [u8; 2] = [14, 16];
const MASKS: [u8; 2] = [20, 22];
const DEPTH: usize = 2;
/// The two ranges' addresses (`s[44:45]`, `s[46:47]`) and a V# over the first (`s[48:51]`).
const ADDRESSES: u8 = 44;
const VSHARP: u8 = 48;
/// Each thread's 16 bytes of the store range, as an offset into it (`v19`), the V# over the range (`s[52:55]`), whose
/// first two dwords are its address for global stores.
const STORE_SLOT: u8 = 19;
/// A VGPR the exports' valid mask is worked out in.
const SCRATCH: u8 = 30;
const STORE_VSHARP: u8 = 52;
/// Vector load addresses: an offset, an index and the offset after it (past the loop counters, `v13` and up).
const ADDRESS_VGPR: u8 = 16;

/// A program whose operations never reach across a wave64's halves.
pub fn lane_local(seed: u64, wave: Wave, threads: u32) -> Case {
    Gen::new(seed, wave, false).case(format!("lane-local-{}-{seed}", lanes(wave)), threads)
}

/// A program with operations that reach across lanes.
/// A [`lane_local`] program run by a pixel program over a row of `threads` pixels, its vector registers compared.
pub fn pixel(seed: u64, wave: Wave, threads: u32) -> Case {
    let mut g = Gen::new(seed, wave, false);
    g.exports = true;
    let mut case = g.case(format!("pixel-{}-{seed}", lanes(wave)), threads);
    case.pixel = Some(super::Pixels { input_addr: 1 << 15, ..Default::default() });
    case.groups = 1;
    let keep: Vec<bool> = case.dump.iter().map(|o| matches!(o, Vgpr(_))).collect();
    case.floats = case.floats.iter().zip(&keep).filter(|(_, k)| **k).map(|(f, _)| *f).collect();
    case.dump.retain(|o| matches!(o, Vgpr(_)));
    case
}

pub fn any(seed: u64, wave: Wave, threads: u32) -> Case {
    Gen::new(seed, wave, true).case(format!("any-{}-{seed}", lanes(wave)), threads)
}

fn lanes(wave: Wave) -> u32 {
    if wave == Wave::W64 { 64 } else { 32 }
}

struct Gen {
    r: Rng,
    a: Asm,
    wide: bool,
    cross: bool,
    /// Whether SCC holds a value every lane agrees on.
    scc: bool,
    /// Whether the program ends with a pixel program's exports.
    exports: bool,
}

const INT1: &[&str] = &["v_mov_b32", "v_not_b32", "v_bfrev_b32", "v_ffbl_b32", "v_ffbh_u32", "v_ffbh_i32"];
const INT2: &[&str] = &[
    "v_add_nc_u32",
    "v_sub_nc_u32",
    "v_subrev_nc_u32",
    "v_and_b32",
    "v_or_b32",
    "v_xor_b32",
    "v_xnor_b32",
    "v_lshlrev_b32",
    "v_lshrrev_b32",
    "v_ashrrev_i32",
    "v_min_u32",
    "v_max_u32",
    "v_min_i32",
    "v_max_i32",
    "v_mul_u32_u24",
    "v_mul_i32_i24",
    "v_mul_hi_u32_u24",
    "v_mul_hi_i32_i24",
    "v_mul_lo_u32",
    "v_mul_hi_u32",
    "v_mul_hi_i32",
    "v_bfm_b32",
    "v_bcnt_u32_b32",
];
const INT3: &[&str] = &[
    "v_add3_u32",
    "v_xor3_b32",
    "v_or3_b32",
    "v_and_or_b32",
    "v_lshl_or_b32",
    "v_lshl_add_u32",
    "v_add_lshl_u32",
    "v_xad_u32",
    "v_bfe_u32",
    "v_bfe_i32",
    "v_bfi_b32",
    "v_alignbit_b32",
    "v_alignbyte_b32",
    "v_min3_u32",
    "v_max3_u32",
    "v_med3_u32",
    "v_min3_i32",
    "v_max3_i32",
    "v_med3_i32",
    "v_sad_u32",
    "v_mad_u32_u24",
    "v_mad_i32_i24",
    "v_perm_b32",
];
const FLOAT1: &[&str] = &["v_floor_f32", "v_ceil_f32", "v_trunc_f32", "v_rndne_f32", "v_fract_f32"];
const FLOAT2: &[&str] = &["v_add_f32", "v_sub_f32", "v_subrev_f32", "v_mul_f32", "v_min_f32", "v_max_f32"];
const FLOAT3: &[&str] = &["v_min3_f32", "v_max3_f32", "v_med3_f32", "v_cubeid_f32", "v_cubesc_f32", "v_cubetc_f32", "v_cubema_f32"];
const TO_INT: &[&str] = &["v_cvt_i32_f32", "v_cvt_u32_f32", "v_cvt_flr_i32_f32", "v_cvt_rpi_i32_f32"];
const TO_FLOAT: &[&str] =
    &["v_cvt_f32_i32", "v_cvt_f32_u32", "v_cvt_f32_ubyte0", "v_cvt_f32_ubyte1", "v_cvt_f32_ubyte2", "v_cvt_f32_ubyte3"];
const CMP_INT: &[&str] = &["lt", "le", "gt", "ge", "eq", "ne"];
const CMP_FLOAT: &[&str] = &["lt", "le", "gt", "ge", "eq", "lg", "neq", "nlt", "nge", "o", "u"];
const SOP2: &[&str] = &[
    "s_add_u32",
    "s_sub_u32",
    "s_add_i32",
    "s_sub_i32",
    "s_min_i32",
    "s_min_u32",
    "s_max_i32",
    "s_max_u32",
    "s_and_b32",
    "s_or_b32",
    "s_xor_b32",
    "s_andn2_b32",
    "s_orn2_b32",
    "s_nand_b32",
    "s_nor_b32",
    "s_xnor_b32",
    "s_lshl_b32",
    "s_lshr_b32",
    "s_ashr_i32",
    "s_lshl1_add_u32",
    "s_lshl2_add_u32",
    "s_lshl3_add_u32",
    "s_lshl4_add_u32",
    "s_bfm_b32",
    "s_mul_i32",
    "s_mul_hi_u32",
    "s_mul_hi_i32",
    "s_bfe_u32",
    "s_bfe_i32",
    "s_absdiff_i32",
    "s_pack_ll_b32_b16",
    "s_pack_lh_b32_b16",
    "s_pack_hh_b32_b16",
];
const SOP2_SCC: &[&str] = &["s_addc_u32", "s_subb_u32", "s_cselect_b32"];
const SOP2_64: &[&str] = &[
    "s_and_b64",
    "s_or_b64",
    "s_xor_b64",
    "s_andn2_b64",
    "s_nor_b64",
    "s_lshl_b64",
    "s_lshr_b64",
    "s_ashr_i64",
    "s_bfe_u64",
    "s_bfe_i64",
    "s_bfm_b64",
];
const SOP1: &[&str] = &[
    "s_mov_b32",
    "s_not_b32",
    "s_wqm_b32",
    "s_brev_b32",
    "s_bcnt1_i32_b32",
    "s_bcnt0_i32_b32",
    "s_ff1_i32_b32",
    "s_flbit_i32_b32",
    "s_flbit_i32",
    "s_sext_i32_i8",
    "s_sext_i32_i16",
    "s_abs_i32",
];
const SOP1_64: &[&str] = &["s_ff0_i32_b64", "s_ff1_i32_b64", "s_flbit_i32_b64", "s_flbit_i32_i64", "s_bcnt1_i32_b64"];
const SOPC: &[&str] =
    &["eq_i32", "lg_i32", "gt_i32", "ge_i32", "lt_i32", "le_i32", "eq_u32", "lg_u32", "gt_u32", "ge_u32", "lt_u32", "le_u32"];

/// Whether a scalar operation of the pools writes SCC.
fn writes_scc(name: &str) -> bool {
    !matches!(
        name,
        "s_mul_i32"
            | "s_mul_hi_u32"
            | "s_mul_hi_i32"
            | "s_bfm_b32"
            | "s_bfm_b64"
            | "s_pack_ll_b32_b16"
            | "s_pack_lh_b32_b16"
            | "s_pack_hh_b32_b16"
            | "s_cselect_b32"
            | "s_mov_b32"
            | "s_brev_b32"
            | "s_ff1_i32_b32"
            | "s_flbit_i32_b32"
            | "s_flbit_i32"
            | "s_ff0_i32_b64"
            | "s_ff1_i32_b64"
            | "s_flbit_i32_b64"
            | "s_flbit_i32_i64"
            | "s_bitreplicate_b64_b32"
            | "s_sext_i32_i8"
            | "s_sext_i32_i16"
            | "s_movk_i32"
            | "s_mulk_i32"
    )
}

impl Gen {
    fn new(seed: u64, wave: Wave, cross: bool) -> Self {
        Gen { r: Rng::new(seed), a: Asm::new(), wide: wave == Wave::W64, cross, scc: false, exports: false }
    }

    fn case(mut self, name: String, threads: u32) -> Case {
        let user_data: Vec<u32> = (0..4).map(|_| self.r.word() as u32).collect();
        let memory: Vec<(u64, Vec<u8>)> = [(super::RANGE_PAGE, 256), (super::RANGE_4G, 64), (super::RANGE_STORE, 2 * threads * 16)]
            .into_iter()
            .map(|(at, n)| (at, (0..n).map(|_| self.r.word() as u8).collect()))
            .collect();
        self.init(threads);
        let n = 24 + self.r.below(24);
        for _ in 0..n {
            self.step(0);
        }
        if self.exports {
            self.export();
        }
        let mut dump: Vec<Operand> = INTS.iter().chain(&FLOATS).map(|&n| Vgpr(n)).collect();
        dump.extend(SCALARS.iter().map(|&n| Sgpr(n)));
        dump.extend((14..20).map(Sgpr));
        let floats = dump.iter().map(|o| matches!(o, Vgpr(9..=12))).collect();
        Case {
            name,
            pixel: None,
            code: self.a.finish(),
            wave: if self.wide { Wave::W64 } else { Wave::W32 },
            threads,
            groups: 2,
            user_data,
            dump,
            floats,
            memory,
            images: Vec::new(),
        }
    }

    /// Some float registers to `mrt0`, sometimes one to depth, then the valid mask: the pixels whose random integer
    /// register's low two bits aren't 0.
    fn export(&mut self) {
        let exp = |a: &mut Asm, target, enable, src: [u8; 4], last| {
            let e = crate::isa::Exp { enable, target, compr: false, done: last, valid_mask: last, src };
            a.inst(super::op("exp"), Fields::Exp(e));
        };
        let enable = 1 + self.r.below(15) as u8;
        exp(&mut self.a, 0, enable, FLOATS, false);
        if self.r.below(2) == 0 {
            exp(&mut self.a, 8, 1, [FLOATS[self.r.below(4)], 0, 0, 0], false);
        }
        let int = INTS[self.r.below(INTS.len())];
        self.a.v("v_and_b32", SCRATCH, &[Int(3), Vgpr(int)]);
        self.a.v("v_cmp_ne_u32", 0, &[Int(0), Vgpr(SCRATCH)]);
        let and = self.b("s_and");
        self.a.sop2(&and, ExecLo, ExecLo, VccLo);
        exp(&mut self.a, 9, 0, [0; 4], true);
    }

    fn lit(&mut self) -> Operand {
        Literal(self.r.word() as u32)
    }

    fn b(&self, stem: &str) -> String {
        format!("{stem}_{}", if self.wide { "b64" } else { "b32" })
    }

    fn init(&mut self, threads: u32) {
        self.a.v("v_mov_b32", STORE_SLOT, &[Sgpr(4)]);
        self.a.v("v_mul_lo_u32", STORE_SLOT, &[Vgpr(STORE_SLOT), Literal(threads)]);
        self.a.v("v_add_nc_u32", STORE_SLOT, &[Vgpr(STORE_SLOT), Vgpr(0)]);
        self.a.v("v_lshlrev_b32", STORE_SLOT, &[Int(4), Vgpr(STORE_SLOT)]);
        for (i, w) in [super::RANGE_STORE as u32, (super::RANGE_STORE >> 32) as u32, 2 * threads * 16, 3 << 28].into_iter().enumerate() {
            self.a.sop1("s_mov_b32", Sgpr(STORE_VSHARP + i as u8), Literal(w));
        }
        for &d in &INTS {
            let k = self.lit();
            self.a.v("v_xor_b32", d, &[k, Vgpr(0)]);
            let k = Literal(self.r.word() as u32 | 1);
            self.a.v("v_mul_lo_u32", d, &[Vgpr(d), k]);
        }
        for (i, &d) in FLOATS.iter().enumerate() {
            self.a.v("v_bfe_i32", 14, &[Vgpr(INTS[i]), Int(3), Int(13)]);
            self.a.v("v_cvt_f32_i32", d, &[Vgpr(14)]);
        }
        for (i, &d) in SCALARS.iter().enumerate() {
            let k = self.lit();
            self.a.sop2("s_xor_b32", Sgpr(d), k, Sgpr(i as u8 % 4));
        }
        self.a.sop2("s_add_u32", Sgpr(5), Sgpr(5), Sgpr(4));
        for (i, &p) in PAIRS.iter().enumerate() {
            self.a.sop1("s_mov_b32", Sgpr(p), Sgpr(SCALARS[2 * i]));
            self.a.sop1("s_mov_b32", Sgpr(p + 1), Sgpr(SCALARS[2 * i + 1]));
        }
        self.compare(Some(VccLo));
        for m in MASKS {
            self.compare(Some(Sgpr(m)));
        }
        for (i, at) in [super::RANGE_PAGE, super::RANGE_4G].into_iter().enumerate() {
            self.a.sop1("s_mov_b32", Sgpr(ADDRESSES + 2 * i as u8), Literal(at as u32));
            self.a.sop1("s_mov_b32", Sgpr(ADDRESSES + 2 * i as u8 + 1), Literal((at >> 32) as u32));
        }
        let stride = if self.r.chance(50) { 0 } else { 4 * (1 + self.r.below(4) as u32) };
        self.a.sop1("s_mov_b32", Sgpr(VSHARP), Literal(super::RANGE_PAGE as u32));
        self.a.sop1("s_mov_b32", Sgpr(VSHARP + 1), Literal((super::RANGE_PAGE >> 32) as u32 | stride << 16));
        self.a.sop1("s_mov_b32", Sgpr(VSHARP + 2), Literal(self.r.below(80) as u32));
        self.a.sop1("s_mov_b32", Sgpr(VSHARP + 3), Literal((self.r.below(4) as u32) << 28));
        self.a.sop1("s_mov_b32", Sgpr(18), Sgpr(5));
        self.a.sop1("s_mov_b32", Sgpr(19), Sgpr(6));
        self.a.sopc("s_cmp_lt_u32", Sgpr(5), Sgpr(6));
        self.scc = true;
    }

    /// A scalar load into the pools: from one of the two ranges or through the V#, at an offset that may leave them.
    fn load(&mut self) {
        let (name, dst) = match self.r.below(4) {
            0 => ("dword", self.scalar()),
            1 => ("dwordx2", self.r.pick(&[6, 8, 10, 14, 16, 18])),
            2 => ("dwordx4", self.r.pick(&[8, 12, 16])),
            _ => ("dwordx8", 8),
        };
        let offset = 4 * (self.r.below(80) as i32 - 4);
        let soffset = self.r.chance(20).then(|| Sgpr(self.scalar()));
        if self.r.chance(30) {
            self.a.smem(&format!("s_buffer_load_{name}"), dst, VSHARP, offset.max(0), soffset);
        } else {
            let base = ADDRESSES + 2 * self.r.below(2) as u8;
            self.a.smem(&format!("s_load_{name}"), dst, base, offset, soffset);
        }
    }

    /// A vector load into the integer pool: through the V#, by an index or an offset from a pool register, or from one
    /// of the two ranges at a pool register's offset.
    fn vector_load(&mut self) {
        let (name, d) = match self.r.below(3) {
            0 => ("dword", self.int()),
            1 => ("dwordx2", self.r.pick(&INTS[..7])),
            _ => ("dwordx4", self.r.pick(&INTS[..5])),
        };
        let x = self.int();
        self.a.v("v_and_b32", ADDRESS_VGPR, &[Literal(0x1FC), Vgpr(x)]);
        self.a.v("v_and_b32", ADDRESS_VGPR + 1, &[Int(31), Vgpr(x)]);
        if self.r.chance(60) {
            let (idxen, offen) = match self.r.below(3) {
                0 => (true, false),
                1 => (false, true),
                _ => (true, true),
            };
            let vaddr = if idxen { ADDRESS_VGPR + 1 } else { ADDRESS_VGPR };
            if idxen && offen {
                self.a.v("v_and_b32", ADDRESS_VGPR + 2, &[Int(12), Vgpr(x)]);
            }
            let soffset = if self.r.chance(30) { Sgpr(self.scalar()) } else { Null };
            let offset = 4 * self.r.below(8) as u16;
            self.a.buffer(&format!("buffer_load_{name}"), d, vaddr, VSHARP, soffset, offset, idxen, offen);
        } else {
            let base = ADDRESSES + 2 * self.r.below(2) as u8;
            let offset = 4 * (self.r.below(24) as i16 - 8);
            self.a.global(&format!("global_load_{name}"), d, 0, ADDRESS_VGPR, Some(Sgpr(base)), offset);
        }
    }

    /// A store or an atomic into the thread's own 16 bytes of the store range, so no order between threads shows.
    fn store(&mut self) {
        let slot = self.r.below(4) as u16;
        match self.r.below(6) {
            0 => {
                let d = self.int();
                self.a.buffer("buffer_store_dword", d, STORE_SLOT, STORE_VSHARP, Null, 4 * slot, false, true);
            }
            1 => {
                let d = self.r.pick(&INTS[..7]);
                self.a.buffer("buffer_store_dwordx2", d, STORE_SLOT, STORE_VSHARP, Null, 8 * (slot % 2), false, true);
            }
            2 => {
                let d = self.r.pick(&INTS[..5]);
                self.a.buffer("buffer_store_dwordx4", d, STORE_SLOT, STORE_VSHARP, Null, 0, false, true);
            }
            3 => {
                let (name, d) =
                    if self.r.chance(50) { ("global_store_dword", self.int()) } else { ("global_store_dwordx3", self.r.pick(&INTS[..6])) };
                let offset = if name.ends_with('3') { 4 * (slot % 2) } else { 4 * slot } as i16;
                self.a.global(name, 0, d, STORE_SLOT, Some(Sgpr(STORE_VSHARP)), offset);
            }
            _ => {
                let op = self.r.pick(&["add", "sub", "and", "or", "xor", "smin", "smax", "umin", "umax", "swap", "cmpswap"]);
                let d = if op == "cmpswap" { self.r.pick(&INTS[..7]) } else { self.int() };
                if self.r.chance(50) {
                    self.a.buffer(&format!("buffer_atomic_{op}"), d, STORE_SLOT, STORE_VSHARP, Null, 4 * slot, false, true);
                } else {
                    self.a.global(&format!("global_atomic_{op}"), d, d, STORE_SLOT, Some(Sgpr(STORE_VSHARP)), 4 * slot as i16);
                }
                if self.r.chance(70) {
                    self.a.glc();
                }
            }
        }
    }

    fn int(&mut self) -> u8 {
        self.r.pick(&INTS)
    }

    fn float(&mut self) -> u8 {
        self.r.pick(&FLOATS)
    }

    fn scalar(&mut self) -> u8 {
        self.r.pick(&SCALARS)
    }

    /// An integer source: a VGPR mostly, else a scalar, an inline constant or a literal.
    fn isrc(&mut self, literal: &mut bool) -> Operand {
        match self.r.below(10) {
            0..=5 => Vgpr(self.int()),
            6 | 7 => Sgpr(self.scalar()),
            8 => Int(self.r.below(81) as i8 - 16),
            _ if !*literal => {
                *literal = true;
                self.lit()
            }
            _ => Vgpr(self.int()),
        }
    }

    fn fsrc(&mut self, literal: &mut bool) -> Operand {
        match self.r.below(10) {
            0..=6 => Vgpr(self.float()),
            7 => Operand::from_code(240 + self.r.below(8) as u16, 0).unwrap_or(Int(1)),
            8 if !*literal => {
                *literal = true;
                Literal(((self.r.below(2001) as i32 - 1000) as f32 / 4.0).to_bits())
            }
            _ => Vgpr(self.float()),
        }
    }

    fn sources(&mut self, n: usize, float: bool) -> Vec<Operand> {
        let mut literal = false;
        (0..n).map(|_| if float { self.fsrc(&mut literal) } else { self.isrc(&mut literal) }).collect()
    }

    /// A vector operation: its own encoding with a VGPR as the second source when it has one, else VOP3.
    fn vector(&mut self, name: &str, d: u8, n: usize, float: bool) {
        let mut src = self.sources(n, float);
        let short = matches!(crate::testing::op(name).format(), crate::isa::Format::Vop1 | crate::isa::Format::Vop2);
        if short && self.r.chance(60) {
            if n == 2 {
                src[1] = Vgpr(if float { self.float() } else { self.int() });
            }
            self.a.v(name, d, &src);
        } else {
            let (neg, abs) = if float {
                (self.r.below(1 << n) as u8 & self.r.below(4) as u8, self.r.below(1 << n) as u8 & self.r.below(4) as u8)
            } else {
                (0, 0)
            };
            self.a.v3(name, d, None, &src, neg, abs);
        }
    }

    /// Keeps a float within ±65536.
    fn clamp(&mut self, d: u8) {
        self.a.v("v_max_f32", d, &[Literal((-65536.0f32).to_bits()), Vgpr(d)]);
        self.a.v("v_min_f32", d, &[Literal(65536.0f32.to_bits()), Vgpr(d)]);
    }

    /// A compare into `dst` (VCC in its own encoding, or VOP3's destination).
    fn compare(&mut self, dst: Option<Operand>) {
        let float = self.r.chance(30);
        let name = if float {
            format!("v_cmp_{}_f32", self.r.pick(CMP_FLOAT))
        } else {
            format!("v_cmp_{}_{}", self.r.pick(CMP_INT), if self.r.chance(50) { "u32" } else { "i32" })
        };
        let mut src = self.sources(2, float);
        match dst {
            Some(VccLo) if self.r.chance(50) => {
                src[1] = Vgpr(if float { self.float() } else { self.int() });
                self.a.v(&name, 0, &src);
            }
            _ => self.a.v3(&name, 0, dst.or(Some(VccLo)), &src, 0, 0),
        }
    }

    fn mask(&mut self) -> Operand {
        if self.r.chance(40) { VccLo } else { Sgpr(self.r.pick(&MASKS)) }
    }

    fn step(&mut self, depth: usize) {
        let kinds = if self.cross { 17 } else { 12 };
        match self.r.below(kinds) {
            0 | 1 => {
                let (name, d) = (self.r.pick(INT2), self.int());
                self.vector(name, d, 2, false);
            }
            2 => {
                let (name, d) = (self.r.pick(INT3), self.int());
                self.vector(name, d, 3, false);
            }
            3 => {
                let (name, d) = (self.r.pick(INT1), self.int());
                self.vector(name, d, 1, false);
            }
            4 => {
                let d = self.float();
                match self.r.below(3) {
                    0 => {
                        let name = self.r.pick(FLOAT1);
                        self.vector(name, d, 1, true);
                    }
                    1 => {
                        let name = self.r.pick(FLOAT2);
                        self.vector(name, d, 2, true);
                    }
                    _ => {
                        let name = self.r.pick(FLOAT3);
                        self.vector(name, d, 3, true);
                    }
                }
                self.clamp(d);
            }
            5 => {
                if self.r.chance(50) {
                    let (name, d, s) = (self.r.pick(TO_INT), self.int(), self.float());
                    self.a.v(name, d, &[Vgpr(s)]);
                } else {
                    let (name, d, s) = (self.r.pick(TO_FLOAT), self.float(), self.int());
                    self.a.v(name, d, &[Vgpr(s)]);
                    self.clamp(d);
                }
            }
            6 => {
                let m = self.mask();
                self.compare(Some(m));
                let d = self.int();
                let (a, b) = (self.isrc(&mut true), self.int());
                if m == VccLo && self.r.chance(50) {
                    self.a.v("v_cndmask_b32", d, &[a, Vgpr(b), VccLo]);
                } else {
                    self.a.v3("v_cndmask_b32", d, None, &[a, Vgpr(b), m], 0, 0);
                }
            }
            7 => {
                let (d, e) = (self.int(), self.int());
                let src = self.sources(2, false);
                self.a.v3(self.r.pick(&["v_add_co_u32", "v_sub_co_u32", "v_subrev_co_u32"]), d, Some(VccLo), &src, 0, 0);
                let name = self.r.pick(&["v_add_co_ci_u32", "v_sub_co_ci_u32", "v_subrev_co_ci_u32"]);
                let a = self.isrc(&mut false);
                let b = self.int();
                self.a.v(name, e, &[a, Vgpr(b)]);
            }
            8 => self.scalar_op(),
            9 => match self.r.below(3) {
                0 => self.load(),
                1 => self.vector_load(),
                _ => self.store(),
            },
            10 | 11 if depth < DEPTH => self.region(depth),
            12 if depth < DEPTH => self.region(depth),
            13 => self.lane_op(),
            14 => self.mask_data(),
            15 => self.cmpx(depth),
            16 => self.dpp(),
            _ => {
                let (name, d) = (self.r.pick(INT2), self.int());
                self.vector(name, d, 2, false);
            }
        }
    }

    /// An integer VOP1 or VOP2 operation with a random DPP16 control and masks, or DPP8 selectors.
    fn dpp(&mut self) {
        let vop = |n: &&str| matches!(super::op(n).format(), crate::isa::Format::Vop1 | crate::isa::Format::Vop2);
        let names: Vec<&str> = INT1.iter().chain(INT2).copied().filter(vop).collect();
        let name = self.r.pick(&names);
        let one = super::op(name).format() == crate::isa::Format::Vop1;
        let (d, a, b) = (self.int(), self.int(), self.int());
        let fetch_inactive = self.r.chance(30);
        let dpp = if self.r.chance(25) {
            Dpp::Lanes { selectors: self.r.word() as u32 & 0xFF_FFFF, fetch_inactive }
        } else {
            let n = 1 + self.r.below(15) as u16;
            let ctrl = match self.r.below(8) {
                0 => self.r.below(256) as u16,
                1 => 0x100 | n,
                2 => 0x110 | n,
                3 => 0x120 | n,
                4 => 0x140 | self.r.below(2) as u16,
                5 => 0x150 | self.r.below(16) as u16,
                _ => 0x160 | self.r.below(16) as u16,
            };
            let mut mask = || if self.r.chance(60) { 0xF } else { self.r.below(16) as u8 };
            let (row_mask, bank_mask) = (mask(), mask());
            Dpp::Row { ctrl, fetch_inactive, bound_ctrl: self.r.chance(50), bank_mask, row_mask }
        };
        let src = if one { vec![Vgpr(a)] } else { vec![Vgpr(a), Vgpr(b)] };
        self.a.dpp(name, d, &src, dpp);
    }

    fn scalar_op(&mut self) {
        let d = Sgpr(self.scalar());
        let a = if self.r.chance(70) { Sgpr(self.scalar()) } else { self.lit() };
        let b = if self.r.chance(70) { Sgpr(self.scalar()) } else { Int(self.r.below(81) as i8 - 16) };
        match self.r.below(6) {
            0 | 1 => {
                let name = self.r.pick(SOP2);
                self.a.sop2(name, d, a, b);
                self.scc |= writes_scc(name);
            }
            2 if self.scc => {
                let name = self.r.pick(SOP2_SCC);
                self.a.sop2(name, d, a, b);
            }
            2 | 3 => {
                let name = self.r.pick(SOP1);
                self.a.sop1(name, d, a);
                self.scc |= writes_scc(name);
            }
            4 if self.r.chance(30) => {
                let name = self.r.pick(SOP1_64);
                let src = if self.r.chance(80) { Sgpr(self.r.pick(&PAIRS)) } else { a };
                self.a.sop1(name, d, src);
                self.scc |= writes_scc(name);
            }
            4 if self.r.chance(15) => self.a.sop1("s_bitreplicate_b64_b32", Sgpr(self.r.pick(&PAIRS)), a),
            4 => {
                let name = self.r.pick(SOP2_64);
                let (pd, pa) = (Sgpr(self.r.pick(&PAIRS)), Sgpr(self.r.pick(&PAIRS)));
                let pb = if name.contains("sh") || name.contains("bf") { b } else { Sgpr(self.r.pick(&PAIRS)) };
                let pa = if name == "s_bfm_b64" { a } else { pa };
                self.a.sop2(name, pd, pa, pb);
                self.scc |= writes_scc(name);
            }
            _ => match self.r.below(3) {
                0 => {
                    let name = format!("s_cmp_{}", self.r.pick(SOPC));
                    self.a.sopc(&name, a, b);
                    self.scc = true;
                }
                1 => {
                    let name = self.r.pick(&["s_movk_i32", "s_addk_i32", "s_mulk_i32"]);
                    self.a.sopk(name, d, self.r.word() as u16);
                    self.scc |= writes_scc(name);
                }
                _ if self.scc => self.a.sopk("s_cmovk_i32", d, self.r.word() as u16),
                _ => self.a.sopk("s_movk_i32", d, self.r.word() as u16),
            },
        }
    }

    /// A masked region at `depth`: an if, an if-else or (across lanes only) a loop whose trip count differs per lane.
    fn region(&mut self, depth: usize) {
        let save = Sgpr(24 + 4 * depth as u8);
        let n = 1 + self.r.below(5);
        let kind = self.r.below(if self.cross { 4 } else { 2 });
        match kind {
            // If, and if-else; across lanes, each skipped when no lane takes it.
            0 | 1 => {
                self.compare(Some(VccLo));
                self.a.sop1(&self.b("s_and_saveexec"), save, VccLo);
                self.scc = self.cross;
                let skip = self.a.label();
                if self.cross {
                    self.a.branch("s_cbranch_execz", skip);
                }
                for _ in 0..n {
                    self.step(depth + 1);
                }
                self.a.place(skip);
                if kind == 1 {
                    self.a.sop2(&self.b("s_andn2"), ExecLo, save, ExecLo);
                    self.scc = self.cross;
                    let end = self.a.label();
                    if self.cross {
                        self.a.branch("s_cbranch_execz", end);
                    }
                    for _ in 0..n {
                        self.step(depth + 1);
                    }
                    self.a.place(end);
                }
                self.a.sop1(&self.b("s_mov"), ExecLo, save);
            }
            // A loop each lane runs 1 to 8 times.
            2 => {
                let counter = 13 + depth as u8;
                let x = self.int();
                self.a.sop1(&self.b("s_mov"), save, ExecLo);
                self.a.v("v_and_b32", counter, &[Int(7), Vgpr(x)]);
                self.a.v("v_add_nc_u32", counter, &[Int(1), Vgpr(counter)]);
                let top = self.a.label();
                self.a.place(top);
                for _ in 0..n {
                    self.step(depth + 1);
                }
                self.a.v("v_subrev_nc_u32", counter, &[Int(1), Vgpr(counter)]);
                self.a.v("v_cmp_ne_u32", 0, &[Int(0), Vgpr(counter)]);
                self.a.sop2(&self.b("s_and"), ExecLo, ExecLo, VccLo);
                self.a.branch("s_cbranch_execnz", top);
                self.a.sop1(&self.b("s_mov"), ExecLo, save);
            }
            // A loop the whole wave runs 1 to 3 times.
            _ => {
                let counter = Sgpr(40 + depth as u8);
                self.a.sopk("s_movk_i32", counter, 1 + self.r.below(3) as u16);
                let top = self.a.label();
                self.a.place(top);
                for _ in 0..n {
                    self.step(depth + 1);
                }
                self.a.sop2("s_add_i32", counter, counter, Int(-1));
                self.a.sopc("s_cmp_lg_u32", counter, Int(0));
                self.a.branch("s_cbranch_scc1", top);
            }
        }
        self.scc = self.cross;
    }

    fn lane_op(&mut self) {
        let (d, x) = (self.scalar(), self.int());
        match self.r.below(4) {
            0 => self.a.v("v_readfirstlane_b32", d, &[Vgpr(x)]),
            1 => {
                let lane = if self.r.chance(50) { Int(self.r.below(64) as i8) } else { Sgpr(self.scalar()) };
                self.a.v("v_readlane_b32", d, &[Vgpr(x), lane]);
            }
            2 => {
                let lane = if self.r.chance(50) { Int(self.r.below(64) as i8) } else { Sgpr(self.scalar()) };
                self.a.v("v_writelane_b32", x, &[Sgpr(d), lane]);
            }
            _ => {
                let m = self.mask();
                let lo = self.isrc(&mut true);
                let lo = if self.r.chance(50) { m } else { lo };
                let add = self.int();
                self.a.v("v_mbcnt_lo_u32_b32", x, &[lo, Vgpr(add)]);
                if self.wide {
                    let hi = if lo == VccLo {
                        VccHi
                    } else if let Sgpr(n) = lo {
                        Sgpr(n + 1)
                    } else {
                        lo
                    };
                    self.a.v("v_mbcnt_hi_u32_b32", x, &[hi, Vgpr(x)]);
                }
            }
        }
    }

    /// A lane mask used as scalar data: counted, combined, tested.
    fn mask_data(&mut self) {
        let m = self.mask();
        let d = Sgpr(self.scalar());
        match self.r.below(4) {
            0 => self.a.sop1(if self.wide { "s_bcnt1_i32_b64" } else { "s_bcnt1_i32_b32" }, d, m),
            1 => {
                let other = self.mask();
                let dst = Sgpr(self.r.pick(&MASKS));
                let stem = self.r.pick(&["s_and", "s_or", "s_xor", "s_andn2"]);
                let name = self.b(stem);
                self.a.sop2(&name, dst, m, other);
            }
            2 if self.wide => {
                let name = self.r.pick(&["s_ff1_i32_b64", "s_ff0_i32_b64", "s_flbit_i32_b64", "s_flbit_i32_i64"]);
                self.a.sop1(name, d, m);
            }
            _ => self.a.sop1("s_ff1_i32_b32", d, if let Sgpr(n) = m { Sgpr(n + u8::from(self.r.chance(50) && self.wide)) } else { m }),
        }
        self.scc = true;
    }

    /// `v_cmpx`: a compare that writes EXEC, its region, then EXEC back.
    fn cmpx(&mut self, depth: usize) {
        let save = Sgpr(26 + 4 * depth as u8);
        self.a.sop1(&self.b("s_mov"), save, ExecLo);
        let name = format!("v_cmpx_{}_{}", self.r.pick(CMP_INT), if self.r.chance(50) { "u32" } else { "i32" });
        let src = [self.isrc(&mut true), Vgpr(self.int())];
        if self.r.chance(50) {
            self.a.v(&name, 0, &src);
        } else {
            self.a.v3(&name, 0, None, &src, 0, 0);
        }
        for _ in 0..1 + self.r.below(3) {
            self.step(depth + 1);
        }
        self.a.sop1(&self.b("s_mov"), ExecLo, save);
    }
}
