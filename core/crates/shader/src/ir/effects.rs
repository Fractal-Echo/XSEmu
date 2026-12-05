//! What each instruction reads and writes, in 32-bit register slots: the scalar file (SGPRs, VCC, trap temporaries,
//! M0, EXEC, by their operand codes), the vector file, SCC, and LDS and memory as wholes. A lane mask is one slot on a
//! wave32 program and two on a wave64 one.
//!
//! Widths come from the operation's name: a `_b64`/`_u64`/`_i64`/`_f64` operand takes two slots, `_dwordx4` four,
//! and so on, with the exceptions written out where an operation mixes widths.

use crate::container::Wave;
use crate::isa::{Fields, Format, Inst, Op, Operand, Valu, ValuEnc};

/// A 32-bit register slot, or a state the emitter tracks as a whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Reg {
    /// The scalar file by operand code: 0-105 SGPRs, 106-107 VCC, 108-123 trap temporaries, 124 M0, 126-127 EXEC.
    S(u8),
    V(u8),
    Scc,
    /// Local data share.
    Lds,
    /// Memory through any address.
    Memory,
}

pub const VCC: u8 = 106;
pub const M0: u8 = 124;
pub const EXEC: u8 = 126;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Effects {
    pub reads: Vec<Reg>,
    pub writes: Vec<Reg>,
    /// Reads or writes registers by an index in M0 or a VGPR (`s_movrel*`, `v_movrel*`): the emitter keeps the files
    /// such a program indexes in memory.
    pub indexed: bool,
}

impl Effects {
    fn read(&mut self, r: Reg) {
        if !self.reads.contains(&r) {
            self.reads.push(r);
        }
    }

    fn write(&mut self, r: Reg) {
        if !self.writes.contains(&r) {
            self.writes.push(r);
        }
    }

    /// `n` slots of an operand from its first. Constants and literals read nothing; null writes nothing.
    fn operand(&mut self, o: Operand, n: u8, write: bool) {
        let first = match o {
            Operand::Vgpr(v) => Reg::V(v),
            Operand::Scc => Reg::Scc,
            Operand::Vccz => Reg::S(VCC),
            Operand::Execz => Reg::S(EXEC),
            Operand::Null => return,
            o => match o.code() {
                c @ 0..=127 => Reg::S(c as u8),
                _ => return,
            },
        };
        for i in 0..n {
            let r = match first {
                Reg::V(v) => Reg::V(v.wrapping_add(i)),
                Reg::S(s) => Reg::S(s.wrapping_add(i)),
                r => r,
            };
            if write { self.write(r) } else { self.read(r) }
        }
    }

    fn vgprs(&mut self, first: u8, n: u8, write: bool) {
        self.operand(Operand::Vgpr(first), n, write);
    }

    fn sgprs(&mut self, first: u8, n: u8, write: bool) {
        for i in 0..n {
            let r = Reg::S(first.wrapping_add(i));
            if write { self.write(r) } else { self.read(r) }
        }
    }

    fn exec(&mut self, wave: Wave, write: bool) {
        self.sgprs(EXEC, mask(wave), write);
    }
}

/// Slots of a lane mask.
pub fn mask(wave: Wave) -> u8 {
    match wave {
        Wave::W32 => 1,
        Wave::W64 => 2,
    }
}

/// Slots of a value of this type suffix.
fn slots(ty: &str) -> u8 {
    match ty {
        "b64" | "u64" | "i64" | "f64" => 2,
        _ => 1,
    }
}

/// The type suffixes of a mnemonic: `v_cvt_f32_f64` gives `["f32", "f64"]`, the destination's first.
fn types(name: &str) -> Vec<&str> {
    name.split('_')
        .filter(|p| p.len() >= 2 && matches!(p.as_bytes()[0], b'b' | b'u' | b'i' | b'f') && p[1..].chars().all(|c| c.is_ascii_digit()))
        .collect()
}

