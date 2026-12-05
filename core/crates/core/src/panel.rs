//! The overlay's Title panel: what the title's subsystems have done, read from their own counters
//! and states each time the overlay draws. Nothing here counts.

use std::sync::atomic::{AtomicU64, Ordering};

use xsemu_overlay::{TitleRow as Row, TitleSection as Section};

const MB: f64 = 1024.0 * 1024.0;
/// The most entries a list (traps, failing sites) shows; its summary counts them all.
const LIST: usize = 12;

pub fn sections() -> Vec<Section> {
    let _scope = xsemu_telemetry::alloc::owner_scope(xsemu_telemetry::Owner::Overlay);
    let mut all: Vec<Section> = xsemu_input::script::status().map(|s| scripted_input(&s)).into_iter().collect();
    all.extend([traps(), gpu_failures(), screen_planes(), pipelines(), storage(), audio(), write_tracking(), page_remaps(), sources()]);
    all
}

/// The input script, while one plays and after: first, so a grab of a scripted run shows it.
fn scripted_input(s: &xsemu_input::script::Status) -> Section {
    let state = if s.done { "finished" } else { "playing" };
    let mut rows = vec![
        Row::new("script", s.source.clone()),
        Row::new("steps", format!("{} of {}", s.fired, s.steps)),
        Row::new("inputs given", s.inputs.to_string()),
    ];
    if let Some(next) = &s.next {
        rows.push(Row::new("next", next.clone()));
    }
    if let Some(last) = &s.last {
        rows.push(Row::new("last", last.clone()));
    }
    section("Scripted input", format!("{state} · step {} of {}", s.fired, s.steps), rows)
}

fn section(name: &str, summary: String, rows: Vec<Row>) -> Section {
    Section { name: name.into(), summary, rows }
}

fn get(c: &AtomicU64) -> u64 {
    c.load(Ordering::Relaxed)
}

/// `n` and `word`, plural unless `n` is 1.
fn count(n: impl Into<u64>, word: &str) -> String {
    let n = n.into();
    if n == 1 { format!("1 {word}") } else { format!("{n} {word}s") }
}

fn ms(nanos: u64) -> String {
    format!("{:.1} ms", nanos as f64 / 1e6)
}

/// A row that is an alert when `bad`.
fn flagged(label: &str, value: String, bad: bool) -> Row {
    if bad { Row::alert(label, value) } else { Row::new(label, value) }
}

/// Shows at most [`LIST`] of `entries`, then how many more there are.
fn listed(rows: &mut Vec<Row>, entries: impl ExactSizeIterator<Item = Row>) {
    let more = entries.len().saturating_sub(LIST);
    rows.extend(entries.take(LIST));
    if more > 0 {
        rows.push(Row::new("", format!("and {more} more")));
    }
}

fn traps() -> Section {
    use xsemu_kernel::unimplemented::{self, Mode};
    let mut logged = unimplemented::logged();
    let calls: u64 = logged.iter().map(|(_, n)| n).sum();
    let (summary, mode) = match unimplemented::mode() {
        Mode::Stop => ("kernel.traps = stop".to_owned(), "stop: the first call the Core lacks ends the run, by name"),
        Mode::Log => (
            format!("kernel.traps = log · {}, {}", count(logged.len() as u64, "call"), count(calls, "time")),
            "log: a call the Core lacks gets its failure and is counted",
        ),
    };
    let mut rows = vec![Row::new("mode", mode)];
    if let Some((name, n)) = unimplemented::last() {
        rows.push(Row::alert("latest", format!("{name} x{n}")));
    }
    logged.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    listed(&mut rows, logged.into_iter().map(|(name, n)| Row::alert(name, format!("x{n}"))));
    section("Traps", summary, rows)
}

fn gpu_failures() -> Section {
    use xsemu_gpu::xs::failures;
    if !failures::log_failures() {
        return section("GPU failures", "off".into(), vec![Row::new("gpu.log_failures", "off: failing calls aren't counted")]);
    }
    let sites = failures::sites();
    let notes = failures::notes();
    let total: u64 = sites.iter().map(|s| s.2).sum();
    let mut summary =
        if sites.is_empty() { "none".to_owned() } else { format!("{}, {}", count(sites.len() as u64, "site"), count(total, "failure")) };
    if !notes.is_empty() {
        summary += &format!(", {} by policy", count(notes.len() as u64, "site"));
    }
    let mut rows = Vec::new();
    listed(&mut rows, sites.into_iter().map(|(site, hr, n)| Row::alert(site, format!("{:#010x} x{n}", hr as u32))));
    listed(&mut rows, notes.into_iter().map(|(site, n)| Row::new(site, format!("by policy, {}", count(n, "call")))));
    section("GPU failures", summary, rows)
}

