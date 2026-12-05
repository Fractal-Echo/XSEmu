//! The panels. Everything here reads the snapshot and the store; nothing measures.

use egui::{Color32, RichText, Ui};
use xsemu_settings::{Apply, Kind, Source, Store, Value};
use xsemu_telemetry::Domain;
use xsemu_telemetry::sampler::Snapshot;
use xsemu_telemetry::verdict::Kind as Verdict;

use crate::graph::{self, Band};
use crate::{FrameInfo, TitleSection};

const GREEN: Color32 = Color32::from_rgb(0x4c, 0xc2, 0x6a);
const AMBER: Color32 = Color32::from_rgb(0xe8, 0xb3, 0x39);
const RED: Color32 = Color32::from_rgb(0xe5, 0x53, 0x4b);
const BLUE: Color32 = Color32::from_rgb(0x5a, 0x9b, 0xe6);
const MB: f64 = 1024.0 * 1024.0;
/// A derived census row above this share of its total is shown in red: an unnamed GB is a bug.
const UNNAMED_LIMIT: f32 = 0.05;

const TITLE: &str = "XSEmu troubleshooting  (F3)";
/// The window's distance from the edges of the view.
const MARGIN: f32 = 12.0;

/// `overlay.start_panel`'s choices, and the panel each opens alone.
pub const PANELS: &[&str] = &["all", "title", "cpu", "gpu", "memory", "settings"];
pub const PANEL_NAMES: [Option<&str>; 6] = [None, Some("Title"), Some("CPU"), Some("GPU"), Some("Memory by owner"), Some("Live settings")];

/// Which panels start open: with `focus`, only that one; the Title panel as `title` says, or as
/// `title_now` says from this frame on.
#[derive(Clone, Copy, Debug)]
pub struct Starts {
    pub focus: Option<&'static str>,
    pub title: bool,
    pub title_now: Option<bool>,
}

/// The overlay's window; whether it drew the Title panel's header.
pub fn panels(ctx: &egui::Context, store: &Store, s: &Snapshot, info: &FrameInfo, build_ms: f32, starts: Starts) -> bool {
    let mut drew_title = false;
    let open = |name: &str| starts.focus.is_none_or(|f| f == name);
    let tall = (ctx.content_rect().height() - 2.0 * MARGIN).max(200.0);
    egui::Window::new(TITLE)
        .id(window_id())
        .default_pos(egui::pos2(MARGIN, MARGIN))
        .default_width(430.0)
        .default_height(tall)
        .max_height(tall)
        .resizable(true)
        .show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                verdict(ui, s);
                ui.separator();
                if !info.title.is_empty() {
                    egui::CollapsingHeader::new("Title")
                        .default_open(starts.title)
                        .open(starts.title_now)
                        .show(ui, |ui| title(ui, &info.title));
                    drew_title = true;
                }
                frame_graph(ui, s, info);
                section(ui, "CPU", cpu_summary(s), open("CPU"), |ui| cpu(ui, s));
                section(ui, "GPU", gpu_summary(s), open("GPU"), |ui| gpu(ui, s, info));
                section(ui, "Memory by owner", memory_summary(s), open("Memory by owner"), |ui| memory(ui, s));
                egui::CollapsingHeader::new("Live settings").default_open(open("Live settings")).show(ui, |ui| settings(ui, store));
                if !info.notes.is_empty() {
                    egui::CollapsingHeader::new("Workload").default_open(false).show(ui, |ui| {
                        for n in &info.notes {
                            ui.label(n);
                        }
                    });
                }
                ui.separator();
                ui.small(format!(
                    "overlay: {build_ms:.2} ms CPU, {:.2} ms GPU · sampler: {:.2} ms per sample",
                    info.overlay_gpu_ms, s.sample_ms
                ));
            });
        });
    drew_title
}

pub fn window_id() -> egui::Id {
    egui::Id::unique("xsemu.overlay")
}

/// A panel whose header carries its one-line summary, so it still says something when collapsed.
fn section(ui: &mut Ui, name: &str, summary: String, open: bool, body: impl FnOnce(&mut Ui)) {
    let header = if summary.is_empty() { name.to_owned() } else { format!("{name} · {summary}") };
    egui::CollapsingHeader::new(header).id_salt(name).default_open(open).show(ui, body);
}

fn cpu_summary(s: &Snapshot) -> String {
    if s.cores.is_empty() {
        return String::new();
    }
    let mean = s.cores.iter().sum::<f32>() / s.cores.len() as f32;
    format!("{} cores, mean {:.0}%", s.cores.len(), mean * 100.0)
}

