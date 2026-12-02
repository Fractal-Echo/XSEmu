//! The shell (docs/core/ARCHITECTURE.md, section 2): the Core's child window inside the launcher's
//! in-game view, the JSON-lines control pipe of docs/launcher-protocol.md, and the crash handler
//! that sends the pipe's last line.
//!
//! The window lives on its own thread, which only pumps messages: a Core window and a launcher
//! window share an input queue across processes, so a blocked window thread would hang the
//! launcher.

pub mod crash;
#[cfg(windows)]
pub mod pipe;
pub mod protocol;
#[cfg(windows)]
pub mod window;

/// The largest centred rectangle of `aspect` (width / height) inside a `width` x `height` area:
/// (x, y, w, h). The launcher paints the bars around it.
pub fn letterbox(width: i32, height: i32, aspect: f64) -> (i32, i32, i32, i32) {
    if width <= 0 || height <= 0 {
        return (0, 0, width.max(0), height.max(0));
    }
    let (w, h) = if f64::from(width) / f64::from(height) > aspect {
        (((f64::from(height) * aspect).round() as i32).min(width), height)
    } else {
        (width, ((f64::from(width) / aspect).round() as i32).min(height))
    };
    ((width - w) / 2, (height - h) / 2, w, h)
}

#[cfg(test)]
mod tests {
    use super::letterbox;

    #[test]
    fn letterbox_keeps_16_9_centred() {
        let a = 16.0 / 9.0;
        assert_eq!(letterbox(1920, 1080, a), (0, 0, 1920, 1080));
        assert_eq!(letterbox(2560, 1080, a), (320, 0, 1920, 1080));
        assert_eq!(letterbox(1280, 1024, a), (0, 152, 1280, 720));
        assert_eq!(letterbox(0, 100, a), (0, 0, 0, 100));
    }
}