fn pipelines() -> Section {
    let s = &xsemu_gpu::xs::pipeline_stats::STATS;
    let (made, refused) = (get(&s.made), get(&s.refused));
    let summary = format!("{} made, {refused} refused, {} in creation calls", made, ms(get(&s.calls.ns)));
    let rows = vec![
        Row::new("creation calls", s.calls.describe()),
        Row::new("translations", s.translations.describe()),
        Row::new("driver compiles", s.compiles.describe()),
        bound(),
        translation_cache(),
        background_compiles(),
        skipped_compiling(),
        rays_off(),
        flagged("refused", count(refused, "pipeline"), refused > 0),
    ];
    section("Pipelines", summary, rows)
}

/// Pipelines a draw or dispatch has bound, and when pipelines are built.
fn bound() -> Row {
    use xsemu_gpu::xs::{compile, pipeline_stats::STATS as s};
    let when = match compile::is_lazy() {
        true => format!("built when first bound, {} refused then or in their compile", get(&s.late_refused)),
        false => "built in their creation call (gpu.lazy_pipelines off)".to_string(),
    };
    Row::new("bound", format!("{} of {} made; {when}", get(&s.bound), get(&s.made)))
}

fn background_compiles() -> Row {
    use xsemu_gpu::xs::{compile, pipeline_stats::STATS as s};
    if !compile::is_async() {
        return Row::new("background compiles", "off (gpu.async_pipelines)");
    }
    let late = get(&s.late_refused);
    let text = format!("{}; waited for {}; {late} refused after creation or at their first bind", compile::describe(), s.waits.describe());
    flagged("background compiles", text, late > 0)
}

/// Pipelines that trace rays, skipped with their draws and dispatches while `gpu.raytracing` is off.
fn rays_off() -> Row {
    let s = &xsemu_gpu::xs::pipeline_stats::STATS;
    let (pipelines, skipped) = (get(&s.rays_off), get(&s.rays_skipped));
    Row::new("tracing rays", format!("{}, {skipped} draws and dispatches skipped (gpu.raytracing off)", count(pipelines, "pipeline")))
}

/// Draws and dispatches skipped while their pipeline compiles: in all, and per second over the last second or more.
fn skipped_compiling() -> Row {
    use xsemu_gpu::xs::{compile, pipeline_stats::STATS as s};
    if !compile::is_async() {
        return Row::new("skipped while compiling", "none: pipelines compile in their creation call");
    }
    if !compile::skips() {
        return Row::new("skipped while compiling", "off (gpu.skip_compiling): draws and dispatches wait for their compile");
    }
    static LAST: std::sync::Mutex<Option<(std::time::Instant, u64, f64)>> = std::sync::Mutex::new(None);
    let now = get(&s.skipped);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let (at, then, rate) = last.get_or_insert((std::time::Instant::now(), now, 0.0));
    let elapsed = at.elapsed().as_secs_f64();
    if elapsed > 5.0 {
        // The overlay was closed meanwhile: start over rather than average over the time it was hidden.
        (*at, *then, *rate) = (std::time::Instant::now(), now, 0.0);
    } else if elapsed >= 1.0 {
        *rate = (now - *then) as f64 / elapsed;
        (*at, *then) = (std::time::Instant::now(), now);
    }
    flagged("skipped while compiling", format!("{} draws and dispatches, {rate:.0} a second", now), *rate > 0.0)
}

fn translation_cache() -> Row {
    let c = &xsemu_shader::cache::STATS;
    flagged("translation cache", xsemu_shader::cache::describe(), get(&c.unwritten) > 0)
}

