//! Page protections, as the loader and (later) the title's own allocations ask for them.

use std::ops::Range;

/// The host page size every protection applies to.
pub const PAGE: usize = 0x1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protect {
    NoAccess,
    Read,
    ReadWrite,
    Execute,
    ExecuteRead,
    ExecuteReadWrite,
}

impl Protect {
    pub fn from_flags(read: bool, write: bool, execute: bool) -> Protect {
        match (read || write, write, execute) {
            (_, true, true) => Protect::ExecuteReadWrite,
            (true, false, true) => Protect::ExecuteRead,
            (false, false, true) => Protect::Execute,
            (_, true, false) => Protect::ReadWrite,
            (true, false, false) => Protect::Read,
            (false, false, false) => Protect::NoAccess,
        }
    }
}

/// The whole pages covering `len` bytes at `offset`, as a byte range.
pub fn page_span(offset: usize, len: usize) -> Range<usize> {
    let start = offset / PAGE * PAGE;
    let end = offset.saturating_add(len).div_ceil(PAGE).saturating_mul(PAGE);
    start..end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_cover_whole_pages() {
        assert_eq!(page_span(0, 1), 0..PAGE);
        assert_eq!(page_span(PAGE, PAGE), PAGE..2 * PAGE);
        assert_eq!(page_span(PAGE - 1, 2), 0..2 * PAGE);
        assert_eq!(page_span(3 * PAGE, 0), 3 * PAGE..3 * PAGE);
    }

    #[test]
    fn write_implies_read_as_on_windows() {
        assert_eq!(Protect::from_flags(false, true, false), Protect::ReadWrite);
        assert_eq!(Protect::from_flags(true, false, true), Protect::ExecuteRead);
        assert_eq!(Protect::from_flags(false, false, true), Protect::Execute);
        assert_eq!(Protect::from_flags(false, false, false), Protect::NoAccess);
    }
}
