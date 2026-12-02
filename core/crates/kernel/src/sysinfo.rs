//! The system information the title reads about the console: `GetLogicalProcessorInformation`
//! describes the title's processors ([`Cpus::processor_information`]), never the PC's.

use std::ffi::c_void;

use windows::Win32::Foundation::{SetLastError, WIN32_ERROR};

use crate::Export;
use crate::cpus::ProcessorRecord;
use crate::threads::cpus;

const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

/// The families and names these functions take over.
pub fn exports() -> Vec<Export> {
    let functions: [(&'static str, u64); 1] = [("GetLogicalProcessorInformation", get_logical_processor_information as *const () as u64)];
    let families = ["api-ms-win-core-sysinfo", "kernel32", "kernelbase"];
    families.iter().flat_map(|&family| functions.iter().map(move |&(name, address)| Export { family, name, address })).collect()
}

fn fail(error: u32) -> i32 {
    // SAFETY: sets this thread's last-error value.
    unsafe { SetLastError(WIN32_ERROR(error)) };
    0
}

/// Writes the title's processor records into `buffer` when `*length` bytes hold them all; either
/// way `*length` becomes the bytes they take, and a short buffer fails with
/// `ERROR_INSUFFICIENT_BUFFER`, as on Windows.
extern "system" fn get_logical_processor_information(buffer: *mut c_void, length: *mut u32) -> i32 {
    if length.is_null() {
        return fail(ERROR_INVALID_PARAMETER);
    }
    let records = cpus().processor_information();
    let needed = (records.len() * size_of::<ProcessorRecord>()) as u32;
    // SAFETY: the title passes the size of its buffer in `*length`.
    let room = unsafe { length.read() };
    // SAFETY: as above; Windows reports the size it needs here.
    unsafe { length.write(needed) };
    if room < needed || buffer.is_null() {
        return fail(ERROR_INSUFFICIENT_BUFFER);
    }
    // SAFETY: the title's buffer holds `room` >= `needed` bytes; the records are plain data.
    unsafe { std::ptr::copy_nonoverlapping(records.as_ptr().cast::<u8>(), buffer.cast::<u8>(), needed as usize) };
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::GetLastError;
    use windows::Win32::System::SystemInformation::{RelationCache, RelationProcessorCore, SYSTEM_LOGICAL_PROCESSOR_INFORMATION};

    #[test]
    fn the_title_reads_its_own_processors_in_the_windows_layout() {
        let mut length = 0u32;
        assert_eq!(get_logical_processor_information(std::ptr::null_mut(), &mut length), 0);
        // SAFETY: reads this thread's last-error value.
        assert_eq!(unsafe { GetLastError() }.0, ERROR_INSUFFICIENT_BUFFER);
        let count = length as usize / size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
        assert_eq!(length as usize, count * size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>());

        let mut records = vec![SYSTEM_LOGICAL_PROCESSOR_INFORMATION::default(); count];
        assert_eq!(get_logical_processor_information(records.as_mut_ptr().cast(), &mut length), 1);
        let cores: Vec<_> = records.iter().filter(|r| r.Relationship == RelationProcessorCore).collect();
        assert_eq!(cores.len(), 7);
        assert_eq!(cores.iter().fold(0, |m, r| m | r.ProcessorMask as u64), cpus().title_mask());
        let caches: Vec<_> = records
            .iter()
            .filter(|r| r.Relationship == RelationCache)
            // SAFETY: a cache record's union holds its descriptor.
            .map(|r| unsafe { r.Anonymous.Cache })
            .collect();
        assert_eq!(caches.iter().filter(|c| c.Level == 3).count(), 2, "two clusters, an L3 each");
        assert!(caches.iter().all(|c| c.LineSize == 64));
        assert_eq!(caches.iter().filter(|c| c.Level == 2).map(|c| c.Size).max(), Some(512 << 10));
    }
}
