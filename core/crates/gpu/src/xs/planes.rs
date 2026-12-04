//! The planes the title presents, as the screen shows them: what the composite (`blit.rs`) does
//! with each plane's colour space and format, and the newest frame's planes for the overlay, kept
//! only once the overlay has asked for them ([`newest`]).
//!
//! A plane's colour space is a `DXGI_COLOR_SPACE_TYPE`. The composite draws onto an sRGB, BT.709
//! target, so a plane in another RGB space is turned into that one: its transfer function undone
//! (gamma, linear or PQ), studio range widened to full, BT.2020 primaries converted to BT.709. A
//! YCbCr space, or one this doesn't know, is drawn as it is and named as such. The plane's format
//! decides only how many bits each value has: an sRGB or typeless format is read in its UNORM (or
//! float) form, since the colour space already says how the values encode.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// A plane's transfer function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transfer {
    /// Gamma 2.2 or 2.4, which the target's own encoding stands in for.
    Gamma,
    /// Linear (scRGB): 1.0 is the target's white.
    Linear,
    /// SMPTE ST 2084 (PQ), in nits.
    Pq,
}

/// How the composite reads a plane's values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Encoding {
    pub transfer: Transfer,
    /// BT.2020 primaries, else BT.709.
    pub bt2020: bool,
    /// Studio range (16 to 235 of 255), else full.
    pub studio: bool,
}

impl Encoding {
    /// Values the target takes as they are.
    pub fn is_target(self) -> bool {
        self == Encoding { transfer: Transfer::Gamma, bt2020: false, studio: false }
    }
}

/// The encoding of an RGB `DXGI_COLOR_SPACE_TYPE`; none for a YCbCr or unknown one.
pub fn encoding(color_space: u32) -> Option<Encoding> {
    let (transfer, bt2020, studio) = match color_space {
        0 => (Transfer::Gamma, false, false),
        1 => (Transfer::Linear, false, false),
        2 | 20 => (Transfer::Gamma, false, true),
        3 | 21 => (Transfer::Gamma, true, true),
        12 => (Transfer::Pq, true, false),
        14 => (Transfer::Pq, true, true),
        17 => (Transfer::Gamma, true, false),
        _ => return None,
    };
    Some(Encoding { transfer, bt2020, studio })
}

/// A short name for a `DXGI_COLOR_SPACE_TYPE`.
pub fn color_space_name(color_space: u32) -> String {
    let Some(e) = encoding(color_space) else { return format!("colour space {color_space}, drawn as it is") };
    let transfer = match (e.transfer, color_space) {
        (Transfer::Gamma, 20 | 21) => "G2.4",
        (Transfer::Gamma, _) => "G2.2",
        (Transfer::Linear, _) => "linear",
        (Transfer::Pq, _) => "PQ",
    };
    format!("{} {transfer} {}", if e.studio { "studio" } else { "full" }, if e.bt2020 { "BT.2020" } else { "BT.709" })
}

/// The DXGI format the composite views a plane of DXGI format `format` in.
pub fn view_format(format: u32) -> u32 {
    match format {
        // R32G32B32A32 and R16G16B16A16 typeless: their float forms.
        1 => 2,
        9 => 10,
        // R10G10B10A2 typeless.
        23 => 24,
        // R8G8B8A8 typeless and sRGB.
        27 | 29 => 28,
        // B8G8R8A8 typeless and sRGB.
        90 | 91 => 87,
        // B8G8R8X8 typeless and sRGB.
        92 | 93 => 88,
        f => f,
    }
}

/// One plane of the newest presented frame.
#[derive(Clone, Debug, PartialEq)]
pub struct Shown {
    pub width: u64,
    pub height: u32,
    /// The plane resource's DXGI format.
    pub format: u32,
    pub color_space: u32,
    pub flags: u32,
    pub scale_filter: u32,
    /// The part of the resource shown (left, top, right, bottom); none is all of it.
    pub source: Option<[i32; 4]>,
    /// Where on the screen, normalized (left, top, right, bottom).
    pub dest: [f32; 4],
}

static NEWEST: Mutex<(u64, Vec<Shown>)> = Mutex::new((0, Vec::new()));
static WATCHED: AtomicBool = AtomicBool::new(false);

/// Whether the overlay has asked for the planes, so each present should note them.
pub fn watched() -> bool {
    WATCHED.load(Ordering::Relaxed)
}

/// The title presented a frame of `planes`.
pub fn presented(planes: Vec<Shown>) {
    let mut newest = NEWEST.lock().unwrap_or_else(|e| e.into_inner());
    newest.0 += 1;
    newest.1 = planes;
}

/// How many frames the title has presented since the overlay first asked, and the newest one's
/// planes. The first call starts the noting.
pub fn newest() -> (u64, Vec<Shown>) {
    WATCHED.store(true, Ordering::Relaxed);
    NEWEST.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_rgb_colour_space_has_its_encoding_and_others_none() {
        assert!(encoding(0).unwrap().is_target());
        assert_eq!(encoding(12), Some(Encoding { transfer: Transfer::Pq, bt2020: true, studio: false }), "HDR10");
        assert_eq!(encoding(1), Some(Encoding { transfer: Transfer::Linear, bt2020: false, studio: false }), "scRGB");
        assert_eq!(encoding(2), Some(Encoding { transfer: Transfer::Gamma, bt2020: false, studio: true }));
        for ycbcr in [5, 8, 9, 13, 16, 18, 22] {
            assert_eq!(encoding(ycbcr), None, "{ycbcr}");
        }
        assert_eq!(color_space_name(12), "full PQ BT.2020");
        assert_eq!(color_space_name(20), "studio G2.4 BT.709");
        assert_eq!(color_space_name(9), "colour space 9, drawn as it is");
    }

    #[test]
    fn a_typeless_or_srgb_plane_is_viewed_in_its_plain_form() {
        assert_eq!(view_format(27), 28);
        assert_eq!(view_format(29), 28);
        assert_eq!(view_format(91), 87);
        assert_eq!(view_format(9), 10);
        assert_eq!(view_format(24), 24);
        assert_eq!(view_format(28), 28);
    }
}
