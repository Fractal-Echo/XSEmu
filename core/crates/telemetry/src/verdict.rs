//! The current bottleneck, from one second of samples. A pure function with fixed thresholds, so
//! it's tested here and behaves the same in every build. Rules are checked in order, and the
//! first that holds wins (docs/core/ARCHITECTURE.md, section 4.4).

use crate::frames::FrameStats;
use crate::gpu::GpuMemory;
use crate::thread::Role;

pub const BUSY: f32 = 0.90;
pub const RAM_FREE_FLOOR: f64 = 0.05;
pub const COMMIT_CEILING: f64 = 0.95;
/// Within this share of the pacing interval, a frame counts as paced rather than late.
pub const PACE_SLACK: f32 = 0.05;

#[derive(Clone, Debug, PartialEq)]
pub struct ThreadLoad {
    pub tid: u64,
    pub name: String,
    pub role: Role,
    /// Share of one core, 0..1.
    pub load: f32,
}

#[derive(Clone, Debug, Default)]
pub struct Inputs {
    pub frame: FrameStats,
    /// The interval presents are paced to (the refresh with vsync on, or the frame cap), if any.
    pub pace_ms: Option<f32>,
    /// Mean GPU busy time per frame (NaN when unknown).
    pub gpu_ms: f32,
    pub cores: Vec<f32>,
    pub threads: Vec<ThreadLoad>,
    pub gpu_memory: Option<GpuMemory>,
    pub ram_total: u64,
    pub ram_available: u64,
    pub commit_total: u64,
    pub commit_limit: u64,
    /// Draws that found their pipeline not ready, over the last second.
    pub pipeline_waits: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    NoFrames,
    VramOverBudget,
    RamPressure,
    GpuBound,
    ThreadBound,
    CpuBound,
    ShaderCompiles,
    PresentLimited,
    Balanced,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub kind: Kind,
    pub headline: String,
    /// The numbers it decided on.
    pub evidence: String,
}

const MB: f64 = 1024.0 * 1024.0;

pub fn judge(i: &Inputs) -> Verdict {
    let v = |kind, headline: String, evidence: String| Verdict { kind, headline, evidence };
    let frame = i.frame.mean_ms;
    if i.frame.frames == 0 || frame <= 0.0 {
        return v(Kind::NoFrames, "No frames yet".into(), "nothing presented in the last second".into());
    }
    if let Some(m) = i.gpu_memory
        && m.local_budget > 0
        && m.local_usage > m.local_budget
    {
        return v(
            Kind::VramOverBudget,
            "VRAM over budget: the driver is paging".into(),
            format!("{:.0} of {:.0} MB", m.local_usage as f64 / MB, m.local_budget as f64 / MB),
        );
    }
    if i.ram_total > 0 && (i.ram_available as f64) < i.ram_total as f64 * RAM_FREE_FLOOR {
        return v(
            Kind::RamPressure,
            "RAM pressure: Windows is short of free memory".into(),
            format!("{:.0} MB free of {:.0} MB", i.ram_available as f64 / MB, i.ram_total as f64 / MB),
        );
    }
    if i.commit_limit > 0 && i.commit_total as f64 > i.commit_limit as f64 * COMMIT_CEILING {
        return v(
            Kind::RamPressure,
            "Commit near the limit".into(),
            format!("{:.0} of {:.0} MB committed", i.commit_total as f64 / MB, i.commit_limit as f64 / MB),
        );
    }
    let paced = i.pace_ms.is_some_and(|p| p > 0.0 && frame <= p * (1.0 + PACE_SLACK));
    if i.gpu_ms.is_finite() && i.gpu_ms >= frame * BUSY && !paced {
        return v(Kind::GpuBound, "GPU-bound".into(), format!("GPU busy {:.1} of {:.1} ms", i.gpu_ms, frame));
    }
    if let Some(t) = i.threads.iter().filter(|t| t.load >= BUSY).max_by(|a, b| a.load.total_cmp(&b.load))
        && !paced
    {
        let whose = if t.role.is_title() { "title thread" } else { "Core thread" };
        return v(
            Kind::ThreadBound,
            format!("CPU-bound on {whose} {}", t.name),
            format!("{} ({}) at {:.0}% of a core", t.name, t.role.label(), t.load * 100.0),
        );
    }
    let cpu = mean(&i.cores);
    if cpu >= BUSY && !paced {
        return v(Kind::CpuBound, "CPU-bound on all cores".into(), format!("mean core load {:.0}%", cpu * 100.0));
    }
    if i.pipeline_waits > 0 {
        return v(
            Kind::ShaderCompiles,
            "Shader compiles".into(),
            format!("{} draws waited for a pipeline in the last second", i.pipeline_waits),
        );
    }
    if let Some(p) = i.pace_ms.filter(|_| paced) {
        return v(Kind::PresentLimited, "Present-limited (vsync or frame cap)".into(), format!("{frame:.1} ms frames paced to {p:.1} ms"));
    }
    let busiest = i.threads.iter().map(|t| t.load).fold(0.0, f32::max);
    let gpu_share = if i.gpu_ms.is_finite() { i.gpu_ms / frame } else { 0.0 };
    let (side, share) = if gpu_share >= busiest { ("GPU", gpu_share) } else { ("CPU", busiest) };
    v(Kind::Balanced, format!("No bottleneck; most loaded: {side}"), format!("{side} at {:.0}%, frame {frame:.1} ms", share * 100.0))
}

