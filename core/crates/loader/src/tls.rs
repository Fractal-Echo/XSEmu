//! The TLS directory: the template the kernel copies into each thread's TLS block, the slot that
//! receives the image's TLS index, and the callbacks to run on process and thread start. Its
//! fields are virtual addresses, so they're read after relocation, against the actual base.

use std::ops::Range;

use crate::bytes::{read_u32, read_u64};
use crate::pe::{Dir, Error, Pe};

const MAX_CALLBACKS: u32 = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tls {
    /// The initialised part of each thread's block, as RVAs into the image; empty (\`0..0\`) when
    /// the directory only has callbacks.
    pub raw_data: Range<u32>,
    /// Zeroed bytes after the template.
    pub zero_fill: u32,
    /// Where the kernel writes the image's TLS index.
    pub index_rva: u32,
    pub callbacks: Vec<u32>,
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
    Ok(Some(Tls { raw_data: start..end, zero_fill, index_rva, callbacks }))
}
