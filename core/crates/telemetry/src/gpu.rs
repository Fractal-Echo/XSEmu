//! What the GPU side reports: the adapter, its memory as DXGI sees it, and busy time per frame
//! from timestamp pairs. The gpu crate registers a [`GpuProbe`] and the sampler reads it.

use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AdapterInfo {
    pub name: String,
    pub vendor_id: u32,
    pub dedicated_vram: u64,
}

impl AdapterInfo {
    pub fn vendor(&self) -> &'static str {
        match self.vendor_id {
            0x10de => "NVIDIA",
            0x1002 => "AMD",
            0x8086 => "Intel",
            0x1414 => "Microsoft",
            _ => "unknown",
        }
    }
}

/// DXGI's view of the adapter's memory: "local" is VRAM, "non-local" is system memory the GPU maps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuMemory {
    pub local_usage: u64,
    pub local_budget: u64,
    pub nonlocal_usage: u64,
    pub nonlocal_budget: u64,
}

pub trait GpuProbe: Send + Sync {
    fn adapter(&self) -> AdapterInfo;
    fn memory(&self) -> GpuMemory;
}

static PROBE: Mutex<Option<Arc<dyn GpuProbe>>> = Mutex::new(None);

pub fn register_probe(probe: Arc<dyn GpuProbe>) {
    *PROBE.lock().unwrap_or_else(|e| e.into_inner()) = Some(probe);
}

pub fn probe() -> Option<Arc<dyn GpuProbe>> {
    PROBE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// GPU busy time from timestamp spans (ticks): the length of their union, so work overlapping on
/// two queues counts once.
pub fn busy_ticks(spans: &mut [(u64, u64)]) -> u64 {
    spans.sort_unstable();
    let mut busy = 0;
    let mut current: Option<(u64, u64)> = None;
    for &(begin, end) in spans.iter() {
        if end <= begin {
            continue;
        }
        current = match current {
            Some((b, e)) if begin <= e => Some((b, e.max(end))),
            Some((b, e)) => {
                busy += e - b;
                Some((begin, end))
            }
            None => Some((begin, end)),
        };
    }
    busy + current.map_or(0, |(b, e)| e - b)
}

pub fn ticks_to_ms(ticks: u64, frequency: u64) -> f32 {
    if frequency == 0 { 0.0 } else { (ticks as f64 * 1000.0 / frequency as f64) as f32 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_time_is_the_union_of_spans() {
        let mut spans = vec![(10, 20), (15, 30), (40, 50), (45, 46), (60, 60)];
        assert_eq!(busy_ticks(&mut spans), 30);
        assert_eq!(busy_ticks(&mut []), 0);
    }

    #[test]
    fn ticks_convert_with_the_queue_frequency() {
        assert_eq!(ticks_to_ms(1_000_000, 1_000_000_000), 1.0);
        assert_eq!(ticks_to_ms(5, 0), 0.0);
    }
}