fn gpu_summary(s: &Snapshot) -> String {
    let mut parts = Vec::new();
    if let Some(a) = &s.adapter {
        parts.push(a.name.clone());
    }
    if s.gpu_load.is_finite() {
        parts.push(format!("{:.0}%", s.gpu_load * 100.0));
    }
    if let Some(m) = s.gpu_memory {
        parts.push(format!("VRAM {:.0}/{:.0} MB", m.local_usage as f64 / MB, m.local_budget as f64 / MB));
    }
    parts.join(", ")
}

/// The process's committed RAM and its two largest named owners.
fn memory_summary(s: &Snapshot) -> String {
    let mut rows: Vec<_> = s.owners.iter().filter(|r| r.domain == Domain::Ram).collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.bytes));
    let mut parts = vec![format!("{:.0} MB committed", s.process.committed() as f64 / MB)];
    parts.extend(rows.iter().take(2).map(|r| format!("{} {:.0} MB", r.owner.label(), r.bytes as f64 / MB)));
    parts.join(", ")
}

fn verdict(ui: &mut Ui, s: &Snapshot) {
    let colour = match s.verdict.kind {
        Verdict::Balanced | Verdict::PresentLimited => GREEN,
        Verdict::NoFrames
        | Verdict::ShaderCompiles
        | Verdict::ThreadBound
        | Verdict::CpuBound
        | Verdict::GpuBound
        | Verdict::FrameWaits => AMBER,
        Verdict::VramOverBudget | Verdict::RamPressure => RED,
    };
    ui.label(RichText::new(&s.verdict.headline).strong().size(16.0).color(colour));
    ui.label(RichText::new(&s.verdict.evidence).weak());
    if !s.verdict.background.is_empty() {
        ui.label(RichText::new(&s.verdict.background).weak());
    }
}

fn frame_graph(ui: &mut Ui, s: &Snapshot, info: &FrameInfo) {
    let f = &s.frame;
    ui.label(format!("{:.1} fps · mean {:.2} ms · p99 {:.2} · worst {:.1} · stalls {}", f.fps, f.mean_ms, f.p99_ms, f.worst_ms, f.stalls));
    let worst = info.frames.iter().map(|x| x.interval_ms.max(if x.gpu_ms.is_finite() { x.gpu_ms } else { 0.0 })).fold(0.0, f32::max);
    let top = graph::ceiling_ms(worst);
    let (response, painter) = ui.allocate_painter(egui::vec2(ui.available_width().max(200.0), 120.0), egui::Sense::hover());
    let r = response.rect;
    painter.rect_filled(r, 2.0, Color32::from_black_alpha(160));
    let y = |ms: f32| r.bottom() - (ms / top).clamp(0.0, 1.0) * r.height();
    for (ms, label) in [(1000.0 / 60.0, "60"), (1000.0 / 30.0, "30")] {
        if ms < top {
            painter.line_segment([egui::pos2(r.left(), y(ms)), egui::pos2(r.right(), y(ms))], (1.0, Color32::from_gray(90)));
            painter.text(
                egui::pos2(r.right() - 2.0, y(ms) - 1.0),
                egui::Align2::RIGHT_BOTTOM,
                label,
                egui::FontId::monospace(9.0),
                Color32::from_gray(140),
            );
        }
    }
    let n = info.frames.len().max(1);
    let w = r.width() / n as f32;
    for (i, fr) in info.frames.iter().enumerate() {
        let x = r.left() + i as f32 * w;
        let colour = match graph::band(fr.interval_ms) {
            Band::Fast => GREEN,
            Band::Ok => AMBER,
            Band::Slow => RED,
        };
        painter.rect_filled(
            egui::Rect::from_min_max(egui::pos2(x, y(fr.interval_ms)), egui::pos2(x + w.max(1.0), r.bottom())),
            0.0,
            colour,
        );
    }
    let gpu: Vec<egui::Pos2> = info
        .frames
        .iter()
        .enumerate()
        .filter(|(_, fr)| fr.gpu_ms.is_finite())
        .map(|(i, fr)| egui::pos2(r.left() + (i as f32 + 0.5) * w, y(fr.gpu_ms)))
        .collect();
    if gpu.len() > 1 {
        painter.add(egui::Shape::line(gpu, (1.5, BLUE)));
    }
    painter.text(
        r.left_top() + egui::vec2(3.0, 2.0),
        egui::Align2::LEFT_TOP,
        format!("{top:.0} ms"),
        egui::FontId::monospace(9.0),
        Color32::from_gray(160),
    );
    ui.horizontal(|ui| {
        swatch(ui, |p, r| p.rect_filled(r.shrink(2.0), 1.0, GREEN));
        ui.colored_label(GREEN, "frame interval");
        swatch(ui, |p, r| p.line_segment([r.left_center(), r.right_center()], (1.5, BLUE)));
        ui.colored_label(BLUE, "GPU time");
    });
}

