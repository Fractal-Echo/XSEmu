//! The process's unhandled-exception filter stays the Core's crash report: a title that sets its
//! own (most do, for their crash dumps) gets it kept and handed back, as `SetUnhandledExceptionFilter`
//! does, but an unhandled fault still reaches the Core's report and the launcher.

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::Export;

static TITLE_FILTER: AtomicUsize = AtomicUsize::new(0);

/// The families and names these functions take over.
pub fn exports() -> Vec<Export> {
    ["api-ms-win-core-errorhandling", "kernel32", "kernelbase"]
        .into_iter()
        .map(|family| Export { family, name: "SetUnhandledExceptionFilter", address: set_unhandled_exception_filter as *const () as u64 })
        .collect()
}

/// `SetUnhandledExceptionFilter`: keeps the title's filter and returns the one it set before.
extern "system" fn set_unhandled_exception_filter(filter: usize) -> usize {
    TITLE_FILTER.swap(filter, Ordering::AcqRel)
}

/// The filter the title last set, if any.
pub fn title_filter() -> Option<usize> {
    Some(TITLE_FILTER.load(Ordering::Acquire)).filter(|&f| f != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_titles_filter_is_kept_and_handed_back() {
        assert_eq!(set_unhandled_exception_filter(0x1234), 0);
        assert_eq!(title_filter(), Some(0x1234));
        assert_eq!(set_unhandled_exception_filter(0), 0x1234, "the previous one, as Windows returns it");
        assert_eq!(title_filter(), None);
        assert!(exports().iter().any(|e| e.family == "kernel32" && e.name == "SetUnhandledExceptionFilter"));
    }
}
