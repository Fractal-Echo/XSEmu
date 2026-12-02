//! The frame-time graph's scale: the top of the graph is the next of 20/40/80/160/... ms above
//! the worst recent frame, so the 16.7 and 33.3 ms lines stay readable and a spike doesn't flatten
//! everything else.

pub fn ceiling_ms(worst: f32) -> f32 {
    let mut top = 20.0;
    while top < worst && top < 10_000.0 {
        top *= 2.0;
    }
    top
}

/// Colour class of a frame time: at or under 60 fps, at or under 30 fps, slower.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Band {
    Fast,
    Ok,
    Slow,
}

pub fn band(ms: f32) -> Band {
    if ms <= 1000.0 / 60.0 + 0.5 {
        Band::Fast
    } else if ms <= 1000.0 / 30.0 + 0.5 {
        Band::Ok
    } else {
        Band::Slow
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ceiling_doubles_past_the_worst_frame() {
        assert_eq!(ceiling_ms(5.0), 20.0);
        assert_eq!(ceiling_ms(20.0), 20.0);
        assert_eq!(ceiling_ms(33.4), 40.0);
        assert_eq!(ceiling_ms(150.0), 160.0);
    }

    #[test]
    fn bands_follow_60_and_30_fps() {
        assert_eq!(band(16.0), Band::Fast);
        assert_eq!(band(25.0), Band::Ok);
        assert_eq!(band(40.0), Band::Slow);
    }
}
