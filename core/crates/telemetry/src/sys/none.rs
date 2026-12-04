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

pub(crate) fn current_thread() -> u64 {
    0
}

pub(crate) fn close_thread(_: u64) {}

pub(crate) fn duplicate_thread(_: u64) -> u64 {
    0
}

pub(crate) fn module_at(_: u64) -> Option<String> {
    None
}
