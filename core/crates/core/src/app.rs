//! The Windows main loop: window thread, present thread (this one), sampler thread, control pipe.
//! With a title, its main thread runs beside them; without one, the harness stands in for it.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use xsemu_gpu::blit::Blit;
use xsemu_gpu::device::Gpu;
use xsemu_gpu::present::{Frame, Presenter, SLOTS};
use xsemu_gpu::xs::ScreenFrame;
use xsemu_harness::gpu::GpuWork;
use xsemu_harness::title::SyntheticTitle;
use xsemu_harness::workload::Workload;
use xsemu_loader::map::Reserved;
use xsemu_overlay::{FrameInfo, Input, Overlay};
use xsemu_settings::{Key, Source, Store};
use xsemu_shell::pipe::Pipe;
use xsemu_shell::protocol::{self, Command, ExitReason, State};
use xsemu_shell::window::{Event, Window};
use xsemu_telemetry::sampler::{self, Sampler};
use xsemu_telemetry::thread::{Role, register_current};

use crate::cli::RunOptions;
use crate::grab::{self, Grab};
use crate::keys;
use crate::title::{self, Running};

const MB: u64 = 1 << 20;

struct Keys {
    vsync: Key<bool>,
    frame_cap: Key<i64>,
    sample_hz: Key<i64>,
    compile_threads: Key<i64>,
    untile_on_gpu: Key<bool>,
    fill_take_ms: Key<i64>,
}

/// Runs the title whose image range `reserved` holds, or the harness when there is none. A title
/// whose range couldn't be reserved fails the run.
pub fn run(opts: RunOptions, reserved: Result<Option<Reserved>, String>) -> ExitCode {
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
    xsemu_shell::crash::set_notes(crash_notes);
    let seconds = |name: &str| std::env::var(name).ok().and_then(|s| s.parse::<u64>().ok()).filter(|&s| s > 0);
    let dump = seconds("XSEMU_STACK_DUMP");
    if let Some(every) = seconds("XSEMU_STALL_WATCH").or(dump)
        && let Err(e) = xsemu_shell::crash::watch_stalls(std::time::Duration::from_secs(every), dump.is_some())
    {
        eprintln!("xsemu-core: can't start the stall watch: {e}");
    }
    let send = |line: String| {
        if let Some(p) = &pipe {
            p.send(&line);
        }
    };
    let ran = main_loop(&opts, reserved, pipe.as_ref(), &send);
    let titled = xsemu_kernel::title::get().is_some();
    if titled {
        stop_notes();
    }
    match ran {
        Ok((reason, code)) => {
            send(protocol::exit(code, reason, ""));
            if titled {
                end(code);
            }
            if code != 0 {
                // A title's exit value is 32 bits wide: the process ends with all of it. The main
                // loop's resources are released by now.
                std::process::exit(code);
            }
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
            if titled {
                end(1);
            }
            ExitCode::from(1)
        }
    }
}

/// Ends the process once a title has run, without the C runtime's exit. The title registers its
/// exit handlers with the PC's C runtime, which would run them on this thread as `main` returns:
/// a thread with no title TLS, while the title's own threads are still running mid-frame. Nothing
/// of the Core's waits for that exit: the lines are flushed and the launcher has the exit line.
fn end(code: i32) -> ! {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    // SAFETY: ends this process with the title's exit value.
    let _ =
        unsafe { windows::Win32::System::Threading::TerminateProcess(windows::Win32::System::Threading::GetCurrentProcess(), code as u32) };
    // SAFETY: as above, should terminating fail: no C runtime exit, so still no title exit handlers.
    unsafe { windows::Win32::System::Threading::ExitProcess(code as u32) }
}

/// The title's place in the loop: the title itself, or the harness standing in for it, with its
/// synthetic title when `harness.title` is on.
#[expect(clippy::large_enum_variant, reason = "one for the process's life")]
enum Work {
    Title(Running),
    Harness { workload: Workload, gpu: GpuWork, synthetic: Option<SyntheticTitle> },
}