/// A legend key drawn as a shape, so it never depends on a glyph the font may lack.
fn swatch<R>(ui: &mut Ui, draw: impl FnOnce(&egui::Painter, egui::Rect) -> R) {
    let size = ui.text_style_height(&egui::TextStyle::Body);
    let (response, painter) = ui.allocate_painter(egui::vec2(size, size), egui::Sense::hover());
    draw(&painter, response.rect);
}

fn bar(ui: &mut Ui, fraction: f32, text: String, colour: Color32) {
    ui.add(egui::ProgressBar::new(fraction.clamp(0.0, 1.0)).text(text).fill(colour));
}

fn load_colour(load: f32) -> Color32 {
    if load >= 0.9 {
        RED
    } else if load >= 0.7 {
        AMBER
    } else {
        GREEN
    }
}

fn cpu(ui: &mut Ui, s: &Snapshot) {
    if s.cores.is_empty() {
        ui.label("No per-core data yet.");
        return;
    }
    let mean = s.cores.iter().sum::<f32>() / s.cores.len() as f32;
    ui.label(format!("{} logical cores · mean {:.0}%", s.cores.len(), mean * 100.0));
    let (response, painter) = ui.allocate_painter(egui::vec2(ui.available_width().max(200.0), 46.0), egui::Sense::hover());
    let r = response.rect;
    let w = r.width() / s.cores.len() as f32;
    for (i, load) in s.cores.iter().enumerate() {
        let x = r.left() + i as f32 * w;
        let cell = egui::Rect::from_min_max(egui::pos2(x + 1.0, r.top()), egui::pos2(x + w - 1.0, r.bottom() - 10.0));
        painter.rect_filled(cell, 1.0, Color32::from_gray(40));
        let top = cell.bottom() - cell.height() * load.clamp(0.0, 1.0);
        painter.rect_filled(egui::Rect::from_min_max(egui::pos2(cell.left(), top), cell.right_bottom()), 1.0, load_colour(*load));
        painter.text(
            egui::pos2(cell.center().x, r.bottom()),
            egui::Align2::CENTER_BOTTOM,
            i.to_string(),
            egui::FontId::monospace(8.0),
            Color32::from_gray(150),
        );
    }
    ui.label(RichText::new("Busiest threads (share of one core)").strong());
    egui::Grid::new("threads").num_columns(3).striped(true).show(ui, |ui| {
        for t in s.threads.iter().take(8) {
            ui.label(&t.name);
            ui.label(RichText::new(t.role.label()).weak());
            ui.colored_label(load_colour(t.load), format!("{:.0}%", t.load * 100.0));
            ui.end_row();
        }
    });
}

fn gpu(ui: &mut Ui, s: &Snapshot, info: &FrameInfo) {
    match &s.adapter {
        Some(a) => {
            ui.label(RichText::new(format!("{} ({}, {:.1} GB)", a.name, a.vendor(), a.dedicated_vram as f64 / (MB * 1024.0))).strong())
        }
        None => ui.label("No adapter."),
    };
    let load = s.gpu_load;
    if load.is_finite() {
        bar(ui, load, format!("load {:.0}% · {:.2} ms a frame", load * 100.0, info.gpu_frame_ms), load_colour(load));
    }
    for q in &s.queues {
        let text = if s.frame.mean_ms > 0.0 {
            format!("queue {} · {:.0}% · {:.2} ms a frame", q.name, q.load * 100.0, q.load * s.frame.mean_ms)
        } else {
            format!("queue {} · {:.0}%", q.name, q.load * 100.0)
        };
        bar(ui, q.load, text, load_colour(q.load));
    }
    if let Some(m) = s.gpu_memory {
        let share = if m.local_budget > 0 { m.local_usage as f32 / m.local_budget as f32 } else { 0.0 };
        bar(ui, share, format!("VRAM {:.0} of {:.0} MB budget", m.local_usage as f64 / MB, m.local_budget as f64 / MB), load_colour(share));
        ui.label(format!(
            "shared (system) memory used by the GPU: {:.0} MB of {:.0}",
            m.nonlocal_usage as f64 / MB,
            m.nonlocal_budget as f64 / MB
        ));
    }
    let refresh = info.refresh_hz.map_or("unknown".to_owned(), |hz| format!("{hz:.0} Hz"));
    ui.label(
        RichText::new(format!(
            "display {refresh} · vsync {} · tearing {}",
            if info.vsync { "on" } else { "off" },
            if info.tearing { "allowed" } else { "not supported" }
        ))
        .weak(),
    );
}

