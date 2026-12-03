//! The console a title is told it runs on (`console.profile`): its title memory, which `xmem` budgets and reports, the
//! OEM `ConsoleMode` a title reads its model from, and the names the adapter and the launcher protocol give it.
//!
//! A title gets the profile's Standard title memory unless its `MicrosoftGame.config` asks that console for Advanced
//! (`XboxLockhartTitleMemory`, `XboxAnacondaTitleMemory`), which adds standard-bandwidth memory.
//!
//! Both profiles keep the Series S GPU: its clock, which the shader translator's timestamps assume, and its hardware
//! version (4, Lockhart), which the Core places resources for. A Series X title that asks XG for another version gets
//! that version's layouts on its own side only.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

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

    /// The title's memory in `mode`, and the part of it with GPU-optimal bandwidth.
    pub const fn budget(self, mode: Mode) -> Budget {
        let (total, gpu_optimal) = match (self, mode) {
            (Profile::SeriesS, Mode::Standard) => (7_998, 7_904),
            (Profile::SeriesS, Mode::Advanced) => (8_572, 8_032),
            (Profile::SeriesX, Mode::Standard) => (10_208, 10_208),
            (Profile::SeriesX, Mode::Advanced) => (13_312, 10_208),
        };
        Budget { total: total * MIB, gpu_optimal: gpu_optimal * MIB }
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

/// A title memory mode, as a title's config asks it of each console.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Standard,
    Advanced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub total: u64,
    pub gpu_optimal: u64,
}

static PROFILE: AtomicU8 = AtomicU8::new(0);
static ADVANCED: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];

/// The profile from now on; the Core sets it from `console.profile` before the title starts.
pub fn set(profile: Profile) {
    PROFILE.store(profile as u8, Ordering::Relaxed);
}

pub fn current() -> Profile {
    Profile::from_choice(u32::from(PROFILE.load(Ordering::Relaxed)))
}

/// The title memory mode the title asks of each console, from its config, before its code runs.
pub fn set_modes(series_s: Mode, series_x: Mode) {
    ADVANCED[0].store(series_s == Mode::Advanced, Ordering::Relaxed);
    ADVANCED[1].store(series_x == Mode::Advanced, Ordering::Relaxed);
}

/// The current profile's title memory, in the mode the title asks of it.
pub fn budget() -> Budget {
    let profile = current();
    let slot = match profile {
        Profile::SeriesS => 0,
        Profile::SeriesX => 1,
    };
    let mode = if ADVANCED[slot].load(Ordering::Relaxed) { Mode::Advanced } else { Mode::Standard };
    profile.budget(mode)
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
        assert_eq!(budget(), Budget { total: 7_998 * MIB, gpu_optimal: 7_904 * MIB }, "Standard unless the title asks");
        set_modes(Mode::Standard, Mode::Advanced);
        assert_eq!(budget().total, 7_998 * MIB, "the Series S's own mode");
        set(Profile::SeriesX);
        assert_eq!(budget(), Budget { total: 13_312 * MIB, gpu_optimal: 10_208 * MIB });
        set(Profile::SeriesS);
        set_modes(Mode::Standard, Mode::Standard);
        let b = |p: Profile, m| (p.budget(m).total / MIB, p.budget(m).gpu_optimal / MIB);
        assert_eq!(b(Profile::SeriesS, Mode::Advanced), (8_572, 8_032));
        assert_eq!(b(Profile::SeriesX, Mode::Standard), (10_208, 10_208));
        assert_eq!(b(Profile::SeriesX, Mode::Advanced), (13_312, 10_208));
        assert_eq!((Profile::SeriesS.console_mode(), Profile::SeriesX.console_mode()), (0x60, 0x64));
    }
}