/// Dwords a memory operation moves, from its name (`dwordx4`, `b128`, `format_xyz`, `short_d16`...).
fn dwords(name: &str) -> u8 {
    if let Some(i) = name.find("dwordx") {
        return name[i + 6..].split('_').next().and_then(|n| n.parse().ok()).unwrap_or(1);
    }
    for (pat, n) in [("b128", 4), ("b96", 3), ("_b64", 2), ("_u64", 2), ("_i64", 2), ("_f64", 2), ("x2", 2)] {
        if name.contains(pat) {
            return n;
        }
    }
    if let Some(i) = name.find("format_") {
        let rest = &name[i + 7..];
        let d16 = rest.starts_with("d16_");
        let chans = rest.trim_start_matches("d16_").trim_start_matches("hi_").len() as u8;
        return if d16 { chans.div_ceil(2) } else { chans };
    }
    1
}

/// What `inst` reads and writes in a program of this wave size.
pub fn effects(inst: &Inst, wave: Wave) -> Effects {
    let mut e = Effects::default();
    let op = inst.op;
    let name = op.name();
    let ty = types(name);
    let w = |i: usize| ty.get(i).or(ty.first()).map_or(1, |t| slots(t));
    match &inst.fields {
        Fields::Sop2 { sdst, src0, src1 } => {
            let (d, a, b) = match op {
                Op::SLshlB64 | Op::SLshrB64 | Op::SAshrI64 | Op::SBfeU64 | Op::SBfeI64 => (2, 2, 1),
                Op::SBfmB64 => (2, 1, 1),
                _ => (w(0), w(0), w(0)),
            };
            e.operand(*src0, a, false);
            e.operand(*src1, b, false);
            e.operand(*sdst, d, true);
            if matches!(op, Op::SAddcU32 | Op::SSubbU32 | Op::SCselectB32 | Op::SCselectB64) {
                e.read(Reg::Scc);
            }
            if !matches!(op, Op::SCselectB32 | Op::SCselectB64 | Op::SBfmB32 | Op::SBfmB64 | Op::SMulI32 | Op::SMulHiU32 | Op::SMulHiI32)
                && !name.starts_with("s_pack_")
            {
                e.write(Reg::Scc);
            }
        }
        Fields::Sopk { sdst, .. } => match op {
            Op::SMovkI32 | Op::SGetregB32 | Op::SVersion => e.operand(*sdst, 1, true),
            Op::SCmovkI32 => {
                e.read(Reg::Scc);
                e.operand(*sdst, 1, false);
                e.operand(*sdst, 1, true);
            }
            Op::SAddkI32 | Op::SMulkI32 => {
                e.operand(*sdst, 1, false);
                e.operand(*sdst, 1, true);
                if op == Op::SAddkI32 {
                    e.write(Reg::Scc);
                }
            }
            Op::SCallB64 => e.operand(*sdst, 2, true),
            _ if name.starts_with("s_cmpk_") => {
                e.operand(*sdst, 1, false);
                e.write(Reg::Scc);
            }
            _ => e.operand(*sdst, 1, false),
        },
        Fields::Sop1 { sdst, src0 } => sop1(&mut e, op, *sdst, *src0, wave),
        Fields::Sopc { src0, src1 } => {
            let (a, b) = match op {
                Op::SBitcmp0B64 | Op::SBitcmp1B64 => (2, 1),
                _ => (w(0), w(0)),
            };
            e.operand(*src0, a, false);
            e.operand(*src1, b, false);
            e.write(Reg::Scc);
        }
        Fields::Sopp { .. } => match op {
            Op::SCbranchScc0 | Op::SCbranchScc1 => e.read(Reg::Scc),
            Op::SCbranchVccz | Op::SCbranchVccnz => e.sgprs(VCC, mask(wave), false),
            Op::SCbranchExecz | Op::SCbranchExecnz => e.exec(wave, false),
            Op::SSendmsg | Op::SSendmsghalt => e.sgprs(M0, 1, false),
            Op::SBarrier => e.read(Reg::Lds),
            _ => {}
        },
        Fields::Smem(s) => {
            let buffer = name.starts_with("s_buffer_");
            e.sgprs(s.sbase, if buffer { 4 } else { 2 }, false);
            if let Some(o) = s.soffset {
                e.operand(o, 1, false);
            }
            let n = dwords(name);
            match op {
                Op::SMemtime | Op::SMemrealtime => e.sgprs(s.sdata, 2, true),
                Op::SDcacheInv | Op::SGl1Inv | Op::SDcacheWb => e.write(Reg::Memory),
                _ if name.contains("_store_") => {
                    e.sgprs(s.sdata, n, false);
                    e.write(Reg::Memory);
                }
                _ if name.starts_with("s_atomic_") || name.starts_with("s_buffer_atomic_") => {
                    let data = if name.contains("cmpswap") { 2 * n } else { n };
                    e.sgprs(s.sdata, data, false);
                    e.read(Reg::Memory);
                    e.write(Reg::Memory);
                    if s.glc {
                        e.sgprs(s.sdata, n, true);
                    }
                }
                _ => {
                    e.read(Reg::Memory);
                    e.sgprs(s.sdata, n, true);
                }
            }
        }
        Fields::Valu(v) => valu(&mut e, op, v, wave),
        Fields::Vintrp { vdst, vsrc, .. } => {
            if op != Op::VInterpMovF32 {
                e.vgprs(*vsrc, 1, false);
            }
            if op == Op::VInterpP2F32 {
                e.vgprs(*vdst, 1, false);
            }
            e.sgprs(M0, 1, false);
            e.exec(wave, false);
            e.vgprs(*vdst, 1, true);
        }
        Fields::Ds(d) => ds(&mut e, op, d, wave),
        Fields::Buf(b) => {
            e.sgprs(b.srsrc, 4, false);
            e.operand(b.soffset, 1, false);
            e.vgprs(b.vaddr, u8::from(b.offen) + u8::from(b.idxen), false);
            e.exec(wave, false);
            let n = dwords(name);
            if name.contains("store") {
                e.vgprs(b.vdata, n, false);
                e.write(Reg::Memory);
            } else if name.contains("atomic") {
                let data = if name.contains("cmpswap") { 2 * n } else { n };
                e.vgprs(b.vdata, data, false);
                e.read(Reg::Memory);
                e.write(Reg::Memory);
                if b.glc {
                    e.vgprs(b.vdata, n, true);
                }
            } else if name.contains("_gl") && name.contains("_inv") {
                e.write(Reg::Memory);
            } else {
                e.read(Reg::Memory);
                if b.lds {
                    e.sgprs(M0, 1, false);
                    e.write(Reg::Lds);
                } else {
                    let keeps_half = name.ends_with("format_d16_x") || name.ends_with("format_d16_xyz");
                    if name.contains("d16_hi") || (name.contains("_d16") && !name.contains("format")) || keeps_half {
                        e.vgprs(b.vdata, n, false);
                    }
                    e.vgprs(b.vdata, n + u8::from(b.tfe), true);
                }
            }
        }
        Fields::Mimg(m) => {
            e.sgprs(m.srsrc, if m.r128 || name.contains("bvh") { 4 } else { 8 }, false);
            if reads_sampler(op) {
                e.sgprs(m.ssamp, 4, false);
            }
            let addrs = address_count(op, m.dim, m.a16);
            if m.nsa {
                for &a in m.vaddr.iter().take(usize::from(addrs)) {
                    e.vgprs(a, 1, false);
                }
            } else {
                e.vgprs(m.vaddr[0], addrs, false);
            }
            e.exec(wave, false);
            let chans = if name.contains("gather4") { 4 } else { m.dmask.count_ones() as u8 };
            let n = if name.contains("bvh") {
                4
            } else if m.d16 {
                chans.div_ceil(2)
            } else {
                chans.max(1)
            };
            if name.contains("store") {
                e.vgprs(m.vdata, n, false);
                e.write(Reg::Memory);
            } else if name.contains("atomic") {
                let data = if name.contains("cmpswap") { 2 * n } else { n };
                e.vgprs(m.vdata, data, false);
                e.read(Reg::Memory);
                e.write(Reg::Memory);
                if m.glc {
                    e.vgprs(m.vdata, n, true);
                }
            } else if name.contains("get_resinfo") || name.contains("get_lod") {
                e.vgprs(m.vdata, n, true);
            } else {
                e.read(Reg::Memory);
                e.vgprs(m.vdata, n + u8::from(m.tfe || m.lwe), true);
            }
        }
        Fields::Exp(x) => {
            let regs: Vec<u8> = if x.compr {
                [(0b0011, x.src[0]), (0b1100, x.src[1])].into_iter().filter(|(m, _)| x.enable & m != 0).map(|(_, r)| r).collect()
            } else {
                (0..4).filter(|i| x.enable >> i & 1 != 0).map(|i| x.src[i]).collect()
            };
            for r in regs {
                e.vgprs(r, 1, false);
            }
            e.exec(wave, false);
            e.write(Reg::Memory);
        }
        Fields::Flat(f) => {
            let scratch = op.format() == Format::Scratch;
            match (f.saddr, scratch) {
                (Some(s), _) => {
                    e.operand(s, if scratch { 1 } else { 2 }, false);
                    e.vgprs(f.addr, 1, false);
                }
                (None, true) => e.vgprs(f.addr, 1, false),
                (None, false) => e.vgprs(f.addr, 2, false),
            }
            e.exec(wave, false);
            let n = dwords(name);
            if name.contains("store") {
                e.vgprs(f.data, n, false);
                e.write(Reg::Memory);
            } else if name.contains("atomic") {
                let data = if name.contains("cmpswap") { 2 * n } else { n };
                e.vgprs(f.data, data, false);
                e.read(Reg::Memory);
                e.write(Reg::Memory);
                if f.glc {
                    e.vgprs(f.vdst, n, true);
                }
            } else {
                e.read(Reg::Memory);
                if f.lds {
                    e.sgprs(M0, 1, false);
                    e.write(Reg::Lds);
                } else {
                    if name.contains("d16") {
                        e.vgprs(f.vdst, n, false);
                    }
                    e.vgprs(f.vdst, n, true);
                }
            }
        }
    }
    // A zero test reads the whole mask, whatever width the instruction reads its sources at.
    let sources: Vec<Operand> = match &inst.fields {
        Fields::Sop2 { src0, src1, .. } | Fields::Sopc { src0, src1 } => vec![*src0, *src1],
        Fields::Sop1 { src0, .. } => vec![*src0],
        Fields::Valu(v) => v.src.iter().flatten().copied().collect(),
        _ => Vec::new(),
    };
    for o in sources {
        match o {
            Operand::Vccz => e.sgprs(VCC, mask(wave), false),
            Operand::Execz => e.exec(wave, false),
            _ => {}
        }
    }
    e
}