fn storage() -> Section {
    use xsemu_storage::bcpack;
    use xsemu_storage::stats::COUNTERS as c;
    if !xsemu_storage::asked() {
        return section("DirectStorage", "not asked for yet".into(), Vec::new());
    }
    let (requests, in_flight, failed) = (get(&c.requests), get(&c.in_flight), get(&c.failures));
    let tables = if bcpack::tables().is_some() {
        "the Core has them"
    } else if bcpack::modes() != 0 {
        "on their way"
    } else {
        "none: BCPack is refused (storage.bcpack_tables)"
    };
    let unpack_failures = get(&c.unpack_failures);
    let mut rows = vec![
        Row::new("answers", xsemu_storage::describe(xsemu_storage::mode()).trim_start_matches("DirectStorage: ")),
        Row::new("files", format!("{} open, {} opened, {} at most", get(&c.files_open), get(&c.files_opened), get(&c.files_max))),
        Row::new("queues", format!("{} open", c.queues.iter().map(get).sum::<u64>())),
        flagged("requests", format!("{requests}, {in_flight} in flight, {failed} failed"), failed > 0),
        Row::new("moved", format!("read {:.1} MB, wrote {:.1} MB", get(&c.bytes_read) as f64 / MB, get(&c.bytes_written) as f64 / MB)),
        flagged("zlib", format!("{} inflated, {} failed", get(&c.inflated), get(&c.inflate_failures)), get(&c.inflate_failures) > 0),
        Row::new("BCPack tables", tables),
        flagged(
            "BCPack",
            format!(
                "{} unpacked, {:.1} MB, {unpack_failures} failed, {}",
                get(&c.unpacked),
                get(&c.unpacked_bytes) as f64 / MB,
                ms(get(&c.unpack_ns))
            ),
            unpack_failures > 0,
        ),
    ];
    let completed = get(&c.completed);
    let latency = if completed == 0 { 0.0 } else { get(&c.latency_ns) as f64 / completed as f64 / 1e6 };
    rows.push(Row::new("latency", format!("{latency:.2} ms avg, {:.2} ms max", get(&c.latency_max_ns) as f64 / 1e6)));
    if xsemu_storage::stats::stage_times() {
        rows.extend(c.stages().into_iter().map(|(label, avg, max)| Row::new(label, format!("{avg:.2} ms avg, {max:.2} ms max"))));
        let calls = get(&c.read_calls);
        if calls > 0 {
            rows.push(Row::new(
                "ReadFile",
                format!(
                    "{calls} calls, {:.3} ms avg, {:.2} ms max, {} finished inside",
                    get(&c.read_call_ns) as f64 / calls as f64 / 1e6,
                    get(&c.read_call_max_ns) as f64 / 1e6,
                    get(&c.synchronous)
                ),
            ));
        }
        let inflated = get(&c.inflated);
        if inflated > 0 {
            let ns = get(&c.inflate_ns);
            rows.push(Row::new("zlib time", format!("{}, {:.1} us each", ms(ns), ns as f64 / inflated as f64 / 1e3)));
        }
    } else {
        rows.push(Row::new("stages", "off: storage.stage_times"));
    }
    rows.extend(c.refused.counts().into_iter().map(|(name, n)| Row::alert(format!("refused: {name}"), format!("x{n}"))));
    if get(&c.unwritable) > 0 {
        rows.push(Row::alert("refused: destination the CPU can't write", format!("x{}", get(&c.unwritable))));
    }
    section("DirectStorage", format!("{}, {in_flight} in flight, {failed} failed", count(requests, "request")), rows)
}

fn audio() -> Section {
    use xsemu_audio::{acp, chad, heap, voices, xapu};
    let (v, o, d, a) = (&voices::STATS, &xapu::STATS, &chad::STATS, &acp::STATS);
    let voices_on = v.enabled.load(Ordering::Relaxed);
    let busy = get(&v.decode_nanos) + get(&o.nanos) + get(&d.nanos);
    let mut rows = vec![
        flagged(
            "XMA voices",
            format!("{voices_on} enabled, {} frames ({} bad), {}", get(&v.frames), get(&v.bad_frames), ms(get(&v.decode_nanos))),
            get(&v.bad_frames) > 0,
        ),
        flagged(
            "Opus",
            format!(
                "{} streams, {} packets ({} bad), {} refused, {}",
                o.streams.load(Ordering::Relaxed),
                get(&o.packets),
                get(&o.bad_packets),
                get(&o.refused),
                ms(get(&o.nanos))
            ),
            get(&o.bad_packets) + get(&o.refused) > 0,
        ),
        flagged(
            "DSP",
            format!(
                "{} streams, {} blocks ({} silent, not computed), {}",
                d.streams.load(Ordering::Relaxed),
                get(&d.blocks),
                get(&d.silent),
                ms(get(&d.nanos))
            ),
            get(&d.silent) > 0,
        ),
        flagged(
            "coprocessor",
            format!(
                "{} connected, {} commands, {} messages dropped, {} errors",
                acp::connected(),
                get(&a.commands),
                get(&a.dropped),
                get(&a.errors)
            ),
            get(&a.dropped) + get(&a.errors) > 0,
        ),
    ];
    if let Some(h) = heap::existing() {
        let [(cached, cached_used), (non_cached, non_cached_used)] = h.usage();
        let mb = |b: u32| f64::from(b) / MB;
        rows.push(Row::new(
            "APU heap",
            format!(
                "{:.1} of {:.1} MB cached, {:.2} of {:.2} MB non-cached",
                mb(cached_used),
                mb(cached),
                mb(non_cached_used),
                mb(non_cached)
            ),
        ));
    }
    rows.push(output());
    rows.extend(spatial());
    section("Audio", format!("{}, {} decoding", count(voices_on, "XMA voice"), ms(busy)), rows)
}

