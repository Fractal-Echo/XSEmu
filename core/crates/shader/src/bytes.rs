//! Bounds-checked little-endian reads over untrusted bytes. Offsets in the console's formats are 32- or 64-bit, so every
//! read takes a `u64` and returns `None` past the end instead of panicking.

pub fn slice(b: &[u8], at: u64, len: u64) -> Option<&[u8]> {
    let at = usize::try_from(at).ok()?;
    let len = usize::try_from(len).ok()?;
    b.get(at..at.checked_add(len)?)
}

pub fn u8_at(b: &[u8], at: u64) -> Option<u8> {
    Some(slice(b, at, 1)?[0])
}

pub fn u16_at(b: &[u8], at: u64) -> Option<u16> {
    Some(u16::from_le_bytes(slice(b, at, 2)?.try_into().ok()?))
}

pub fn u32_at(b: &[u8], at: u64) -> Option<u32> {
    Some(u32::from_le_bytes(slice(b, at, 4)?.try_into().ok()?))
}

pub fn u64_at(b: &[u8], at: u64) -> Option<u64> {
    Some(u64::from_le_bytes(slice(b, at, 8)?.try_into().ok()?))
}

/// A NUL-terminated ASCII string at `at`, as signature names are.
pub fn cstr_at(b: &[u8], at: u64) -> Option<&str> {
    let rest = b.get(usize::try_from(at).ok()?..)?;
    let end = rest.iter().position(|&c| c == 0)?;
    std::str::from_utf8(&rest[..end]).ok().filter(|s| s.is_ascii())
}

/// Little-endian dwords of `b`, which must be a whole number of them.
pub fn dwords(b: &[u8]) -> Option<Vec<u32>> {
    let (words, rest) = b.as_chunks::<4>();
    rest.is_empty().then(|| words.iter().map(|w| u32::from_le_bytes(*w)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_stop_at_the_end_without_panicking() {
        let b = [1u8, 2, 3, 4, 5, 6, 7, 8, b'a', 0];
        assert_eq!(u32_at(&b, 0), Some(0x0403_0201));
        assert_eq!(u64_at(&b, 0), Some(0x0807_0605_0403_0201));
        assert_eq!(u16_at(&b, 9), None);
        for at in [u64::MAX, u64::MAX - 3, 7, 10] {
            assert_eq!(u32_at(&b, at), None);
        }
        assert_eq!(slice(&b, 2, u64::MAX), None);
        assert_eq!(cstr_at(&b, 8), Some("a"));
        assert_eq!(cstr_at(&[0xC3, 0xA9, 0], 0), None);
        assert_eq!(cstr_at(b"a", 0), None);
        assert_eq!(dwords(&b[..8]), Some(vec![0x0403_0201, 0x0807_0605]));
        assert_eq!(dwords(&b[..7]), None);
    }
}