/// Each subsystem's rows, a section that has an alert in amber.
fn title(ui: &mut Ui, sections: &[TitleSection]) {
    for (i, part) in sections.iter().enumerate() {
        let alert = part.rows.iter().any(|r| r.alert);
        let name = RichText::new(&part.name).strong().color(if alert { AMBER } else { Color32::from_gray(220) });
        ui.horizontal_wrapped(|ui| {
            ui.label(name);
            ui.label(RichText::new(&part.summary).weak());
        });
        egui::Grid::new(("title", i)).num_columns(2).striped(true).show(ui, |ui| {
            for row in &part.rows {
                ui.label(RichText::new(&row.label).color(Color32::from_gray(170)));
                if row.alert {
                    ui.colored_label(RED, &row.value);
                } else {
                    ui.label(&row.value);
                }
                ui.end_row();
            }
        });
    }
}

fn memory(ui: &mut Ui, s: &Snapshot) {
    ui.label(format!(
        "process: commit {:.0} MB ({:.0} MB private, {:.0} MB in sections), {:.0} MB working set",
        s.process.committed() as f64 / MB,
        s.process.private_bytes as f64 / MB,
        s.process.sections as f64 / MB,
        s.process.working_set as f64 / MB
    ));
    ui.label(format!(
        "system: commit {:.1} of {:.1} GB · RAM {:.1} of {:.1} GB free",
        s.system.commit_total as f64 / (MB * 1024.0),
        s.system.commit_limit as f64 / (MB * 1024.0),
        s.system.available as f64 / (MB * 1024.0),
        s.system.total as f64 / (MB * 1024.0)
    ));
    for domain in Domain::ALL {
        let total = match domain {
            Domain::Ram => s.process.committed() as f64,
            Domain::Vram => s.gpu_memory.map_or(0.0, |m| m.local_usage as f64),
        };
        ui.label(RichText::new(format!("{} ({:.0} MB)", domain.label(), total / MB)).strong());
        egui::Grid::new(("owners", domain.label())).num_columns(2).show(ui, |ui| {
            for row in s.owners.iter().filter(|r| r.domain == domain) {
                ui.label(row.owner.label());
                let fraction = if total > 0.0 { (row.bytes as f64 / total) as f32 } else { 0.0 };
                bar(ui, fraction, format!("{:.1} MB", row.bytes as f64 / MB), BLUE);
                ui.end_row();
            }
            let (unnamed, label) = match domain {
                Domain::Ram => (s.unattributed_ram, "driver and other (unnamed)"),
                Domain::Vram => (s.unattributed_vram, "unnamed VRAM"),
            };
            let share = s.unattributed_share(domain);
            let colour = if share > UNNAMED_LIMIT { RED } else { Color32::from_gray(150) };
            ui.colored_label(colour, label);
            bar(ui, share, format!("{:.1} MB ({:.0}%)", unnamed as f64 / MB, share * 100.0), colour);
            ui.end_row();
        });
    }
}

fn settings(ui: &mut Ui, store: &Store) {
    let mut group = "";
    for (i, def) in store.defs().iter().enumerate() {
        if def.group != group {
            group = def.group;
            ui.label(RichText::new(group).strong());
        }
        let value = store.value(i);
        let mut next = None;
        ui.horizontal(|ui| {
            match (def.kind, value) {
                (Kind::Bool { .. }, Value::Bool(mut b)) => {
                    if ui.checkbox(&mut b, def.label).changed() {
                        next = Some(Value::Bool(b));
                    }
                }
                (Kind::Int { min, max, unit, .. }, Value::Int(mut v)) => {
                    if ui.add(egui::Slider::new(&mut v, min..=max).text(format!("{} ({unit})", def.label))).changed() {
                        next = Some(Value::Int(v));
                    }
                }
                (Kind::Float { min, max, unit, .. }, Value::Float(mut v)) => {
                    if ui.add(egui::Slider::new(&mut v, min..=max).text(format!("{} ({unit})", def.label))).changed() {
                        next = Some(Value::Float(v));
                    }
                }
                (Kind::Choice { options, .. }, Value::Choice(c)) => {
                    let mut c = c as usize;
                    egui::ComboBox::from_label(def.label).selected_text(options.get(c).copied().unwrap_or("?")).show_ui(ui, |ui| {
                        for (j, o) in options.iter().enumerate() {
                            if ui.selectable_value(&mut c, j, *o).changed() {
                                next = Some(Value::Choice(j as u32));
                            }
                        }
                    });
                }
                _ => {
                    ui.label(def.label);
                }
            }
            if def.apply == Apply::Restart {
                ui.label(RichText::new("applies on relaunch").small().color(AMBER));
            }
        })
        .response
        .on_hover_text(def.help);
        if let Some(v) = next {
            let _ = store.set_index(i, v, Source::Overlay);
        }
    }
}