fn mean(xs: &[f32]) -> f32 {
    if xs.is_empty() { 0.0 } else { xs.iter().sum::<f32>() / xs.len() as f32 }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    fn base() -> Inputs {
        Inputs {
            frame: FrameStats { frames: 60, mean_ms: 16.7, ..FrameStats::default() },
            gpu_ms: 8.0,
            cores: vec![0.3; 8],
            threads: vec![ThreadLoad { tid: 1, name: "title/0".into(), role: Role::Title, load: 0.3 }],
            ram_total: 16 * GB,
            ram_available: 6 * GB,
            commit_total: 20 * GB,
            commit_limit: 32 * GB,
            ..Inputs::default()
        }
    }

    #[test]
    fn no_frames_comes_first() {
        let i = Inputs::default();
        assert_eq!(judge(&i).kind, Kind::NoFrames);
    }

    #[test]
    fn vram_over_budget_beats_everything_else() {
        let mut i = base();
        i.gpu_ms = 16.7;
        i.gpu_memory = Some(GpuMemory { local_usage: 9 * GB, local_budget: 8 * GB, ..GpuMemory::default() });
        assert_eq!(judge(&i).kind, Kind::VramOverBudget);
    }

    #[test]
    fn low_free_ram_and_commit_are_pressure() {
        let mut i = base();
        i.ram_available = GB / 2;
        assert_eq!(judge(&i).kind, Kind::RamPressure);
        let mut i = base();
        i.commit_total = 31 * GB;
        assert_eq!(judge(&i).kind, Kind::RamPressure);
    }

    #[test]
    fn a_busy_gpu_is_gpu_bound() {
        let mut i = base();
        i.frame.mean_ms = 33.0;
        i.gpu_ms = 31.0;
        let v = judge(&i);
        assert_eq!(v.kind, Kind::GpuBound);
        assert!(v.evidence.contains("31.0"));
    }

    #[test]
    fn one_saturated_thread_is_named_with_its_side() {
        let mut i = base();
        i.frame.mean_ms = 40.0;
        i.threads.push(ThreadLoad { tid: 2, name: "gpu.submit/0".into(), role: Role::GpuSubmit, load: 0.97 });
        let v = judge(&i);
        assert_eq!(v.kind, Kind::ThreadBound);
        assert!(v.headline.contains("Core thread gpu.submit/0"), "{}", v.headline);
        i.threads[0].load = 0.99;
        assert!(judge(&i).headline.contains("title thread title/0"));
    }

    #[test]
    fn all_cores_busy_is_cpu_bound() {
        let mut i = base();
        i.cores = vec![0.95; 8];
        assert_eq!(judge(&i).kind, Kind::CpuBound);
    }

    #[test]
    fn pipeline_waits_are_reported_before_pacing() {
        let mut i = base();
        i.pipeline_waits = 3;
        i.pace_ms = Some(16.7);
        assert_eq!(judge(&i).kind, Kind::ShaderCompiles);
    }

    #[test]
    fn frames_at_the_pace_are_present_limited_even_with_a_busy_gpu() {
        let mut i = base();
        i.pace_ms = Some(16.67);
        i.gpu_ms = 16.0;
        assert_eq!(judge(&i).kind, Kind::PresentLimited);
        i.frame.mean_ms = 25.0;
        i.gpu_ms = 24.0;
        assert_eq!(judge(&i).kind, Kind::GpuBound);
    }

    #[test]
    fn otherwise_balanced_names_the_busier_side() {
        let v = judge(&base());
        assert_eq!(v.kind, Kind::Balanced);
        assert!(v.headline.contains("GPU"), "{}", v.headline);
    }
}
