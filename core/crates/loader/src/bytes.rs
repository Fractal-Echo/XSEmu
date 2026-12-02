//! Bounds-checked little-endian reads and writes. Title files are untrusted input, so every read
//! returns `None` past the end instead of panicking.

pub fn slice(b: &[u8], at: u32, len: usize) -> Option<&[u8]> {
    let at = usize::try_from(at).ok()?;
    b.get(at..at.checked_add(len)?)
}

pub fn read_u16(b: &[u8], at: u32) -> Option<u16> {
    Some(u16::from_le_bytes(slice(b, at, 2)?.try_into().ok()?))
}

pub fn read_u32(b: &[u8], at: u32) -> Option<u32> {
    Some(u32::from_le_bytes(slice(b, at, 4)?.try_into().ok()?))
}

pub fn read_u64(b: &[u8], at: u32) -> Option<u64> {
    Some(u64::from_le_bytes(slice(b, at, 8)?.try_into().ok()?))
}

pub fn write_u32(b: &mut [u8], at: u32, v: u32) -> Option<()> {
    let at = usize::try_from(at).ok()?;
    b.get_mut(at..at.checked_add(4)?)?.copy_from_slice(&v.to_le_bytes());
    Some(())
}

pub fn write_u64(b: &mut [u8], at: u32, v: u64) -> Option<()> {
    let at = usize::try_from(at).ok()?;
    b.get_mut(at..at.checked_add(8)?)?.copy_from_slice(&v.to_le_bytes());
    Some(())
}

/// A NUL-terminated ASCII name of at most 4096 bytes, as import and module names are.
pub fn read_name(b: &[u8], at: u32) -> Option<String> {
    let at = usize::try_from(at).ok()?;
    let rest = b.get(at..)?;
    let rest = &rest[..rest.len().min(4096)];
    let end = rest.iter().position(|&c| c == 0)?;
    let name = &rest[..end];
    (!name.is_empty() && name.iter().all(|c| c.is_ascii_graphic())).then(|| String::from_utf8_lossy(name).into_owned())
}