fn sop1(e: &mut Effects, op: Op, sdst: Operand, src0: Operand, wave: Wave) {
    use Op::*;
    let name = op.name();
    let ty = types(name);
    let w = |i: usize| ty.get(i).or(ty.first()).map_or(1, |t| slots(t));
    match op {
        SGetpcB64 => e.operand(sdst, 2, true),
        SSetpcB64 | SRfeB64 => e.operand(src0, 2, false),
        SSwappcB64 => {
            e.operand(src0, 2, false);
            e.operand(sdst, 2, true);
        }
        SMovrelsB32 | SMovrelsB64 | SMovreldB32 | SMovreldB64 | SMovrelsd2B32 => {
            e.indexed = true;
            e.sgprs(M0, 1, false);
            e.operand(src0, w(0), false);
            e.operand(sdst, w(0), true);
        }
        SBitset0B32 | SBitset1B32 | SBitset0B64 | SBitset1B64 => {
            e.operand(src0, 1, false);
            e.operand(sdst, w(0), false);
            e.operand(sdst, w(0), true);
        }
        SCmovB32 | SCmovB64 => {
            e.read(Reg::Scc);
            e.operand(src0, w(0), false);
            e.operand(sdst, w(0), false);
            e.operand(sdst, w(0), true);
        }
        _ if name.contains("saveexec") || name.contains("wrexec") => {
            let (m, exec) = (w(0), w(0).max(mask(wave)));
            e.operand(src0, m, false);
            e.sgprs(EXEC, exec, false);
            e.operand(sdst, m, true);
            e.sgprs(EXEC, exec, true);
            e.write(Reg::Scc);
        }
        _ => {
            e.operand(src0, w(1), false);
            e.operand(sdst, w(0), true);
            let no_scc = matches!(
                op,
                SMovB32
                    | SMovB64
                    | SBrevB32
                    | SBrevB64
                    | SSextI32I8
                    | SSextI32I16
                    | SBitreplicateB64B32
                    | SFf0I32B32
                    | SFf0I32B64
                    | SFf1I32B32
                    | SFf1I32B64
            ) || name.starts_with("s_flbit");
            if !no_scc {
                e.write(Reg::Scc);
            }
        }
    }
}