fn output() -> Row {
    use xsemu_audio::output;
    let s = &output::mixer().stats;
    let (underruns, failures) = (get(&s.underruns), get(&output::STATS.failures));
    let text = match output::status() {
        None => "not open".to_owned(),
        Some(_) => format!(
            "{}: {}, {:.1} s mixed, {}, {}",
            output::mode_name(),
            count(u64::from(s.streams.load(Ordering::Relaxed)), "stream"),
            get(&s.frames) as f64 / f64::from(output::mix::RATE),
            count(underruns, "underrun"),
            count(failures, "device failure"),
        ),
    };
    flagged("output", text, underruns + failures > 0)
}

/// Spatial sound, once the title opened a stream.
fn spatial() -> Option<Row> {
    use xsemu_audio::spatial::STATS as s;
    if get(&s.opened) == 0 {
        return None;
    }
    let dropped = get(&s.dropped);
    Some(flagged(
        "spatial",
        format!(
            "{}, {} static + {} dynamic objects (peak {}), {}, {} dropped",
            count(u64::from(s.streams.load(Ordering::Relaxed)), "stream"),
            s.statics.load(Ordering::Relaxed),
            s.dynamic.load(Ordering::Relaxed),
            s.peak_dynamic.load(Ordering::Relaxed),
            if get(&s.passes) == 1 { "1 pass".to_owned() } else { format!("{} passes", get(&s.passes)) },
            count(dropped, "frame"),
        ),
        dropped > 0,
    ))
}

fn write_tracking() -> Section {
    let s = &xsemu_memory::watch::STATS;
    let (armed, written, faults) = (get(&s.armed), get(&s.written), get(&s.faults));
    let summary = if armed + written + faults == 0 {
        "nothing armed".to_owned()
    } else {
        format!("{armed} pages armed, {written} written, {}", count(faults, "fault"))
    };
    let rows = vec![
        Row::new("pages", format!("{armed} armed, {written} written and not yet taken")),
        Row::new("first writes", format!("{} taken as faults, {}", faults, ms(get(&s.fault_ns)))),
    ];
    section("Write tracking", summary, rows)
}

fn page_remaps() -> Section {
    let s = &xsemu_memory::pages::STATS;
    let (batches, failed) = (get(&s.batches), get(&s.failed));
    let rows = vec![
        flagged("batches", format!("{batches}, {failed} failed and changed nothing, {}", ms(get(&s.ns))), failed > 0),
        Row::new("pages", format!("{} mapped as aliases, {} unmapped", get(&s.mapped), get(&s.unmapped))),
    ];
    let summary = if batches == 1 { "1 batch".to_owned() } else { format!("{batches} batches") };
    section("Page remaps", format!("{summary}, {failed} failed"), rows)
}

/// The planes of the newest frame the title presented, back to front.
fn screen_planes() -> Section {
    let (presents, planes) = xsemu_gpu::xs::planes::newest();
    planes_section(presents, &planes)
}

fn planes_section(presents: u64, planes: &[xsemu_gpu::xs::planes::Shown]) -> Section {
    use xsemu_gpu::xs::planes::{color_space_name, encoding};
    let rows = planes
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let source = match p.source {
                Some([l, t, r, b]) => format!("{l},{t} to {r},{b}"),
                None => "all of it".to_owned(),
            };
            let [l, t, r, b] = p.dest;
            let value = format!(
                "{}x{} · format {} · {} · flags {:#x} · filter {} · {source} at {l},{t} to {r},{b}",
                p.width,
                p.height,
                p.format,
                color_space_name(p.color_space),
                p.flags,
                p.scale_filter
            );
            flagged(&format!("plane {i}"), value, encoding(p.color_space).is_none())
        })
        .collect();
    let summary = if presents == 0 {
        "nothing presented yet".to_owned()
    } else {
        format!("{} · {} seen", count(planes.len() as u64, "plane"), count(presents, "present"))
    };
    section("Screen planes", summary, rows)
}

