//! xsemu-core.exe. In Phase 1, `run` starts the harness in place of a title, inside the launcher's
//! window when given `--host-hwnd`; `harness` opens it in a window of its own.

#[cfg(windows)]
mod app;
mod cli;
mod inspect;
#[cfg(any(windows, test))]
mod keys;
mod shaders;
#[cfg(windows)]
mod title;

use std::process::ExitCode;

use cli::Command;
use xsemu_settings::{Apply, Def, Kind};

#[global_allocator]
static ALLOC: xsemu_telemetry::alloc::TaggedAlloc<std::alloc::System> = xsemu_telemetry::alloc::TaggedAlloc::new(std::alloc::System);

pub const SETTINGS: &[Def] = &[Def {
    id: "telemetry.sample_hz",
    group: "Telemetry",
    label: "Samples per second",
    help: "How often CPU, threads, memory and the GPU are sampled.",
    kind: Kind::Int { min: 1, max: 20, default: 4, unit: "Hz" },
    apply: Apply::Live,
}];

/// Every module's settings, in the order the overlay lists them.
pub fn all_settings() -> Vec<Def> {
    let mut defs = Vec::new();
    #[cfg(windows)]
    defs.extend_from_slice(xsemu_gpu::SETTINGS);
    defs.extend_from_slice(xsemu_harness::SETTINGS);
    defs.extend_from_slice(xsemu_overlay::SETTINGS);
    defs.extend_from_slice(SETTINGS);
    defs
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match cli::parse(&args) {
        Ok(Command::Version) => {
            println!("{}", cli::version_line());
            ExitCode::SUCCESS
        }
        Ok(Command::Help) => {
            print!("{}", cli::HELP);
            ExitCode::SUCCESS
        }
        Ok(Command::WarmUp { progress_json }) => {
            if progress_json {
                println!(r#"{{"ev":"warmup_start","total":0,"full":false,"threads":0}}"#);
                println!(
                    r#"{{"ev":"warmup_done","built":0,"failed":0,"left":0,"too_big":0,"took_s":0.0,"complete":true,"cancelled":false,"code":0}}"#
                );
            } else {
                eprintln!("Nothing to warm up: this build runs the Phase 1 harness only.");
            }
            ExitCode::SUCCESS
        }
        Ok(Command::Run(opts)) => run(opts),
        Ok(Command::Inspect { path, map }) => match inspect::run(&path, map) {
            Ok(report) => {
                print!("{report}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("xsemu-core: {e}");
                ExitCode::FAILURE
            }
        },
        Ok(Command::Shaders { paths }) => match shaders::run(&paths) {
            Ok(report) => {
                print!("{report}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("xsemu-core: {e}");
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            eprintln!("xsemu-core: {e}\n\n{}", cli::HELP);
            ExitCode::from(2)
        }
    }
}

#[cfg(windows)]
fn run(opts: cli::RunOptions) -> ExitCode {
    let _title = opts.game.as_deref().and_then(title::reserve_early);
    app::run(opts)
}

#[cfg(not(windows))]
fn run(_opts: cli::RunOptions) -> ExitCode {
    eprintln!("xsemu-core runs on Windows only.");
    ExitCode::from(2)
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_setting_has_a_unique_id_and_a_valid_default() {
        let store = xsemu_settings::Store::new(super::all_settings()).unwrap();
        assert!(store.key::<bool>("gpu.raytracing").is_ok() || cfg!(not(windows)));
        assert!(store.key::<i64>("telemetry.sample_hz").is_ok());
        assert!(store.key::<f64>("overlay.scale").is_ok());
    }
}
