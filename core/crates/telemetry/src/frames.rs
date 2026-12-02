//! Frame intervals from presents, with the CPU and GPU time of each frame.

use std::time::Instant;

pub const CAPACITY: usize = 512;

/// A frame interval of 100 ms or more is a stall.
pub const STALL_MS: f32 = 100.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Frame {
    /// Time since the previous present; NaN for the first present and the first after a pause.
    pub interval_ms: f32,
    /// CPU time the present thread spent building this frame.
    pub cpu_ms: f32,
    /// GPU busy time for the frame, once its timestamps are read back (NaN until then).
    pub gpu_ms: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameStats {
    pub frames: usize,
    pub fps: f32,
    pub mean_ms: f32,
    pub p50_ms: f32,
    pub p99_ms: f32,
    pub worst_ms: f32,
    pub stalls: usize,
    pub gpu_mean_ms: f32,
    pub cpu_mean_ms: f32,
}

pub struct Frames {
    ring: Box<[Frame; CAPACITY]>,
    /// Frames ever presented; the newest is at (presented - 1) % CAPACITY.
    presented: u64,
    last: Option<Instant>,
}

impl Default for Frames {
    fn default() -> Self {
        Frames::new()
    }
}

impl Frames {
    pub fn new() -> Frames {
        Frames { ring: Box::new([Frame::default(); CAPACITY]), presented: 0, last: None }
    }

    /// Records a present and returns the frame's number, for [`Frames::set_gpu`] later.
    pub fn present(&mut self, now: Instant, cpu_ms: f32) -> u64 {
        let interval_ms = self.last.map_or(f32::NAN, |l| now.duration_since(l).as_secs_f32() * 1000.0);
        self.last = Some(now);
        let n = self.presented;
        self.ring[slot(n)] = Frame { interval_ms, cpu_ms, gpu_ms: f32::NAN };
        self.presented += 1;
        n
    }

    /// Fills in a frame's GPU time when its timestamps are read back. Ignored once the frame has
    /// left the ring.
    pub fn set_gpu(&mut self, frame: u64, gpu_ms: f32) {
        if frame < self.presented && self.presented - frame <= CAPACITY as u64 {
            self.ring[slot(frame)].gpu_ms = gpu_ms;
        }
    }

    /// Forgets the last present, so a deliberate pause doesn't show up as a frame interval.
    pub fn pause(&mut self) {
        self.last = None;
    }

    pub fn presented(&self) -> u64 {
        self.presented
    }

    /// The last `n` frames with an interval, oldest first: the first present, and the first after a
    /// pause, have none and are skipped.
    pub fn recent(&self, n: usize) -> Vec<Frame> {
        let have = self.presented.min(CAPACITY as u64);
        let mut out: Vec<Frame> =
            (1..=have).map(|back| self.ring[slot(self.presented - back)]).filter(|f| f.interval_ms.is_finite()).take(n).collect();
        out.reverse();
        out
    }

    /// Stats over the frames presented in the last `window_ms` of frame time.
    pub fn stats(&self, window_ms: f32) -> FrameStats {
        let mut frames = Vec::new();
        let mut total = 0.0;
        for f in self.recent(CAPACITY).into_iter().rev() {
            if total >= window_ms && !frames.is_empty() {
                break;
            }
            total += f.interval_ms;
            frames.push(f);
        }
        stats_of(&frames)
    }
}

fn slot(n: u64) -> usize {
    (n % CAPACITY as u64) as usize
}

pub fn stats_of(frames: &[Frame]) -> FrameStats {
    if frames.is_empty() {
        return FrameStats::default();
    }
    let mut intervals: Vec<f32> = frames.iter().map(|f| f.interval_ms).collect();
    intervals.sort_by(f32::total_cmp);
    let total: f32 = intervals.iter().sum();
    let n = intervals.len();
    let pick = |q: f32| intervals[((n as f32 - 1.0) * q).round() as usize];
    let gpu: Vec<f32> = frames.iter().map(|f| f.gpu_ms).filter(|g| g.is_finite()).collect();
    FrameStats {
        frames: n,
        fps: if total > 0.0 { n as f32 * 1000.0 / total } else { 0.0 },
        mean_ms: total / n as f32,
        p50_ms: pick(0.5),
        p99_ms: pick(0.99),
        worst_ms: intervals[n - 1],
        stalls: intervals.iter().filter(|i| **i >= STALL_MS).count(),
        gpu_mean_ms: if gpu.is_empty() { f32::NAN } else { gpu.iter().sum::<f32>() / gpu.len() as f32 },
        cpu_mean_ms: frames.iter().map(|f| f.cpu_ms).sum::<f32>() / n as f32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn run(frames: &mut Frames, start: Instant, intervals_ms: &[u64]) -> Instant {
        let mut t = start;
        frames.present(t, 1.0);
        for ms in intervals_ms {
            t += Duration::from_millis(*ms);
            frames.present(t, 2.0);
        }
        t
    }

    #[test]
    fn stats_cover_the_window_and_count_stalls() {
        let mut f = Frames::new();
        let mut intervals = vec![16; 60];
        intervals.push(120);
        run(&mut f, Instant::now(), &intervals);
        let s = f.stats(1000.0);
        assert!(s.frames >= 55 && s.frames <= 61, "{s:?}");
        assert_eq!(s.stalls, 1);
        assert!((s.worst_ms - 120.0).abs() < 0.5);
        assert!((s.p50_ms - 16.0).abs() < 0.5);
        assert!((s.cpu_mean_ms - 2.0).abs() < 1e-6);
    }

    #[test]
    fn the_first_present_has_no_interval_and_gpu_time_is_filled_later() {
        let mut f = Frames::new();
        let t = Instant::now();
        let first = f.present(t, 1.0);
        assert!(f.recent(10).is_empty());
        let second = f.present(t + Duration::from_millis(10), 1.0);
        f.set_gpu(second, 4.0);
        f.set_gpu(first, 9.0);
        let r = f.recent(10);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].gpu_ms, 4.0);
        assert_eq!(f.stats(1000.0).gpu_mean_ms, 4.0);
    }

    #[test]
    fn a_pause_is_not_a_frame_interval() {
        let mut f = Frames::new();
        let t = run(&mut f, Instant::now(), &[16, 16]);
        f.pause();
        let t = t + Duration::from_secs(5);
        f.present(t, 1.0);
        f.present(t + Duration::from_millis(16), 1.0);
        let s = f.stats(1000.0);
        assert_eq!(s.frames, 3);
        assert_eq!(s.stalls, 0);
        assert!(s.worst_ms < 20.0);
    }

    #[test]
    fn the_ring_wraps_and_drops_late_gpu_times() {
        let mut f = Frames::new();
        let mut t = Instant::now();
        for _ in 0..(CAPACITY * 2) {
            t += Duration::from_millis(5);
            f.present(t, 0.0);
        }
        f.set_gpu(0, 1.0);
        assert_eq!(f.recent(CAPACITY * 4).len(), CAPACITY);
        assert!(f.recent(CAPACITY).iter().all(|x| x.gpu_ms.is_nan()));
    }
}