fn sources() -> Section {
    use xsemu_kernel::GameRuntime;
    let input = xsemu_input::status().trim_start_matches("GameInput: ");
    let runtime = xsemu_kernel::game_runtime();
    #[cfg_attr(not(windows), expect(unused_mut))]
    let mut rows = vec![
        Row::new("GameInput", input),
        Row::new(
            "game runtime",
            match runtime {
                GameRuntime::Host => "the PC's (Gaming Services), the Core's in front where they differ",
                GameRuntime::Core => "the Core's only",
            },
        ),
    ];
    #[cfg(windows)]
    rows.push(if xsemu_kernel::files::confined() {
        Row::new("sandbox", "confined at low integrity; the backstop held at start")
    } else {
        Row::alert("sandbox", "not confined")
    });
    let input_short = input.split([',', '(']).next().unwrap_or(input).trim();
    section("Sources", format!("GameInput {input_short}, runtime {}", GameRuntime::OPTIONS[runtime as usize]), rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(sections: &'a [Section], name: &str) -> &'a Section {
        sections.iter().find(|s| s.name == name).unwrap()
    }

    #[test]
    fn the_input_script_says_where_it_is() {
        let s = xsemu_input::script::Status {
            source: "menus.txt".into(),
            fired: 2,
            steps: 5,
            inputs: 3,
            next: Some("+2s pad A".into()),
            last: Some("12.0 s: pad A down".into()),
            done: false,
        };
        let section = scripted_input(&s);
        assert_eq!((section.name.as_str(), section.summary.as_str()), ("Scripted input", "playing · step 2 of 5"));
        assert!(section.rows.iter().any(|r| r.label == "next" && r.value == "+2s pad A"));
        assert_eq!(scripted_input(&xsemu_input::script::Status { done: true, ..s }).summary, "finished · step 2 of 5");
    }

    #[test]
    fn each_subsystem_has_its_section_from_its_own_counters() {
        xsemu_kernel::unimplemented::record("panel-test.dll!Missing", xsemu_kernel::unimplemented::Failure::Zero);
        xsemu_gpu::xs::failures::failed(-5, "panel::Site", String::new);
        let all = sections();
        let names: Vec<&str> = all.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["Traps", "GPU failures", "Screen planes", "Pipelines", "DirectStorage", "Audio", "Write tracking", "Page remaps", "Sources"]
        );
        assert_eq!(find(&all, "Pipelines").summary, "0 made, 0 refused, 0.0 ms in creation calls");
        let traps = find(&all, "Traps");
        assert!(traps.rows.iter().any(|r| r.label == "panel-test.dll!Missing" && r.value == "x1" && r.alert), "{traps:?}");
        let gpu = find(&all, "GPU failures");
        assert!(gpu.rows.iter().any(|r| r.label == "panel::Site" && r.value == "0xfffffffb x1"), "{gpu:?}");
        assert_eq!(find(&all, "DirectStorage").summary, "not asked for yet");
        assert!(find(&all, "Audio").rows.iter().any(|r| r.label == "output"));
        assert!(find(&all, "Sources").rows.iter().any(|r| r.label == "GameInput" && r.value == "not asked for yet"));
    }

    #[test]
    fn each_presented_plane_has_its_row() {
        use xsemu_gpu::xs::planes::Shown;
        let plane = |width, color_space| Shown {
            width,
            height: 2160,
            format: 28,
            color_space,
            flags: 0,
            scale_filter: 0,
            source: None,
            dest: [0.0, 0.0, 1.0, 1.0],
        };
        let s = planes_section(7, &[plane(3840, 0), plane(1920, 9)]);
        assert_eq!(s.summary, "2 planes · 7 presents seen");
        assert_eq!(s.rows[0].value, "3840x2160 · format 28 · full G2.2 BT.709 · flags 0x0 · filter 0 · all of it at 0,0 to 1,1");
        assert!(!s.rows[0].alert && s.rows[1].alert, "a colour space drawn as it is needs looking at");
        assert_eq!(planes_section(0, &[]).summary, "nothing presented yet");
    }

    #[test]
    fn a_long_list_says_how_many_it_left_out() {
        let mut rows = Vec::new();
        listed(&mut rows, (0..LIST + 3).map(|i| Row::new(i.to_string(), "")));
        assert_eq!((count(1u64, "site"), count(2u64, "site")), ("1 site".to_owned(), "2 sites".to_owned()));
        assert_eq!(rows.len(), LIST + 1);
        assert_eq!(rows[LIST].value, "and 3 more");
    }
}