fn valu(e: &mut Effects, op: Op, v: &Valu, wave: Wave) {
    use Op::*;
    let name = op.name();
    let ty = types(name);
    let w = |i: usize| ty.get(i).or(ty.first()).map_or(1, |t| slots(t));
    let m = mask(wave);
    let compare = op.format() == Format::Vopc || name.starts_with("v_cmp");
    // Source widths, then the destination's.
    let (srcs, dst): ([u8; 3], u8) = match op {
        _ if v.enc == Some(ValuEnc::Vop3p) => ([1; 3], 1),
        VLshlrevB64 | VLshrrevB64 | VAshrrevI64 => ([1, 2, 1], 2),
        VLdexpF64 | VTrigPreopF64 => ([2, 1, 1], 2),
        VCmpClassF64 | VCmpxClassF64 => ([2, 1, 1], m),
        VMadU64U32 | VMadI64I32 => ([1, 1, 2], 2),
        VMqsadU32U8 => ([2, 1, 4], 4),
        VQsadPkU16U8 | VMqsadPkU16U8 => ([2, 1, 2], 2),
        VCndmaskB32 | VAddCoCiU32 | VSubCoCiU32 | VSubrevCoCiU32 => ([1, 1, m], 1),
        VDivFmasF64 => ([2; 3], 2),
        _ if compare => ([w(0); 3], m),
        _ if name.starts_with("v_cvt_") || name.starts_with("v_frexp_exp_") => ([w(1); 3], w(0)),
        _ => ([w(0); 3], w(0)),
    };
    for (i, s) in v.src.iter().enumerate() {
        if let Some(s) = s {
            e.operand(*s, srcs[i], false);
        }
    }
    if matches!(op, VDivFmasF32 | VDivFmasF64) {
        e.sgprs(VCC, m, false);
    }
    e.exec(wave, false);
    match op {
        VReadlaneB32 | VReadfirstlaneB32 => {
            if let Some(d) = Operand::scalar(v.vdst & 0x7F) {
                e.operand(d, 1, true);
            }
        }
        VWritelaneB32 => {
            e.vgprs(v.vdst, 1, false);
            e.vgprs(v.vdst, 1, true);
        }
        VSwapB32 | VSwaprelB32 => {
            e.vgprs(v.vdst, 1, false);
            if let Some(s) = v.src[0] {
                e.operand(s, 1, true);
            }
            e.vgprs(v.vdst, 1, true);
            e.indexed |= op == VSwaprelB32;
        }
        VMovrelsB32 | VMovreldB32 | VMovrelsdB32 | VMovrelsd2B32 => {
            e.indexed = true;
            e.sgprs(M0, 1, false);
            e.vgprs(v.vdst, 1, true);
        }
        VNop | VClrexcp | VPipeflush => {}
        _ if compare => {
            if name.starts_with("v_cmpx") {
                e.exec(wave, true);
            } else if let Some(s) = v.sdst {
                e.operand(s, m, true);
            }
        }
        _ => {
            // Accumulating forms read their destination; a half write (a 16-bit result, opsel, SDWA preserve) keeps the
            // rest of it.
            let accumulates = name.contains("mac_") || name.contains("fmac") || name.starts_with("v_dot2c") || name.starts_with("v_dot4c");
            let partial = op.half_result() || v.opsel & 8 != 0 || v.sdwa.is_some_and(|s| s.dst_unused == 2);
            if accumulates || partial {
                e.vgprs(v.vdst, dst, false);
            }
            e.vgprs(v.vdst, dst, true);
            if (op.vop3b() || matches!(op, VAddCoCiU32 | VSubCoCiU32 | VSubrevCoCiU32))
                && let Some(s) = v.sdst
            {
                e.operand(s, m, true);
            }
        }
    }
    if v.src.iter().flatten().any(|s| *s == Operand::LdsDirect) || name.starts_with("v_interp") {
        e.sgprs(M0, 1, false);
        e.read(Reg::Lds);
    }
}

