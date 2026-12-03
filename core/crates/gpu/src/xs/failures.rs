//! `gpu.log_failures`: every failing HRESULT a `d3d12_xs` or `xg_xs` entry point or method returns
//! is logged with the slot it was called through and its inputs, once per slot and result. On by
//! default while titles are brought up. Plain Rust.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

static ON: AtomicBool = AtomicBool::new(true);
static SEEN: Mutex<Option<HashSet<(&'static str, i32)>>> = Mutex::new(None);

pub fn set_log_failures(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// Passes `hr` back, logging it the first time `site` fails with it.
pub fn failed(hr: i32, site: &'static str, inputs: impl FnOnce() -> String) -> i32 {
    failed_in("d3d12_xs", hr, site, inputs)
}

/// [`failed`] for a site of the console module `module`.
pub fn failed_in(module: &str, hr: i32, site: &'static str, inputs: impl FnOnce() -> String) -> i32 {
    if hr < 0 && ON.load(Ordering::Relaxed) && first(site, hr) {
        let _scope = owner_scope(Owner::TitleGraphics);
        eprintln!("xsemu-core: {module}: {site} failed with {:#010x}: {}", hr as u32, inputs());
    }
    hr
}

fn first(site: &'static str, hr: i32) -> bool {
    let _scope = owner_scope(Owner::TitleGraphics);
    SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).insert((site, hr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_logged_once_per_site_and_result() {
        let mut asked = 0;
        let mut ask = || {
            asked += 1;
            String::new()
        };
        assert_eq!(failed(-1, "test::A", &mut ask), -1);
        assert_eq!(failed(-1, "test::A", &mut ask), -1);
        assert_eq!(failed(-2, "test::A", &mut ask), -2);
        assert_eq!(failed(0, "test::B", &mut ask), 0);
        assert_eq!(failed(1, "test::B", &mut ask), 1);
        assert_eq!(asked, 2, "success never logs; a repeat doesn't");
    }
}
