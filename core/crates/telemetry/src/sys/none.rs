use super::Raw;

pub(crate) struct Probe;

impl Probe {
    pub fn new() -> Probe {
        Probe
    }

    pub fn sample(&mut self) -> Raw {
        Raw { cores: Vec::new(), threads: Vec::new(), process: Default::default(), system: Default::default() }
    }
}

pub(crate) fn current_tid() -> u64 {
    0
}