fn main_loop(
    opts: &RunOptions,
    reserved: Result<Option<Reserved>, String>,
    pipe: Option<&Pipe>,
    send: &dyn Fn(String),
) -> windows::core::Result<(ExitReason, i32)> {
    let invalid = |e: xsemu_settings::Error| windows::core::Error::new(windows::Win32::Foundation::E_INVALIDARG, e.to_string());
    let store = Arc::new(Store::new(crate::all_settings()).map_err(invalid)?);
    if let Some(path) = &opts.settings {
        match std::fs::read_to_string(path) {
            Ok(text) => store.load_toml(&text).iter().for_each(|p| eprintln!("xsemu-core: {p}")),
            Err(e) => eprintln!("xsemu-core: settings file {}: {e}", path.display()),
        }
    }
    let input_script = match &opts.input_script {
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|e| {
                windows::core::Error::new(windows::Win32::Foundation::E_INVALIDARG, format!("input script {}: {e}", path.display()))
            })?;
            let script = xsemu_input::script::parse(&text).map_err(|e| {
                windows::core::Error::new(windows::Win32::Foundation::E_INVALIDARG, format!("input script {}: {e}", path.display()))
            })?;
            xsemu_input::scripted::install(&script);
            Some((script, path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())))
        }
        None => None,
    };
    let profile = store.get(store.key::<u32>("console.profile").map_err(invalid)?);
    xsemu_memory::profile::set(xsemu_memory::profile::Profile::from_choice(profile));
    let keys = Keys {
        vsync: store.key("present.vsync").map_err(invalid)?,
        frame_cap: store.key("present.frame_cap").map_err(invalid)?,
        sample_hz: store.key("telemetry.sample_hz").map_err(invalid)?,
        compile_threads: store.key("gpu.compile_threads").map_err(invalid)?,
        untile_on_gpu: store.key("gpu.untile_on_gpu").map_err(invalid)?,
        fill_take_ms: store.key("gpu.fill_take_ms").map_err(invalid)?,
    };
    xsemu_gpu::xs::compile::set_threads(store.get(keys.compile_threads) as usize);
    xsemu_gpu::xs::untile_gpu::set_on(store.get(keys.untile_on_gpu));
    xsemu_gpu::xs::set_take_ahead(store.get(keys.fill_take_ms).max(0) as u64);

    sampler::set_busy_cores(store.get(store.key::<bool>("telemetry.busy_cores").map_err(invalid)?));
    let sample_store = store.clone();
    let sample_hz = keys.sample_hz;
    let _sampler = Sampler::start(move || Duration::from_secs_f64(1.0 / sample_store.get(sample_hz).clamp(1, 20) as f64))
        .map_err(|e| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e.to_string()))?;

    let reserved = reserved.map_err(|e| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e))?;
    let game = opts.game.as_deref().zip(reserved);
    let label = if game.is_some() { "XSEmu Core" } else { "XSEmu Core harness" };
    let window = Window::open(opts.host_hwnd, label, store.get(store.key::<bool>("window.maximized").map_err(invalid)?))
        .map_err(|e| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e.to_string()))?;
    xsemu_input::set_window(window.raw());
    send(protocol::hello(
        std::process::id(),
        env!("CARGO_PKG_VERSION"),
        label,
        xsemu_memory::profile::current().device_type(),
        opts.host_hwnd.map(|_| window.raw()),
    ));
    send(protocol::state(State::Booting));
    send(protocol::settings(store.schema_json(), store.values_json()));

    if store.get(store.key::<bool>("gpu.dred").map_err(invalid)?)
        && let Err(e) = xsemu_gpu::removed::enable_dred()
    {
        eprintln!("xsemu-core: gpu.dred: {e}");
    }
    let gpu = Gpu::new(opts.warp)?;
    xsemu_telemetry::gpu::register_probe(gpu.clone());
    let mut renderer = xsemu_overlay::d3d12::Renderer::new(&gpu.device)?;
    let mut overlay = Overlay::new(store.clone()).map_err(invalid)?;
    if opts.overlay {
        overlay.set_visible(true);
    }
    let raytracing: Key<bool> = store.key("gpu.raytracing").map_err(invalid)?;
    xsemu_gpu::xs::install(gpu.clone(), store.get(raytracing));
    let log_failures: Key<bool> = store.key("gpu.log_failures").map_err(invalid)?;
    xsemu_gpu::xs::failures::set_log_failures(store.get(log_failures));
    if store.get(store.key::<bool>("gpu.activity").map_err(invalid)?) {
        xsemu_gpu::xs::activity::start();
    }
    xsemu_gpu::xs::call_times::set_on(store.get(store.key::<bool>("gpu.time_calls").map_err(invalid)?));
    xsemu_gpu::cpu_times::set_on(store.get(store.key::<bool>("gpu.cpu_times").map_err(invalid)?));
    xsemu_gpu::xs::pipeline_stats::set_slow_compiles(store.get(store.key::<i64>("gpu.slow_compiles").map_err(invalid)?).max(0) as u64);
    xsemu_gpu::xs::probe::set(store.get(store.key::<i64>("gpu.probe").map_err(invalid)?) as u64);
    let synthetic = game.is_none() && store.get(store.key::<bool>("harness.title").map_err(invalid)?);
    // A title's frames, or the synthetic title's, are what the window shows.
    let mut screen = if game.is_some() || synthetic { Some(Screen::new(&gpu.device)?) } else { None };
    let sandbox = sandbox(opts)?;
    let mut work = match game {
        Some((folder, reserved)) => {
            if store.get(store.key::<bool>("gpu.capture_shaders").map_err(invalid)?) {
                let folder = std::path::absolute(sandbox.join("xsemu-captured-shaders"));
                if let Err(e) = folder.and_then(|f| xsemu_gpu::xs::capture::set_folder(Some(f))) {
                    eprintln!("xsemu-core: gpu.capture_shaders: {e}");
                }
            }
            xsemu_gpu::xs::compile::set_async(store.get(store.key::<bool>("gpu.async_pipelines").map_err(invalid)?));
            xsemu_gpu::xs::compile::set_skip(store.get(store.key::<bool>("gpu.skip_compiling").map_err(invalid)?));
            xsemu_gpu::xs::compile::set_lazy(store.get(store.key::<bool>("gpu.lazy_pipelines").map_err(invalid)?));
            xsemu_gpu::xs::compile::set_specialize(store.get(store.key::<bool>("gpu.specialize_buffers").map_err(invalid)?));
            xsemu_gpu::xs::binder::set_spill(store.get(store.key::<bool>("gpu.spill_user_data").map_err(invalid)?));
            xsemu_gpu::xs::pages::set_queued(store.get(store.key::<bool>("gpu.queued_remaps").map_err(invalid)?));
            if store.get(store.key::<bool>("gpu.shader_cache").map_err(invalid)?) {
                let folder = std::path::absolute(sandbox.join("xsemu-shader-cache"));
                if let Err(e) = folder.and_then(|f| xsemu_shader::cache::set_folder(Some(f))) {
                    eprintln!("xsemu-core: gpu.shader_cache: {e}");
                }
                let folder = std::path::absolute(sandbox.join("xsemu-pipeline-cache"));
                if let Err(e) = folder.and_then(|f| xsemu_gpu::xs::pipeline_cache::set_folder(Some(f), &gpu.driver_identity())) {
                    eprintln!("xsemu-core: gpu.shader_cache: {e}");
                }
            }
            let window: Key<u32> = store.key("gpu.section_window").map_err(invalid)?;
            xsemu_gpu::xs::set_window(xsemu_gpu::SECTION_WINDOW_BYTES[store.get(window) as usize]);
            xsemu_kernel::set_commit_on_use(store.get(store.key::<bool>("memory.commit_on_use").map_err(invalid)?));
            xsemu_kernel::set_commit_at_map(store.get(store.key::<bool>("memory.commit_at_map").map_err(invalid)?));
            let runtime: Key<u32> = store.key("kernel.gameruntime").map_err(invalid)?;
            xsemu_kernel::set_game_runtime(xsemu_kernel::GameRuntime::from_choice(store.get(runtime)));
            let input: Key<u32> = store.key("input.gameinput").map_err(invalid)?;
            xsemu_input::set_mode(xsemu_input::Mode::from_choice(store.get(input)));
            xsemu_input::trace::set(store.get(store.key::<bool>("input.trace").map_err(invalid)?));
            xsemu_input::set_background(store.get(store.key::<bool>("input.background").map_err(invalid)?));
            xsemu_input::set_title_thread(xsemu_kernel::start::ready_thread);
            let traps: Key<u32> = store.key("kernel.traps").map_err(invalid)?;
            let traps = xsemu_kernel::unimplemented::Mode::from_choice(store.get(traps));
            xsemu_kernel::unimplemented::set_mode(traps);
            if traps == xsemu_kernel::unimplemented::Mode::Log {
                xsemu_gpu::xs::com::set_trap_hook(Some(log_gpu_trap));
                xsemu_audio::set_trap_hook(Some(log_audio_trap));
            }
            let dstorage: Key<u32> = store.key("storage.dstorage").map_err(invalid)?;
            xsemu_storage::set_mode(xsemu_storage::Mode::from_choice(store.get(dstorage)));
            xsemu_storage::set_fence_signal(xsemu_gpu::xs::signal_fence);
            xsemu_storage::stats::set_stage_times(store.get(store.key::<bool>("storage.stage_times").map_err(invalid)?));
            let output: Key<u32> = store.key("audio.output").map_err(invalid)?;
            xsemu_audio::output::set_mode(xsemu_audio::output::Mode::from_choice(store.get(output)));
            let bcpack: Key<u32> = store.key("storage.bcpack_tables").map_err(invalid)?;
            xsemu_storage::tables_file::start(store.get(bcpack) == 0);
            Work::Title(
                title::start(folder, reserved, &sandbox, confine)
                    .map_err(|e| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e))?,
            )
        }
        None => Work::Harness {
            workload: Workload::new(store.clone()).map_err(invalid)?,
            gpu: GpuWork::new(&gpu.device, &store)?,
            synthetic: match synthetic {
                true => Some(
                    SyntheticTitle::start(store.clone())
                        .map_err(|e| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e.to_string()))?,
                ),
                false => None,
            },
        },
    };
    // Declared last so it drops first: its Drop waits for the GPU, so the renderer's and the
    // workload's resources outlive every frame that uses them, on every return path.
    let (w, h) = window.client_size();
    let mut presenter = Presenter::new(gpu.clone(), window.hwnd(), w, h)?;
    let grab_on = store.get(store.key::<bool>("telemetry.grab").map_err(invalid)?);
    let mut grab = match &opts.grab {
        Some(folder) => Some(Grab::new(sandbox.join(folder), opts.grab_at.clone())),
        None if grab_on => Some(Grab::new(sandbox.join("xsemu-grabs"), opts.grab_at.clone())),
        None => None,
    };
    if grab.is_some() {
        presenter.keep_frames()?;
        grab::serve_crashes();
    }
    let started = Instant::now();
    if let Some((script, name)) = input_script {
        if matches!(work, Work::Title(_)) {
            let hooks = xsemu_input::scripted::Hooks { counts: title_counts, on_input: count_scripted_input };
            xsemu_input::scripted::play(script, name, started, hooks)
                .map_err(|e| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, format!("input script: {e}")))?;
        } else {
            eprintln!("xsemu-core: input script {name}: no title to play it to");
        }
    }

    let mut state = State::Booting;
    let mut last_stats = Instant::now();
    let ended = 'run: loop {
        if let Some(g) = &grab
            && grab::crash_wanted()
        {
            take(g, &presenter, "crash");
            grab::crash_served();
        }
        if let Work::Title(t) = &mut work
            && let Some(code) = t.exited()
        {
            break 'run (ExitReason::TitleExit, code as i32);
        }
        for e in window.events() {
            match e {
                Event::Closed => break 'run (ExitReason::Stopped, 0),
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
                    } else {
                        if let Some(key) = keys::overlay_key(vk) {
                            overlay.input(Input::Key { key, down });
                        }
                        if down && overlay.wants_keyboard() {
                            xsemu_kernel::windowing::release_keys();
                        } else {
                            xsemu_kernel::windowing::forward_key(vk, down);
                        }
                    }
                }
                Event::Char(c) => {
                    if !c.is_control() {
                        overlay.input(Input::Text(c.to_string()));
                    }
                    if !overlay.wants_keyboard() {
                        xsemu_kernel::windowing::forward_char(c);
                    }
                }
                Event::PointerMoved { x, y } => overlay.input(Input::PointerMoved { x, y }),
                Event::PointerLeft => overlay.input(Input::PointerLeft),
                Event::Button { primary, down } => overlay.input(Input::Button { primary, down }),
                Event::Wheel { lines } => overlay.input(Input::Wheel { lines }),
                Event::FocusLost => {
                    overlay.input(Input::FocusLost);
                    xsemu_kernel::windowing::release_keys();
                }
            }
        }
        if let Some(p) = pipe {
            let Some(lines) = p.received() else { break 'run (ExitReason::Stopped, 0) };
            for line in lines {
                match protocol::parse(&line) {
                    Ok(Command::Stop) => {
                        send(protocol::state(State::Stopping));
                        break 'run (ExitReason::Stopped, 0);
                    }
                    // Pausing a title needs its threads held, which the Core can't do yet: the
                    // pause isn't acknowledged rather than claimed while the title runs on.
                    Ok(Command::Pause) if state != State::Paused && matches!(work, Work::Harness { .. }) => {
                        state = State::Paused;
                        if let Work::Harness { workload, .. } = &work {
                            workload.pause();
                        }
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
        if let Work::Harness { workload, .. } = &mut work {
            workload.frame();
        }
        let shown = match (&mut screen, &mut work) {
            (Some(s), _) => s.take(&presenter),
            (None, Work::Harness { gpu, .. }) => {
                gpu.update(&store)?;
                None
            }
            (None, Work::Title(_)) => None,
        };
        if shown.is_some() {
            SHOWN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let frame = presenter.begin_frame()?;
        match (&mut screen, &work) {
            (Some(s), _) => s.draw(&presenter, &frame)?,
            (None, Work::Harness { gpu, .. }) => gpu.record(presenter.list(), &frame, &store),
            (None, Work::Title(_)) => {}
        }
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
                title: match &work {
                    Work::Title(_) => crate::panel::sections(),
                    Work::Harness { .. } => Vec::new(),
                },
                notes: match &work {
                    Work::Title(_) => Vec::new(),
                    Work::Harness { workload, gpu: work, .. } => vec![
                        format!("{} title-like threads", workload.threads()),
                        format!("{} MB title RAM, {} MB texture VRAM", workload.ram_bytes() as u64 / MB, work.vram_bytes() / MB),
                        format!("adapter: {}", gpu.info.name),
                    ],
                },
            };
            if let Some(out) = overlay.build(frame.width, frame.height, &sampler::latest(), &info) {
                renderer.paint(presenter.list(), &frame, out)?;
            }
        }
        presenter.end_frame(frame, vsync)?;
        let elapsed = started.elapsed();
        if let Some(g) = &mut grab
            && let Some(name) = g.due(elapsed)
            && take(g, &presenter, &name)
        {
            g.taken(elapsed);
            if let Some(s) = sampler::try_latest() {
                for line in s.memory_lines() {
                    eprintln!("xsemu-core: {name}: {line}");
                }
            }
        }
        if let (Some(token), Some(s)) = (shown, &mut screen) {
            s.shown(token, &presenter);
        }
        if let Work::Harness { synthetic: Some(t), .. } = &work
            && let Some(e) = t.failed()
        {
            return Err(windows::core::Error::new(windows::Win32::Foundation::E_FAIL, format!("synthetic title: {e}")));
        }
        if state == State::Booting {
            state = State::Running;
            send(protocol::state(state));
        }

        xsemu_gpu::xs::compile::set_threads(store.get(keys.compile_threads) as usize);
        xsemu_gpu::xs::untile_gpu::set_on(store.get(keys.untile_on_gpu));
        xsemu_gpu::xs::set_take_ahead(store.get(keys.fill_take_ms).max(0) as u64);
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
    };
    grab::stop_serving();
    if let Some(g) = &grab {
        match presenter.idle() {
            Ok(()) => _ = take(g, &presenter, "stop"),
            Err(e) => eprintln!("xsemu-core: grab stop: {e}"),
        }
    }
    Ok(ended)
}

/// Where the title's files go: `--sandbox`, else run-sandbox beside the executable, made absolute
/// before the title's start moves the working directory to its package.
fn sandbox(opts: &RunOptions) -> windows::core::Result<std::path::PathBuf> {
    let os = |e: std::io::Error| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e.to_string());
    match &opts.sandbox {
        Some(s) => std::path::absolute(s).map_err(os),
        None => Ok(std::env::current_exe().map_err(os)?.with_file_name("run-sandbox")),
    }
}

/// Writes the newest frame the GPU has finished as `<name>.png` in the grab folder; false when
/// none has finished or the write failed.
fn take(grab: &Grab, presenter: &Presenter, name: &str) -> bool {
    let _scope = xsemu_telemetry::alloc::owner_scope(xsemu_telemetry::Owner::Telemetry);
    let written = match presenter.last_kept() {
        Some(p) => grab.write(name, p.width, p.height, &p.rgba).map(|_| ()),
        None => Err(std::io::Error::other("no frame has finished yet")),
    };
    match &written {
        Ok(()) => eprintln!("xsemu-core: grab {name}.png"),
        Err(e) => eprintln!("xsemu-core: grab {name}: {e}"),
    }
    written.is_ok()
}

/// The title's frames the window has shown.
static SHOWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What an input script's `frame` and `present` wait on: the title's frames shown, and its presents.
fn title_counts() -> (u64, u64) {
    (SHOWN.load(std::sync::atomic::Ordering::Relaxed), xsemu_gpu::xs::presents())
}

fn count_scripted_input() {
    xsemu_gpu::xs::activity::add(xsemu_gpu::xs::activity::Count::ScriptedInput, 1);
}

/// Sleeps until `interval` after `start`, spinning the last millisecond for accuracy.
/// The title's side of the screen: the frames it presented, the newest drawn each frame. The last
/// few are held so their resources outlive the GPU work that reads them (the presenter has
/// [`SLOTS`] frames in flight).
struct Screen {
    blit: Blit,
    held: std::collections::VecDeque<ScreenFrame>,
    /// Frames drawn and not yet reported flipped: their token and the presenter's fence value
    /// for the frame that drew them.
    drawn: std::collections::VecDeque<(u64, u64)>,
    refresh: Option<f32>,
}

impl Screen {
    fn new(device: &windows::Win32::Graphics::Direct3D12::ID3D12Device) -> windows::core::Result<Screen> {
        Ok(Screen {
            blit: Blit::new(device, xsemu_gpu::present::FORMAT)?,
            held: std::collections::VecDeque::new(),
            drawn: std::collections::VecDeque::new(),
            refresh: None,
        })
    }

    /// Waits up to a tenth of a second for the title's next frame, which paces this loop at the
    /// title's rate; returns its token when one came. While it waits, it reports each drawn frame
    /// flipped once the GPU has finished drawing it, so the title reuses a display resource only
    /// after the presenter is done reading it.
    fn take(&mut self, presenter: &Presenter) -> Option<u64> {
        let refresh = presenter.refresh_hz();
        if refresh != self.refresh && refresh.is_none_or(xsemu_gpu::xs::screen::set_refresh) {
            self.refresh = refresh;
        }
        let until = Instant::now() + Duration::from_millis(100);
        loop {
            let done = presenter.completed();
            while self.drawn.front().is_some_and(|(_, v)| *v <= done) {
                let (token, _) = self.drawn.pop_front().unwrap_or_default();
                xsemu_gpu::xs::screen::flipped(token);
            }
            if let Some(f) = xsemu_gpu::xs::screen::next(Duration::from_millis(2)) {
                let token = f.token;
                self.held.push_back(f);
                while self.held.len() > SLOTS + 1 {
                    self.held.pop_front();
                }
                return Some(token);
            }
            if Instant::now() >= until {
                return None;
            }
        }
    }

    fn draw(&mut self, presenter: &Presenter, frame: &Frame) -> windows::core::Result<()> {
        if let Some(f) = self.held.back() {
            f.wait_on(&presenter.gpu().queue)?;
            self.blit.record(presenter.list(), f, frame.rtv, frame.width, frame.height);
        }
        Ok(())
    }

    /// The frame with `token` went to the screen in the presenter's latest submit.
    fn shown(&mut self, token: u64, presenter: &Presenter) {
        self.drawn.push_back((token, presenter.submitted()));
    }
}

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

/// What the log says when the title stops, by a crash or by ending: the memory books by owner as
/// the overlay shows them, DirectStorage's, audio's and pipeline creation's counters and the calls
/// `kernel.traps = log` counted.
/// At a crash: a grab of the last frame when grabs are on, then the stop's notes.
fn crash_notes() {
    grab::at_crash(Duration::from_secs(2), Duration::from_secs(10));
    stop_notes();
}

fn stop_notes() {
    let memory = xsemu_telemetry::sampler::try_latest().map(|s| s.memory_lines()).unwrap_or_default();
    let modules = xsemu_storage::status().into_iter().chain(xsemu_audio::status()).chain(xsemu_gpu::xs::pipeline_stats::status());
    for line in memory.into_iter().chain(modules).chain(xsemu_telemetry::sampler::busy_cores()) {
        eprintln!("xsemu-core: {line}");
    }
    for (name, n) in xsemu_kernel::unimplemented::logged() {
        eprintln!("xsemu-core: trap log total: {name} x{n}");
    }
}

/// In `kernel.traps = log`: a console D3D12 slot nothing implements is logged with its method's
/// name and returns `E_NOTIMPL` (a method returning a structure gets its buffer back unfilled).
fn log_gpu_trap(iface: xsemu_gpu::xs::abi::Iface, slot: usize) -> u64 {
    use xsemu_gpu::xs::abi::Edition;
    let layout = iface.layout();
    let (marked, unmarked) = (layout.methods_in(Edition::Marked), layout.methods_in(Edition::Unmarked));
    let method = match (marked.get(slot), unmarked.get(slot)) {
        (Some(a), Some(b)) if a != b => format!("{a} or {b}"),
        (Some(a), _) | (None, Some(a)) => (*a).to_owned(),
        (None, None) => "?".to_owned(),
    };
    let name = format!("d3d12_xs {}::{method} (slot {slot})", layout.name);
    let failure = xsemu_kernel::unimplemented::Failure::Hresult(xsemu_kernel::unimplemented::E_NOTIMPL);
    xsemu_kernel::unimplemented::record(&name, failure);
    failure.value()
}

/// In `kernel.traps = log`: an audio call or command the Core doesn't do yet is logged by name and
/// fails with `E_NOTIMPL`.
fn log_audio_trap(name: &str) -> i32 {
    let failure = xsemu_kernel::unimplemented::Failure::Hresult(xsemu_kernel::unimplemented::E_NOTIMPL);
    xsemu_kernel::unimplemented::record(name, failure);
    failure.value() as i32
}

/// Makes the title's GameInput and opens the audio output, then confines the process to the
/// sandbox, before any title code runs. The PC's GameInput can't be made at low integrity: loading
/// `GameInput.dll` never returned there (contained runs 16 to 22, made from title code or just
/// after confining), while made first it answers and keeps answering once the process is confined
/// (runs 23 and 24). The PC's audio device is opened first for the same reason.
fn confine(sandbox: &std::path::Path) -> Result<(), String> {
    xsemu_input::prepare();
    xsemu_audio::output::start();
    xsemu_kernel::files::confine(sandbox)
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    const CHILD: &str = "XSEMU_END_CHILD";
    const RAN: &str = "an exit handler ran";

    extern "C" fn handler() {
        eprintln!("{RAN}");
    }

    unsafe extern "C" {
        fn atexit(f: extern "C" fn()) -> i32;
        /// The C runtime's exit, which `main` returning ends in.
        fn exit(code: i32) -> !;
    }

    /// Runs this test again in a child process that registers a C runtime exit handler, then ends
    /// the way `how` says: its exit code and output.
    fn child(how: &str) -> (Option<i32>, String) {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::tests::a_titled_run_ends_without_the_c_runtimes_exit_handlers", "--nocapture"])
            .env(CHILD, how)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        (out.status.code(), text)
    }

    #[test]
    fn a_titled_run_ends_without_the_c_runtimes_exit_handlers() {
        if let Ok(how) = std::env::var(CHILD) {
            // SAFETY: registers a handler that only prints.
            assert_eq!(unsafe { atexit(handler) }, 0);
            println!("child ending");
            if how == "end" {
                super::end(7);
            }
            // SAFETY: the C runtime's exit, as `main` returning would call it.
            unsafe { exit(7) }
        }
        let (code, out) = child("exit");
        assert_eq!(code, Some(7));
        assert!(out.contains(RAN), "the C runtime's exit runs the handler: {out}");
        let (code, out) = child("end");
        assert_eq!(code, Some(7), "the title's exit value");
        assert!(out.contains("child ending"), "output before the end is flushed: {out}");
        assert!(!out.contains(RAN), "no exit handler runs: {out}");
    }
}
