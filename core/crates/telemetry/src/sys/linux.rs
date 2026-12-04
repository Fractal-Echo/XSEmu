//! /proc readers, for tests and CI. Times are in clock ticks of 1/100 s (USER_HZ on Linux).

use std::collections::HashMap;
use std::time::Instant;

use super::{Raw, RawThread, core_load};
use crate::sampler::{ProcessMemory, SystemMemory};

const TICKS_PER_SECOND: f32 = 100.0;

pub(crate) struct Probe {
    cores: Vec<(u64, u64)>,
    threads: HashMap<u64, u64>,
    at: Instant,
}

impl Probe {
    pub fn new() -> Probe {
        Probe { cores: read_cores(), threads: read_threads().into_iter().map(|(t, _, ticks)| (t, ticks)).collect(), at: Instant::now() }
    }

    pub fn sample(&mut self) -> Raw {
        let now = Instant::now();
        let seconds = now.duration_since(self.at).as_secs_f32().max(1e-3);
        let cores_now = read_cores();
        let cores = cores_now.iter().enumerate().map(|(i, c)| core_load(self.cores.get(i).copied().unwrap_or(*c), *c)).collect();
        let mut seen = HashMap::new();
        let threads = read_threads()
            .into_iter()
            .map(|(tid, name, ticks)| {
                let before = self.threads.get(&tid).copied().unwrap_or(ticks);
                seen.insert(tid, ticks);
                RawThread { tid, os_name: Some(name), start: 0, load: ticks.saturating_sub(before) as f32 / TICKS_PER_SECOND / seconds }
            })
            .collect();
        self.cores = cores_now;
        self.threads = seen;
        self.at = now;
        Raw { cores, threads, process: read_process(), system: read_system() }
    }
}

pub(crate) fn current_tid() -> u64 {
    std::fs::read_link("/proc/thread-self").ok().and_then(|p| p.file_name()?.to_str()?.parse().ok()).unwrap_or(0)
}

pub(crate) fn current_thread() -> u64 {
    0
}

pub(crate) fn close_thread(_: u64) {}

pub(crate) fn duplicate_thread(_: u64) -> u64 {
    0
}

fn read_cores() -> Vec<(u64, u64)> {
    let stat = std::fs::read_to_string("/proc/stat").unwrap_or_default();
    stat.lines()
        .filter(|l| l.starts_with("cpu") && l.as_bytes().get(3).is_some_and(u8::is_ascii_digit))
        .map(|l| {
            let v: Vec<u64> = l.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
            let idle = v.get(3).copied().unwrap_or(0) + v.get(4).copied().unwrap_or(0);
            (idle, v.iter().sum())
        })
        .collect()
}

fn read_threads() -> Vec<(u64, String, u64)> {
    let Ok(dir) = std::fs::read_dir("/proc/self/task") else { return Vec::new() };
    dir.filter_map(|e| {
        let e = e.ok()?;
        let tid: u64 = e.file_name().to_str()?.parse().ok()?;
        let stat = std::fs::read_to_string(e.path().join("stat")).ok()?;
        let open = stat.find('(')?;
        let close = stat.rfind(')')?;
        let name = stat[open + 1..close].to_owned();
        let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        let utime: u64 = rest.get(11)?.parse().ok()?;
        let stime: u64 = rest.get(12)?.parse().ok()?;
        Some((tid, name, utime + stime))
    })
    .collect()
}

fn kb_field(text: &str, key: &str) -> u64 {
    text.lines().find_map(|l| l.strip_prefix(key)?.trim().trim_end_matches("kB").trim().parse::<u64>().ok()).unwrap_or(0) * 1024
}

fn read_process() -> ProcessMemory {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    ProcessMemory {
        private_bytes: kb_field(&status, "RssAnon:") + kb_field(&status, "VmSwap:"),
        working_set: kb_field(&status, "VmRSS:"),
        ..Default::default()
    }
}

fn read_system() -> SystemMemory {
    let m = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    SystemMemory {
        total: kb_field(&m, "MemTotal:"),
        available: kb_field(&m, "MemAvailable:"),
        commit_total: kb_field(&m, "Committed_AS:"),
        commit_limit: kb_field(&m, "CommitLimit:"),
    }
}

pub(crate) fn module_at(_: u64) -> Option<String> {
    None
}
