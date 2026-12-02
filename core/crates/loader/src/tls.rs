//! The TLS directory: the template the kernel copies into each thread's TLS block, the slot that
//! receives the image's TLS index, and the callbacks to run on process and thread start. Its
//! fields are virtual addresses, so they're read after relocation, against the actual base.
//!
//! An image's code reaches its block through the thread's TLS array, `mov r64, gs:[0x58]`, at its
//! index, which an executable's compiler may take as 0 without reading it. Those loads are listed
//! ([`ArrayLoad`]), found by decoding each executable section from its start as one run of
//! instructions, so the kernel can point them at the title's own array.

use std::ops::Range;

use iced_x86::{Code, Decoder, DecoderOptions, Instruction};

use crate::bytes::{read_u32, read_u64};
use crate::pe::{Dir, Error, Pe, Section};

const MAX_CALLBACKS: u32 = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tls {
    /// The initialised part of each thread's block, as RVAs into the image; empty (`0..0`) when
    /// the directory only has callbacks.
    pub raw_data: Range<u32>,
    /// Zeroed bytes after the template.
    pub zero_fill: u32,
    /// Where the kernel writes the image's TLS index.
    pub index_rva: u32,
    pub callbacks: Vec<u32>,
    /// Every load of the thread's TLS array pointer in the image's code.
    pub array_loads: Vec<ArrayLoad>,
}

/// `mov r64, gs:[0x58]` (the TEB's `ThreadLocalStoragePointer`), encoded with a 32-bit absolute
/// address: `65 REX.W[+R] 8B ModRM(00 reg 100) SIB(25) 58 00 00 00`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArrayLoad {
    pub rva: u32,
    /// The register loaded, 0 (rax) to 15 (r15).
    pub reg: u8,
}

impl ArrayLoad {
    pub const LEN: usize = 9;
}

/// The TLS array loads in `code`, the bytes of an executable section at `rva`, decoded from its
/// start as one run of instructions: a match inside another instruction or in data the decoder
/// steps over isn't one.
pub fn array_loads(code: &[u8], rva: u32) -> Vec<ArrayLoad> {
    let mut decoder = Decoder::with_ip(64, code, u64::from(rva), DecoderOptions::NONE);
    let mut found = Vec::new();
    let mut ins = Instruction::default();
    while decoder.can_decode() {
        decoder.decode_out(&mut ins);
        if ins.code() != Code::Mov_r64_rm64 || ins.len() != ArrayLoad::LEN {
            continue;
        }
        let at = (ins.ip() - u64::from(rva)) as usize;
        let c = &code[at..at + ArrayLoad::LEN];
        let (rex, modrm) = (c[1], c[3]);
        if c[0] == 0x65 && (rex == 0x48 || rex == 0x4c) && c[2] == 0x8b && modrm & 0xc7 == 0x04 && c[4..] == [0x25, 0x58, 0, 0, 0] {
            let reg = ((rex & 0x04) << 1) | ((modrm >> 3) & 7);
            found.push(ArrayLoad { rva: ins.ip() as u32, reg });
        }
    }
    found
}

pub fn read(pe: &Pe, image: &[u8], base: u64) -> Result<Option<Tls>, Error> {
    let Some((dir, _)) = pe.dir(Dir::Tls) else { return Ok(None) };
    let field = |o: u32| read_u64(image, dir + o).ok_or(Error::Truncated("TLS directory"));
    let rva = |va: u64, what: &'static str| -> Result<u32, Error> {
        va.checked_sub(base).filter(|&r| r <= u64::from(pe.size_of_image)).map(|r| r as u32).ok_or(Error::Malformed(what))
    };
    let (start, end) = match (field(0)?, field(8)?) {
        (0, 0) => (0, 0),
        (start, end) => (rva(start, "TLS template start")?, rva(end, "TLS template end")?),
    };
    if end < start {
        return Err(Error::Malformed("TLS template ends before it starts"));
    }
    let index_rva = rva(field(16)?, "TLS index address")?;
    let zero_fill = read_u32(image, dir + 32).ok_or(Error::Truncated("TLS directory"))?;
    let mut callbacks = Vec::new();
    let array = field(24)?;
    if array != 0 {
        let array = rva(array, "TLS callback array")?;
        for i in 0..=MAX_CALLBACKS {
            let va = read_u64(image, array + i * 8).ok_or(Error::Truncated("TLS callback array"))?;
            if va == 0 {
                break;
            }
            if i == MAX_CALLBACKS {
                return Err(Error::Malformed("TLS callback array has no end"));
            }
            callbacks.push(rva(va, "TLS callback")?);
        }
    }
    let mut array_loads = Vec::new();
    for s in pe.sections.iter().filter(|s| s.characteristics & Section::EXECUTE != 0) {
        let start = s.virtual_address as usize;
        let end = start.saturating_add(s.virtual_size as usize).min(image.len());
        if start < end {
            array_loads.extend(self::array_loads(&image[start..end], s.virtual_address));
        }
    }
    Ok(Some(Tls { raw_data: start..end, zero_fill, index_rva, callbacks, array_loads }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_register_form_of_the_array_load_is_found_and_nothing_else() {
        let mut code = vec![0x90];
        let mut want = Vec::new();
        for reg in 0u8..16 {
            want.push(ArrayLoad { rva: 0x1000 + code.len() as u32, reg });
            code.extend([0x65, if reg < 8 { 0x48 } else { 0x4c }, 0x8b, 0x04 | (reg & 7) << 3, 0x25, 0x58, 0, 0, 0]);
            code.push(0xc3);
        }
        // gs:[0x60], a fs load, a 32-bit load: none is the array load.
        code.extend([0x65, 0x48, 0x8b, 0x04, 0x25, 0x60, 0, 0, 0]);
        code.extend([0x64, 0x48, 0x8b, 0x04, 0x25, 0x58, 0, 0, 0]);
        code.extend([0x65, 0x8b, 0x04, 0x25, 0x58, 0, 0, 0]);
        // The load's bytes inside another instruction's immediate: `mov rax, imm64`, then `ret`.
        code.extend([0x48, 0xb8, 0x65, 0x48, 0x8b, 0x04, 0x25, 0x58, 0, 0]);
        code.extend([0x00, 0xc3]);
        assert_eq!(array_loads(&code, 0x1000), want);
    }
}