fn ds(e: &mut Effects, op: Op, d: &crate::isa::Ds, wave: Wave) {
    let name = op.name();
    e.exec(wave, false);
    let n = dwords(name);
    let two = name.contains("2st64") || name.contains("write2") || name.contains("read2") || name.contains("wrxchg2");
    let lane_op = matches!(op, Op::DsSwizzleB32 | Op::DsPermuteB32 | Op::DsBpermuteB32);
    let counter = matches!(op, Op::DsAppend | Op::DsConsume) || name.starts_with("ds_gws") || name.starts_with("ds_ordered");
    if counter {
        e.sgprs(M0, 1, false);
        let lds = matches!(op, Op::DsAppend | Op::DsConsume) && !d.gds;
        let shared = if lds { Reg::Lds } else { Reg::Memory };
        e.read(shared);
        e.write(shared);
        e.vgprs(d.data0, 1, false);
        e.vgprs(d.vdst, 1, true);
        return;
    }
    if op != Op::DsSwizzleB32 {
        e.vgprs(d.addr, 1, false);
    }
    if lane_op {
        e.vgprs(d.data0, 1, false);
        e.vgprs(d.vdst, 1, true);
        return;
    }
    let read = name.starts_with("ds_read") || name.contains("_rtn_");
    if !name.starts_with("ds_read") && op != Op::DsNop {
        let two_data = two || name.contains("cmpst") || name.contains("mskor") || name.contains("wrap");
        e.vgprs(d.data0, n, false);
        if two_data {
            e.vgprs(d.data1, n, false);
        }
        e.write(Reg::Lds);
    }
    if read {
        e.read(Reg::Lds);
        if name.contains("d16") {
            e.vgprs(d.vdst, 1, false);
        }
        e.vgprs(d.vdst, if two { 2 * n } else { n }, true);
    }
}

