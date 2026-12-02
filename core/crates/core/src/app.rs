//! The Windows main loop: window thread, present thread (this one), sampler thread, control pipe.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use xsemu_gpu::device::Gpu;
use xsemu_gpu::present::Presenter;
use xsemu_harness::gpu::GpuWork;
use xsemu_harness::workload::Workload;
use xsemu_overlay::{FrameInfo, Input, Overlay};
use xsemu_settings::{Key, Source, Store};
use xsemu_shell::pipe::Pipe;
use xsemu_shell::protocol::{self, Command, ExitReason, State};
use xsemu_shell::window::{Event, Window};
use xsemu_telemetry::sampler::{self, Sampler};
use xsemu_telemetry::thread::{Role, register_current};

use crate::cli::RunOptions;
use crate::keys;

const MB: u64 = 1 << 20;

struct Keys {
    vsync: Key<bool>,
    frame_cap: Key<i64>,
    sample_hz: Key<i64>,
}

pub fn run(opts: RunOptions) -> ExitCode {
    let _me = register_current("present", Role::Present);
    let pipe = match &opts.control_pipe {
        Some(name) => match Pipe::connect(name) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("xsemu-core: can't connect to the launcher's pipe {name}: {e}");
                return ExitCode::from(3);
            }
        },
        None => None,
    };
    let _crash = xsemu_shell::crash::install(pipe.as_ref());
    let send = |line: String| {
        if let Some(p) = &pipe {
            p.send(&line);
        }
    };
    match main_loop(&opts, pipe.as_ref(), &send) {
        Ok(reason) => {
            send(protocol::exit(0, reason, ""));
            ExitCode::SUCCESS
        }
        Err(e) => {
            let reason = if e.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED {
                ExitReason::DeviceRemoved
            } else {
                ExitReason::Error
            };
            eprintln!("xsemu-core: {e}");
            send(protocol::exit(e.code().0, reason, &e.message()));
            ExitCode::from(1)
        }
    }
}

