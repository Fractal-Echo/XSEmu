//! Platform samplers. Windows is the target; Linux exists so the logic runs in CI.

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use self::windows::{Probe, close_thread, current_thread, current_tid, duplicate_thread, module_at};
#[cfg(windows)]
pub use self::windows::{driver_bytes, driver_regions};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use self::linux::{Probe, close_thread, current_thread, current_tid, duplicate_thread, module_at};

#[cfg(not(any(windows, target_os = "linux")))]
mod none;
#[cfg(not(any(windows, target_os = "linux")))]
pub(crate) use self::none::{Probe, close_thread, current_thread, current_tid, duplicate_thread, module_at};

use crate::sampler::{ProcessMemory, SystemMemory};

pub(crate) struct RawThread {
    pub tid: u64,
    pub os_name: Option<String>,
    /// The address the thread started at (the Win32 start address on Windows), 0 if unknown.
    pub start: u64,
    pub load: f32,
}

pub(crate) struct Raw {
    pub cores: Vec<f32>,
    pub threads: Vec<RawThread>,
    pub process: ProcessMemory,
    pub system: SystemMemory,
}

/// Load from two (idle, total) readings of one core.
pub(crate) fn core_load(before: (u64, u64), after: (u64, u64)) -> f32 {
    let total = after.1.saturating_sub(before.1);
    let idle = after.0.saturating_sub(before.0).min(total);
    if total == 0 { 0.0 } else { 1.0 - idle as f32 / total as f32 }
}

#[cfg(test)]
mod tests {
    #[test]
    fn core_load_from_idle_and_total() {
        assert_eq!(super::core_load((0, 0), (25, 100)), 0.75);
        assert_eq!(super::core_load((10, 10), (10, 10)), 0.0);
        assert_eq!(super::core_load((0, 0), (200, 100)), 0.0);
    }
}