/// Whether an image operation reads an S# at `ssamp`: the samples, the gathers and the LOD query.
pub fn reads_sampler(op: Op) -> bool {
    let name = op.name();
    name.contains("sample") || name.contains("gather") || name == "image_get_lod"
}

/// Whether an indexed operation writes by its index (any register of its destination's file), not only its named
/// destination: the `movreld`, `movrelsd` and `swaprel` forms.
pub fn writes_indexed(op: Op) -> bool {
    use Op::*;
    matches!(op, SMovreldB32 | SMovreldB64 | SMovrelsd2B32 | VMovreldB32 | VMovrelsdB32 | VMovrelsd2B32 | VSwaprelB32)
}

/// Address VGPRs an image operation reads, in the hardware's order: offset, bias, depth compare value, derivatives,
/// coordinates, then the LOD or clamp. `a16` makes the coordinates (with the LOD or clamp) 16-bit, two to a VGPR; `g16`
/// does the same to each direction's derivatives. Ray intersections take a fixed count.
pub fn address_count(op: Op, dim: u8, a16: bool) -> u8 {
    let name = op.name();
    if name.contains("bvh64") {
        return if a16 { 9 } else { 12 };
    }
    if name.contains("bvh") {
        return if a16 { 8 } else { 11 };
    }
    if name == "image_get_resinfo" {
        return 1;
    }
    // 1D, 2D, 3D, cube, 1D array, 2D array, 2D MSAA, 2D MSAA array.
    let coords: u8 = [1, 2, 3, 3, 2, 3, 3, 4][usize::from(dim & 7)];
    let grads: u8 = [1, 2, 3, 2, 1, 2, 2, 2][usize::from(dim & 7)];
    let rest = ["image_sample", "image_gather4h", "image_gather4", "image_get_lod", "image_load", "image_store"]
        .iter()
        .find_map(|p| name.strip_prefix(p))
        .unwrap_or("");
    let has = |t: &str| rest.split('_').any(|x| x == t);
    let extra = u8::from(has("o")) + u8::from(has("b")) + u8::from(has("c"));
    let per_direction = if has("g16") { grads.div_ceil(2) } else { grads };
    let derivs = if has("d") || has("cd") { 2 * per_direction } else { 0 };
    let lod = u8::from(has("l") || has("cl") || has("mip"));
    let coords = if a16 { (coords + lod).div_ceil(2) } else { coords + lod };
    extra + derivs + coords
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isa::decode;

    fn of(words: &[u32], wave: Wave) -> Effects {
        effects(&decode(words, 0).unwrap(), wave)
    }

    #[test]
    fn review_cases() {
        // s_mov_b32 s0, vccz reads both VCC halves on wave64.
        let e = of(&[0xBE80_03FB], Wave::W64);
        assert!(e.reads.contains(&Reg::S(VCC)) && e.reads.contains(&Reg::S(VCC + 1)), "{:?}", e.reads);
        // s_cmovk_i32 keeps its destination when SCC is clear, so it reads it.
        let cmovk = Inst { op: Op::SCmovkI32, words: 1, fields: Fields::Sopk { sdst: Operand::Sgpr(5), simm16: 7, imm32: None } };
        let e = effects(&cmovk, Wave::W32);
        assert!(e.reads.contains(&Reg::S(5)) && e.writes.contains(&Reg::S(5)));
        // ds_wrxchg2_rtn_b32 v[254:255], v1, v2, v3: two inputs, two results.
        let e = of(&[0xD8B8_FF7F, 0xFE03_0201], Wave::W32);
        assert!(e.reads.contains(&Reg::V(2)) && e.reads.contains(&Reg::V(3)), "{:?}", e.reads);
        assert!(e.writes.contains(&Reg::V(254)) && e.writes.contains(&Reg::V(255)), "{:?}", e.writes);
    }

    #[test]
    fn widths_follow_the_names() {
        // v_add_f32 v0, v1, v2
        let e = of(&[0x0600_0501], Wave::W64);
        assert_eq!(e.reads, [Reg::V(1), Reg::V(2), Reg::S(126), Reg::S(127)]);
        assert_eq!(e.writes, [Reg::V(0)]);
        // s_load_dwordx4 s[0:3], s[2:3], 0x10
        let e = of(&[0xF408_0001, 0xFA00_0010], Wave::W32);
        assert_eq!(e.reads, [Reg::S(2), Reg::S(3), Reg::Memory]);
        assert_eq!(e.writes, [Reg::S(0), Reg::S(1), Reg::S(2), Reg::S(3)]);
        // v_cmp_lt_f32 vcc, v1, v2 on wave32 writes vcc_lo only.
        let e = of(&[0x7C02_0501], Wave::W32);
        assert_eq!(e.writes, [Reg::S(106)]);
        assert_eq!(of(&[0x7C02_0501], Wave::W64).writes, [Reg::S(106), Reg::S(107)]);
        // s_mov_b32 s0, s1 doesn't touch SCC.
        let e = of(&[0xBE80_0301], Wave::W64);
        assert_eq!((e.reads.as_slice(), e.writes.as_slice()), (&[Reg::S(1)][..], &[Reg::S(0)][..]));
    }

    #[test]
    fn image_address_counts() {
        assert_eq!(address_count(Op::ImageSample, 1, false), 2);
        assert_eq!(address_count(Op::ImageSampleL, 1, false), 3);
        assert_eq!(address_count(Op::ImageSampleCLO, 1, false), 5);
        assert_eq!(address_count(Op::ImageSampleD, 1, false), 6);
        assert_eq!(address_count(Op::ImageSampleCCdClO, 5, false), 10);
        assert_eq!(address_count(Op::ImageSampleLz, 3, false), 3);
        assert_eq!(address_count(Op::ImageLoad, 5, false), 3);
        assert_eq!(address_count(Op::ImageLoadMip, 1, false), 3);
        assert_eq!(address_count(Op::ImageSample, 1, true), 1);
        assert_eq!(address_count(Op::ImageSampleDG16, 1, false), 4);
        assert_eq!(address_count(Op::ImageSampleDG16, 2, false), 7);
        assert_eq!(address_count(Op::ImageSampleD, 2, true), 8);
        assert_eq!(address_count(Op::ImageBvhIntersectRay, 0, false), 11);
        assert_eq!(address_count(Op::ImageGather4CLz, 1, false), 3);
        assert_eq!(address_count(Op::ImageGetResinfo, 5, false), 1);
    }

    #[test]
    fn every_operation_has_effects_without_panicking() {
        for &op in Op::ALL {
            for inst in crate::isa::sample_forms(op) {
                for wave in [Wave::W32, Wave::W64] {
                    let _ = effects(&inst, wave);
                }
            }
        }
    }
}
