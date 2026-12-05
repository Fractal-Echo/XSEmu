//! The command line. `run` and `warm-up --progress-json` are the launcher's
//! (docs/launcher-protocol.md); the launcher checks `--version` and `--help` before it starts a
//! build.

use std::path::{Component, PathBuf};
use std::time::Duration;

pub const HELP: &str = "\
XSEmu Core (in development: runs a title's own code up to the first function the Core lacks)

Usage:
  xsemu-core run [--host-hwnd <hex>] [--control-pipe <name>] [--settings <file>] [--sandbox <dir>] [--warp]
                 [--grab <folder> [--grab-at <s,s,...>]] <game folder> [-- args]
      Runs the title the folder's MicrosoftGame.config starts: its executable mapped, bound and
      started, its entry point on the title's main thread. A folder with no package runs the
      harness in its place. The title reads its package and nothing else of the PC's: every
      other path it names, and everything it writes, goes under the sandbox (default: run-sandbox
      beside xsemu-core.exe), and it runs at low integrity, so Windows refuses its writes anywhere
      else. With --host-hwnd it draws inside that window
      (the launcher's in-game view); with --control-pipe it speaks the launcher protocol on
      \\\\.\\pipe\\<name>.
  xsemu-core harness [--settings <file>] [--warp] [--overlay]
      The harness in a window of its own, with F3 toggling the overlay.
  xsemu-core inspect [--map] <exe | game folder>
      What the loader makes of a title: its package (MicrosoftGame.config and the executable it
      starts), sections, relocations, TLS, and every import it needs by module. With --map the
      image is mapped into this process as a title's would be. Runs nothing.
  xsemu-core shaders <file | folder>...
      The shader census: every shader container in these files (or embedded in them), by form, stage and wave
      size, and the ones that fail to parse by reason. Prints counts only.
  xsemu-core warm-up [--full] [--progress-json] [--settings <file>] [--sandbox <dir>] [--threads <n>] [--warp] [<game folder>]
      Builds the title's pipelines before it runs: each one its pipeline record (written by every run into
      the sandbox) says a run bound, in the order it first did, translated and compiled into the caches the
      next run reads. One either cache holds costs a lookup, so running it again goes on where it stopped.
      --threads compile threads (default 8). With --progress-json, stdout carries the launcher's warm-up
      lines and stdin takes {\"cmd\":\"cancel\"}. No game folder, or no record yet: an empty, complete warm-up.
  xsemu-core --version | --help

Options:
  --settings <file>  a TOML profile of settings ([gpu] raytracing = false, ...)
  --warp             use the WARP software adapter instead of the GPU
  --overlay          start with the overlay shown
  --grab <folder>    write PNGs of the window as presented (the title's frame and the overlay)
                     into this folder of the sandbox: at the --grab-at times, in seconds from the
                     start, when the run stops, and at a crash (setting telemetry.grab: into
                     xsemu-grabs). Only the sandbox is writable once the title runs.
  --input-script <file>
                     press the Core's own gamepad and keyboard as the file says, one step a line:
                     `5s pad A`, `+2s pad dpad_down hold 0.5`, `present 900 key Enter`,
                     `80s text \"abc\"`; seconds count from the start, as --grab-at's do
";

pub fn version_line() -> String {
    format!("XSEmu Core {}", env!("CARGO_PKG_VERSION"))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunOptions {
    pub host_hwnd: Option<isize>,
    pub control_pipe: Option<String>,
    pub settings: Option<PathBuf>,
    pub warp: bool,
    pub overlay: bool,
    /// The game folder the launcher passed: the title runs from its package.
    pub game: Option<PathBuf>,
    /// Where the title's files go: everything it writes, and every path outside its package.
    pub sandbox: Option<PathBuf>,
    /// The sandbox's folder frame grabs go in, and the times into the run they are taken at.
    pub grab: Option<PathBuf>,
    pub grab_at: Vec<Duration>,
    /// A script of gamepad and keyboard input to play into the Core's GameInput.
    pub input_script: Option<PathBuf>,
}

/// `warm-up`'s options.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WarmUpOptions {
    pub full: bool,
    pub progress_json: bool,
    pub settings: Option<PathBuf>,
    pub sandbox: Option<PathBuf>,
    pub warp: bool,
    /// Compile threads; 0 for the warm-up's default.
    pub threads: usize,
    pub game: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Version,
    Help,
    WarmUp(WarmUpOptions),
    Run(RunOptions),
    Inspect { path: PathBuf, map: bool },
    Shaders { paths: Vec<PathBuf> },
}

pub fn parse(args: &[String]) -> Result<Command, String> {
    let Some(first) = args.first() else { return Ok(Command::Help) };
    match first.as_str() {
        "--version" | "-V" | "version" => Ok(Command::Version),
        "--help" | "-h" | "help" => Ok(Command::Help),
        "warm-up" => {
            let mut o = WarmUpOptions::default();
            let mut it = args[1..].iter();
            while let Some(a) = it.next() {
                let mut value = |name: &str| it.next().cloned().ok_or_else(|| format!("{name} needs a value"));
                match a.as_str() {
                    "--full" => o.full = true,
                    "--progress-json" => o.progress_json = true,
                    "--warp" => o.warp = true,
                    "--settings" => o.settings = Some(PathBuf::from(value("--settings")?)),
                    "--sandbox" => o.sandbox = Some(PathBuf::from(value("--sandbox")?)),
                    "--threads" => {
                        let v = value("--threads")?;
                        o.threads = v.parse().ok().filter(|&n| n > 0).ok_or_else(|| format!("--threads: {v} isn't a count of threads"))?;
                    }
                    s if s.starts_with("--") => return Err(format!("unknown option {s}")),
                    s if o.game.is_none() => o.game = Some(PathBuf::from(s)),
                    _ => return Err("warm-up takes one game folder".into()),
                }
            }
            Ok(Command::WarmUp(o))
        }
        "inspect" => match &args[1..] {
            [path] if !path.starts_with("--") => Ok(Command::Inspect { path: PathBuf::from(path), map: false }),
            [flag, path] if flag == "--map" && !path.starts_with("--") => Ok(Command::Inspect { path: PathBuf::from(path), map: true }),
            _ => Err("inspect takes one executable or game folder".into()),
        },
        "shaders" => match &args[1..] {
            [] => Err("shaders takes one or more files or folders".into()),
            paths if paths.iter().any(|p| p.starts_with("--")) => Err("shaders takes no options".into()),
            paths => Ok(Command::Shaders { paths: paths.iter().map(PathBuf::from).collect() }),
        },
        "run" | "harness" => {
            let mut o = RunOptions::default();
            let mut it = args[1..].iter();
            while let Some(a) = it.next() {
                let mut value = |name: &str| it.next().cloned().ok_or_else(|| format!("{name} needs a value"));
                match a.as_str() {
                    "--host-hwnd" => {
                        let v = value("--host-hwnd")?;
                        let hex = v.trim_start_matches("0x").trim_start_matches("0X");
                        o.host_hwnd = Some(isize::from_str_radix(hex, 16).map_err(|_| format!("--host-hwnd: {v} isn't hex"))?);
                    }
                    "--control-pipe" => o.control_pipe = Some(value("--control-pipe")?),
                    "--settings" => o.settings = Some(PathBuf::from(value("--settings")?)),
                    "--sandbox" => o.sandbox = Some(PathBuf::from(value("--sandbox")?)),
                    "--grab" => {
                        let v = PathBuf::from(value("--grab")?);
                        let inside = v.components().next().is_some() && v.components().all(|c| matches!(c, Component::Normal(_)));
                        if !inside {
                            return Err("--grab names a folder inside the sandbox".into());
                        }
                        o.grab = Some(v);
                    }
                    "--input-script" => o.input_script = Some(PathBuf::from(value("--input-script")?)),
                    "--grab-at" => o.grab_at = seconds(&value("--grab-at")?).ok_or("--grab-at takes seconds: 5,30,90")?,
                    "--warp" => o.warp = true,
                    "--overlay" => o.overlay = true,
                    "--" => break,
                    s if s.starts_with("--") => return Err(format!("unknown option {s}")),
                    s => {
                        if o.game.is_none() {
                            o.game = Some(PathBuf::from(s));
                        }
                    }
                }
            }
            Ok(Command::Run(o))
        }
        other => Err(format!("unknown command {other}")),
    }
}

/// `5,30,90` as times.
fn seconds(s: &str) -> Option<Vec<Duration>> {
    s.split(',').map(|t| t.trim().parse::<f64>().ok().filter(|v| *v >= 0.0).and_then(|v| Duration::try_from_secs_f64(v).ok())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn the_launchers_run_line_parses() {
        let c = parse(&args(&["run", "--host-hwnd", "1a2b", "--control-pipe", "xsemu-42-1", r"D:\Games\T", "--", "x"])).unwrap();
        assert_eq!(
            c,
            Command::Run(RunOptions {
                host_hwnd: Some(0x1a2b),
                control_pipe: Some("xsemu-42-1".into()),
                game: Some(r"D:\Games\T".into()),
                ..Default::default()
            })
        );
        assert!(matches!(parse(&args(&["run", "--host-hwnd", "0xff"])), Ok(Command::Run(RunOptions { host_hwnd: Some(255), .. }))));
        assert!(parse(&args(&["run", "--host-hwnd", "zz"])).is_err());
        assert!(parse(&args(&["run", "--bogus"])).is_err());
        assert!(matches!(
            parse(&args(&["run", "--grab", "grabs/run-1", "--grab-at", "5, 0.5", "T"])),
            Ok(Command::Run(RunOptions { grab: Some(_), grab_at, .. })) if grab_at == [Duration::from_secs(5), Duration::from_millis(500)]
        ));
        assert!(matches!(
            parse(&args(&["run", "--input-script", r"D:\core-next\menus.txt", "--grab-at", "5", "T"])),
            Ok(Command::Run(RunOptions { input_script: Some(f), grab_at, .. })) if f == std::path::Path::new(r"D:\core-next\menus.txt") && grab_at.len() == 1
        ));
        assert!(parse(&args(&["run", "--input-script"])).is_err());
        assert!(parse(&args(&["run", "--grab-at", "5,x", "T"])).is_err());
        assert!(parse(&args(&["run", "--grab-at", "1e30", "T"])).is_err());
        assert!(parse(&args(&["run", "--grab-at", "inf", "T"])).is_err());
        for outside in ["/g", "../g", "a/../../g", ""] {
            assert!(parse(&args(&["run", "--grab", outside, "T"])).is_err(), "{outside}");
        }
        assert!(parse(&args(&["run", "--grab-at", "-1", "T"])).is_err());
        assert!(matches!(
            parse(&args(&["run", "--sandbox", r"D:\s", r"D:\Games\T"])),
            Ok(Command::Run(RunOptions { sandbox: Some(s), game: Some(_), .. })) if s == std::path::Path::new(r"D:\s")
        ));
    }

    #[test]
    fn the_launcher_recognises_this_build() {
        assert!(version_line().starts_with("XSEmu "));
        assert!(HELP.contains("--control-pipe") && HELP.contains("--progress-json"));
        let warm = |o: WarmUpOptions| Ok(Command::WarmUp(o));
        assert_eq!(parse(&args(&["warm-up", "--progress-json"])), warm(WarmUpOptions { progress_json: true, ..Default::default() }));
        assert_eq!(
            parse(&args(&["warm-up", "--full", "--progress-json", "--settings", "s.toml", "--threads", "6", r"D:\Games\T"])),
            warm(WarmUpOptions {
                full: true,
                progress_json: true,
                settings: Some("s.toml".into()),
                threads: 6,
                game: Some(r"D:\Games\T".into()),
                ..Default::default()
            })
        );
        assert!(parse(&args(&["warm-up", "--threads", "0", "T"])).is_err());
        assert!(parse(&args(&["warm-up", "T", "U"])).is_err());
        assert!(parse(&args(&["warm-up", "--bogus"])).is_err());
        assert_eq!(parse(&[]), Ok(Command::Help));
        assert_eq!(parse(&args(&["inspect", "T.exe"])), Ok(Command::Inspect { path: "T.exe".into(), map: false }));
        assert_eq!(parse(&args(&["inspect", "--map", "T"])), Ok(Command::Inspect { path: "T".into(), map: true }));
        assert!(parse(&args(&["inspect"])).is_err());
        assert_eq!(parse(&args(&["shaders", "a", "b"])), Ok(Command::Shaders { paths: vec!["a".into(), "b".into()] }));
        assert!(parse(&args(&["shaders"])).is_err());
        assert!(parse(&args(&["shaders", "--json", "a"])).is_err());
    }
}
