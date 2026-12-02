//! A readable form of an instruction, for logs and test failures: the mnemonic, then its fields. Not an assembler's
//! syntax.

use std::fmt;

use super::{Fields, Inst, Operand};

impl fmt::Display for Operand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Operand::Sgpr(n) => write!(f, "s{n}"),
            Operand::Vgpr(n) => write!(f, "v{n}"),
            Operand::Ttmp(n) => write!(f, "ttmp{n}"),
            Operand::Int(n) => write!(f, "{n}"),
            Operand::Float(x) => write!(f, "{}", x.value()),
            Operand::Literal(v) => write!(f, "{v:#x}"),
            Operand::VccLo => f.write_str("vcc_lo"),
            Operand::VccHi => f.write_str("vcc_hi"),
            Operand::M0 => f.write_str("m0"),
            Operand::Null => f.write_str("null"),
            Operand::ExecLo => f.write_str("exec_lo"),
            Operand::ExecHi => f.write_str("exec_hi"),
            Operand::SharedBase => f.write_str("src_shared_base"),
            Operand::SharedLimit => f.write_str("src_shared_limit"),
            Operand::PrivateBase => f.write_str("src_private_base"),
            Operand::PrivateLimit => f.write_str("src_private_limit"),
            Operand::PopsExitingWaveId => f.write_str("src_pops_exiting_wave_id"),
            Operand::Vccz => f.write_str("vccz"),
            Operand::Execz => f.write_str("execz"),
            Operand::Scc => f.write_str("scc"),
            Operand::LdsDirect => f.write_str("lds_direct"),
        }
    }
}

impl fmt::Display for Inst {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.op.name())?;
        match &self.fields {
            Fields::Sop2 { sdst, src0, src1 } => write!(f, " {sdst}, {src0}, {src1}"),
            Fields::Sopk { sdst, simm16, imm32 } => {
                write!(f, " {sdst}, {simm16:#x}")?;
                imm32.map_or(Ok(()), |v| write!(f, ", {v:#x}"))
            }
            Fields::Sop1 { sdst, src0 } => write!(f, " {sdst}, {src0}"),
            Fields::Sopc { src0, src1 } => write!(f, " {src0}, {src1}"),
            Fields::Sopp { simm16 } => write!(f, " {simm16:#x}"),
            Fields::Smem(s) => {
                write!(f, " s{}, s[{}:{}], {:#x}", s.sdata, s.sbase, s.sbase + 1, s.offset)?;
                s.soffset.map_or(Ok(()), |o| write!(f, " + {o}"))
            }
            Fields::Valu(v) => {
                match v.sdst {
                    Some(s) => write!(f, " v{} {s}", v.vdst)?,
                    None => write!(f, " v{}", v.vdst)?,
                }
                for (i, s) in v.src.iter().enumerate() {
                    if let Some(s) = s {
                        let neg = if v.neg >> i & 1 != 0 { "-" } else { "" };
                        if v.abs >> i & 1 != 0 { write!(f, ", {neg}|{s}|")? } else { write!(f, ", {neg}{s}")? }
                    }
                }
                if let Some(k) = v.k {
                    write!(f, ", k {k:#x}")?;
                }
                if let Some(d) = v.dpp {
                    write!(f, " {d:?}")?;
                }
                if let Some(s) = v.sdwa {
                    write!(f, " {s:?}")?;
                }
                Ok(())
            }
            Fields::Vintrp { vdst, vsrc, attr, chan } => {
                write!(f, " v{vdst}, v{vsrc}, attr{attr}.{}", ["x", "y", "z", "w"][usize::from(*chan)])
            }
            Fields::Ds(d) => write!(f, " v{}, v{}, v{}, v{} offset {} {}", d.vdst, d.addr, d.data0, d.data1, d.offset0, d.offset1),
            Fields::Buf(b) => {
                write!(f, " v{}, v{}, s[{}:{}], {} offset {:#x}", b.vdata, b.vaddr, b.srsrc, b.srsrc + 3, b.soffset, b.offset)
            }
            Fields::Mimg(m) => write!(f, " v{}, v{:?}, s{}, s{} dmask {:#x} dim {}", m.vdata, m.vaddr, m.srsrc, m.ssamp, m.dmask, m.dim),
            Fields::Exp(e) => write!(f, " target {} en {:#x} v{:?}{}", e.target, e.enable, e.src, if e.done { " done" } else { "" }),
            Fields::Flat(x) => write!(f, " v{}, v{}, v{} offset {}", x.vdst, x.addr, x.data, x.offset),
        }
    }
}