fn main_loop(opts: &RunOptions, pipe: Option<&Pipe>, send: &dyn Fn(String)) -> windows::core::Result<ExitReason> {
    let invalid = |e: xsemu_settings::Error| windows::core::Error::new(windows::Win32::Foundation::E_INVALIDARG, e.to_string());
    let store = Arc::new(Store::new(crate::all_settings()).map_err(invalid)?);
    if let Some(path) = &opts.settings {
        match std::fs::read_to_string(path) {
            Ok(text) => store.load_toml(&text).iter().for_each(|p| eprintln!("xsemu-core: {p}")),
            Err(e) => eprintln!("xsemu-core: settings file {}: {e}", path.display()),
        }
    }
    let keys = Keys {
        vsync: store.key("present.vsync").map_err(invalid)?,
        frame_cap: store.key("present.frame_cap").map_err(invalid)?,
        sample_hz: store.key("telemetry.sample_hz").map_err(invalid)?,
    };

    let sample_store = store.clone();
    let sample_hz = keys.sample_hz;
    let _sampler = Sampler::start(move || Duration::from_secs_f64(1.0 / sample_store.get(sample_hz).clamp(1, 20) as f64))
        .map_err(|e| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e.to_string()))?;

    let window = Window::open(opts.host_hwnd, "XSEmu Core harness")
        .map_err(|e| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e.to_string()))?;
    send(protocol::hello(
        std::process::id(),
        env!("CARGO_PKG_VERSION"),
        "XSEmu Core harness",
        "lockhart",
        opts.host_hwnd.map(|_| window.raw()),
    ));
    send(protocol::state(State::Booting));
    send(protocol::settings(store.schema_json(), store.values_json()));

    let gpu = Gpu::new(opts.warp)?;
    xsemu_telemetry::gpu::register_probe(gpu.clone());
    let mut renderer = xsemu_overlay::d3d12::Renderer::new(&gpu.device)?;
    let mut overlay = Overlay::new(store.clone()).map_err(invalid)?;
    overlay.set_visible(opts.overlay);
    let mut workload = Workload::new(store.clone()).map_err(invalid)?;
    let mut gpu_work = GpuWork::new(&gpu.device, &store)?;
    // Declared last so it drops first: its Drop waits for the GPU, so the renderer's and the
    // workload's resources outlive every frame that uses them, on every return path.
    let (w, h) = window.client_size();
    let mut presenter = Presenter::new(gpu.clone(), window.hwnd(), w, h)?;

    let mut state = State::Booting;
    let mut last_stats = Instant::now();
    loop {
        for e in window.events() {
            match e {
                Event::Closed => return Ok(ExitReason::Stopped),
                Event::Resized { width, height } => presenter.resize(width, height)?,
                Event::Key { vk, down } => {
                    if let Some(name) = keys::launcher_shortcut(vk) {
                        if down {
                            match pipe {
                                Some(_) => send(protocol::key(name)),
                                None if name == "F3" => overlay.toggle(),
                                None => {}
                            }
                        }
                    } else if let Some(key) = keys::overlay_key(vk) {
                        overlay.input(Input::Key { key, down });
                    }
                }
                Event::Char(c) => overlay.input(Input::Text(c.to_string())),
                Event::PointerMoved { x, y } => overlay.input(Input::PointerMoved { x, y }),
                Event::PointerLeft => overlay.input(Input::PointerLeft),
                Event::Button { primary, down } => overlay.input(Input::Button { primary, down }),
                Event::Wheel { lines } => overlay.input(Input::Wheel { lines }),
                Event::FocusLost => overlay.input(Input::FocusLost),
            }
        }
        if let Some(p) = pipe {
            let Some(lines) = p.received() else { return Ok(ExitReason::Stopped) };
            for line in lines {
                match protocol::parse(&line) {
                    Ok(Command::Stop) => {
                        send(protocol::state(State::Stopping));
                        return Ok(ExitReason::Stopped);
                    }
                    Ok(Command::Pause) if state != State::Paused => {
                        state = State::Paused;
                        workload.pause();
                        sampler::frames().pause();
                        send(protocol::state(state));
                    }
                    Ok(Command::Resume) if state == State::Paused => {
                        state = if sampler::frames().presented() > 0 { State::Running } else { State::Booting };
                        send(protocol::state(state));
                    }
                    Ok(Command::Overlay(on)) => overlay.set_visible(on.unwrap_or(!overlay.visible())),
                    Ok(Command::Focus) => window.focus(),
                    Ok(Command::Set { id, value }) => {
                        if let Err(e) = store.set_json(&id, &value, Source::Launcher) {
                            send(protocol::setting_error(&id, &e.to_string()));
                        }
                    }
                    Ok(Command::Settings) => send(protocol::settings(store.schema_json(), store.values_json())),
                    Ok(_) | Err(_) => {}
                }
            }
        }
        for change in store.take_changes() {
            let index = store.index(change.id).unwrap_or_default();
            send(protocol::setting(change.id, store.value_json(index), change.source.label()));
        }
        if state == State::Paused {
            std::thread::sleep(Duration::from_millis(16));
            continue;
        }

        let frame_started = Instant::now();
        workload.frame();
        gpu_work.update(&store)?;
        let frame = presenter.begin_frame()?;
        gpu_work.record(presenter.list(), &frame, &store);
        presenter.mark_overlay(&frame);
        let vsync = store.get(keys.vsync);
        if overlay.visible() {
            let info = FrameInfo {
                frames: sampler::frames().recent(240),
                gpu_frame_ms: presenter.last_gpu.frame_ms,
                overlay_gpu_ms: presenter.last_gpu.overlay_ms,
                refresh_hz: presenter.refresh_hz(),
                vsync,
                tearing: presenter.tearing(),
                notes: vec![
                    format!("{} title-like threads", workload.threads()),
                    format!("{} MB title RAM, {} MB texture VRAM", workload.ram_bytes() as u64 / MB, gpu_work.vram_bytes() / MB),
                    format!("adapter: {}", gpu.info.name),
                ],
            };
            if let Some(out) = overlay.build(frame.width, frame.height, &sampler::latest(), &info) {
                renderer.paint(presenter.list(), &frame, out)?;
            }
        }
        presenter.end_frame(frame, vsync)?;
        if state == State::Booting {
            state = State::Running;
            send(protocol::state(state));
        }

        let cap = store.get(keys.frame_cap);
        let refresh_ms = presenter.refresh_hz().map(|hz| 1000.0 / hz);
        let cap_ms: Option<f32> = (cap > 0).then(|| 1000.0 / cap as f32);
        sampler::set_pace_ms(match (cap_ms, vsync.then_some(refresh_ms).flatten()) {
            (Some(c), Some(r)) => Some(c.max(r)),
            (c, r) => c.or(r),
        });
        if let Some(c) = cap_ms {
            pace(frame_started, Duration::from_secs_f32(c / 1000.0));
        }

        if last_stats.elapsed() >= Duration::from_secs(1) {
            last_stats = Instant::now();
            let s = sampler::latest();
            send(protocol::stats(&protocol::Stats {
                fps: s.frame.fps,
                frame_ms: s.frame.mean_ms,
                worst_ms: s.frame.worst_ms,
                stalls: s.frame.stalls,
                ram_free_mb: Some(s.system.available / MB),
                vram_used_mb: s.gpu_memory.map(|m| m.local_usage / MB),
                vram_budget_mb: s.gpu_memory.map(|m| m.local_budget / MB),
            }));
        }
    }
}

/// Sleeps until `interval` after `start`, spinning the last millisecond for accuracy.
fn pace(start: Instant, interval: Duration) {
    let end = start + interval;
    loop {
        let now = Instant::now();
        if now >= end {
            return;
        }
        let left = end - now;
        if left > Duration::from_millis(2) {
            std::thread::sleep(left - Duration::from_millis(1));
        } else {
            std::hint::spin_loop();
        }
    }
}
