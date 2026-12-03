//! The console a title is told it runs on (`console.profile`): its title memory, which `xmem` budgets and reports, the
//! OEM `ConsoleMode` a title reads its model from, and the names the adapter and the launcher protocol give it.
//!
//! Both profiles keep the Series S GPU: its clock, which the shader translator's timestamps assume, and its hardware
//! version (4, Lockhart), which the Core places resources for. A Series X title that asks XG for another version gets
//! that version's layouts on its own side only.

use std::sync::atomic::{AtomicU8, Ordering};

const MIB: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    SeriesS,
    SeriesX,
}

impl Profile {
    pub const OPTIONS: &'static [&'static str] = &["series_s", "series_x"];

    pub fn from_choice(choice: u32) -> Profile {
        if choice == 1 { Profile::SeriesX } else { Profile::SeriesS }
    }

    /// The title's memory in Standard mode.
    pub const fn title_memory(self) -> u64 {
        match self {
            Profile::SeriesS => 7_998 * MIB,
            Profile::SeriesX => 10_208 * MIB,
        }
    }

    /// The part of [`Self::title_memory`] with GPU-optimal bandwidth: all of it on the Series X.
    pub const fn gpu_optimal(self) -> u64 {
        match self {
            Profile::SeriesS => 7_904 * MIB,
            Profile::SeriesX => 10_208 * MIB,
        }
    }

    /// The OEM `ConsoleMode` the console's device-type check reads as `XboxScarlettLockhart` (6) or
    /// `XboxScarlettAnaconda` (7): 0x60 and 0x64, as other projects measured titles decode it on retail packages (0x68 is
    /// the Scarlett devkit).
    pub const fn console_mode(self) -> u32 {
        match self {
            Profile::SeriesS => 0x60,
            Profile::SeriesX => 0x64,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Profile::SeriesS => "Xbox Series S",
            Profile::SeriesX => "Xbox Series X",
        }
    }

    /// The device type the launcher protocol's `hello` names.
    pub const fn device_type(self) -> &'static str {
        match self {
            Profile::SeriesS => "lockhart",
            Profile::SeriesX => "anaconda",
        }
    }
}

static PROFILE: AtomicU8 = AtomicU8::new(0);

/// The profile from now on; the Core sets it from `console.profile` before the title starts.
pub fn set(profile: Profile) {
    PROFILE.store(profile as u8, Ordering::Relaxed);
}

pub fn current() -> Profile {
    Profile::from_choice(u32::from(PROFILE.load(Ordering::Relaxed)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn series_s_by_default_and_each_option_its_profile() {
        assert_eq!(current(), Profile::SeriesS);
        assert_eq!(
            Profile::OPTIONS.iter().enumerate().map(|(i, _)| Profile::from_choice(i as u32)).collect::<Vec<_>>(),
            [Profile::SeriesS, Profile::SeriesX]
        );
        assert_eq!(
            (Profile::SeriesS.title_memory(), Profile::SeriesS.gpu_optimal(), Profile::SeriesS.console_mode()),
            (7_998 * MIB, 7_904 * MIB, 0x60)
        );
        assert_eq!(
            (Profile::SeriesX.title_memory(), Profile::SeriesX.gpu_optimal(), Profile::SeriesX.console_mode()),
            (10_208 * MIB, 10_208 * MIB, 0x64)
        );
    }
}
