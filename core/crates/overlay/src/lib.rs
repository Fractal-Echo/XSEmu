//! The F3 troubleshooting overlay (docs/core/ARCHITECTURE.md, section 2.1).
//!
//! Drawn by the Core into its own swap chain as the last pass before Present. Hidden, it costs one
//! branch: [`Overlay::build`] returns `None` without touching egui. Shown, it builds the panels
//! from the latest telemetry snapshot, tessellates them, and [`d3d12::Renderer`] draws them in one
//! pass with one pipeline state.

#[cfg(windows)]
pub mod d3d12;
mod graph;
mod ui;

use std::sync::Arc;
use std::time::Instant;

pub use egui;
use xsemu_settings::{Apply, Def, Kind, Store};
use xsemu_telemetry::frames::Frame;
use xsemu_telemetry::sampler::Snapshot;

pub const SETTINGS: &[Def] = &[
    Def {
        id: "overlay.scale",
        group: "Overlay",
        label: "Overlay scale",
        help: "Size of the overlay's text and panels.",
        kind: Kind::Float { min: 0.75, max: 2.0, default: 1.0, unit: "x" },
        apply: Apply::Live,
    },
    Def {
        id: "overlay.open",
        group: "Overlay",
        label: "Open at start",
        help: "Shows the overlay from the first frame, without pressing F3.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
    Def {
        id: "overlay.start_panel",
        group: "Overlay",
        label: "Open panel at start",
        help: "all: every panel starts open. Another: only that one starts open and the rest show just their one-line summaries, so it fits on screen (for a frame grab of one panel).",
        kind: Kind::Choice { options: ui::PANELS, default: 0 },
        apply: Apply::Restart,
    },
    Def {
        id: "overlay.title_collapsed",
        group: "Overlay",
        label: "Title panel collapsed",
        help: "Shows the Title panel as its header only, so the overlay covers less of the game. Opening the Title panel with overlay.start_panel overrides it at start.",
        kind: Kind::Bool { default: true },
        apply: Apply::Live,
    },
];

/// Platform-neutral input, in physical pixels of the Core's window.
#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    PointerMoved { x: f32, y: f32 },
    PointerLeft,
    Button { primary: bool, down: bool },
    Wheel { lines: f32 },
    Key { key: egui::Key, down: bool },
    Text(String),
    FocusLost,
}

/// What the overlay shows beside the snapshot: the newest frames and costs only the present
/// thread knows.
#[derive(Clone, Debug, Default)]
pub struct FrameInfo {
    pub frames: Vec<Frame>,
    pub gpu_frame_ms: f32,
    pub overlay_gpu_ms: f32,
    pub refresh_hz: Option<f32>,
    pub vsync: bool,
    pub tearing: bool,
    /// Free-form lines from whoever hosts the overlay (the harness describes its workload here).
    pub notes: Vec<String>,
    /// The Title panel: what the title's subsystems report, gathered by the executable.
    pub title: Vec<TitleSection>,
}

/// One part of the Title panel: a subsystem, its one-line summary and its rows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TitleSection {
    pub name: String,
    pub summary: String,
    pub rows: Vec<TitleRow>,
}

/// A label and its value; `alert` marks one that needs looking at (a trap, a failure, a refusal).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TitleRow {
    pub label: String,
    pub value: String,
    pub alert: bool,
}

impl TitleRow {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> TitleRow {
        TitleRow { label: label.into(), value: value.into(), alert: false }
    }

    pub fn alert(label: impl Into<String>, value: impl Into<String>) -> TitleRow {
        TitleRow { label: label.into(), value: value.into(), alert: true }
    }
}

/// One frame of overlay output for the renderer, which must consume `textures` (egui checks that
/// texture deltas are never dropped unapplied).
pub struct Output {
    pub primitives: Vec<egui::ClippedPrimitive>,
    pub textures: egui::TexturesDelta,
    pub pixels_per_point: f32,
}

pub struct Overlay {
    ctx: egui::Context,
    store: Arc<Store>,
    scale: xsemu_settings::Key<f64>,
    visible: bool,
    /// The one panel that starts open (`overlay.start_panel`), or every one.
    focus: Option<&'static str>,
    title_collapsed: xsemu_settings::Key<bool>,
    /// `overlay.title_collapsed` as last read.
    title_was_collapsed: bool,
    /// The Title panel's state after the setting changed, kept until the panel is drawn with it
    /// (a collapsed window draws no panels).
    title_pending: Option<bool>,
    events: Vec<egui::Event>,
    pointer: Option<egui::Pos2>,
    started: Instant,
    /// CPU time of the last build and tessellation.
    pub build_ms: f32,
}

impl Overlay {
    /// The overlay, open from the start when `overlay.open` says so.
    pub fn new(store: Arc<Store>) -> Result<Overlay, xsemu_settings::Error> {
        let scale = store.key("overlay.scale")?;
        let visible = store.get(store.key::<bool>("overlay.open")?);
        let focus = ui::PANEL_NAMES[store.get(store.key::<u32>("overlay.start_panel")?) as usize];
        let title_collapsed = store.key("overlay.title_collapsed")?;
        let title_was_collapsed = store.get(title_collapsed);
        let ctx = egui::Context::default();
        ctx.set_visuals(egui::Visuals::dark());
        Ok(Overlay {
            ctx,
            store,
            scale,
            visible,
            focus,
            title_collapsed,
            title_was_collapsed,
            title_pending: None,
            events: Vec::new(),
            pointer: None,
            started: Instant::now(),
            build_ms: 0.0,
        })
    }

    pub fn visible(&self) -> bool {
        self.visible
    }

    pub fn set_visible(&mut self, on: bool) {
        self.visible = on;
        if !on {
            self.events.clear();
        }
    }

    pub fn toggle(&mut self) {
        self.set_visible(!self.visible);
    }

    /// Whether the overlay wants the pointer: over a panel or dragging one. The title gets pointer
    /// input otherwise.
    pub fn wants_pointer(&self) -> bool {
        self.visible && (self.ctx.egui_wants_pointer_input() || self.ctx.is_pointer_over_egui())
    }

    /// Whether a field of the overlay is being edited, so keys go to it and not the title.
    pub fn wants_keyboard(&self) -> bool {
        self.visible && self.ctx.egui_wants_keyboard_input()
    }

    pub fn input(&mut self, input: Input) {
        if !self.visible {
            return;
        }
        let ppp = self.pixels_per_point();
        let event = match input {
            Input::PointerMoved { x, y } => {
                let p = egui::pos2(x / ppp, y / ppp);
                self.pointer = Some(p);
                egui::Event::PointerMoved(p)
            }
            Input::PointerLeft => {
                self.pointer = None;
                egui::Event::PointerGone
            }
            Input::Button { primary, down } => {
                let Some(pos) = self.pointer else { return };
                egui::Event::PointerButton {
                    pos,
                    button: if primary { egui::PointerButton::Primary } else { egui::PointerButton::Secondary },
                    pressed: down,
                    modifiers: egui::Modifiers::NONE,
                }
            }
            Input::Wheel { lines } => egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, lines),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: egui::Modifiers::NONE,
            },
            Input::Key { key, down } => {
                egui::Event::Key { key, physical_key: None, pressed: down, repeat: false, modifiers: egui::Modifiers::NONE }
            }
            Input::Text(t) => egui::Event::Text(t),
            Input::FocusLost => egui::Event::WindowFocused(false),
        };
        self.events.push(event);
    }

    /// One pass of the panels, the Title panel following `overlay.title_collapsed` once it changed.
    fn pass_panels(
        &mut self,
        raw: egui::RawInput,
        store: &Store,
        snapshot: &Snapshot,
        info: &FrameInfo,
        build_ms: f32,
    ) -> egui::FullOutput {
        let collapsed = self.store.get(self.title_collapsed);
        if collapsed != self.title_was_collapsed {
            self.title_pending = Some(!collapsed);
            self.title_was_collapsed = collapsed;
        }
        let title = self.focus == Some("Title") || (self.focus.is_none() && !collapsed);
        let starts = ui::Starts { focus: self.focus, title, title_now: self.title_pending };
        let mut drew_title = false;
        let out = self.ctx.run_pass(raw, |ctx| drew_title = ui::panels(ctx, store, snapshot, info, build_ms, starts));
        if drew_title {
            self.title_pending = None;
        }
        out
    }

    fn pixels_per_point(&self) -> f32 {
        self.store.get(self.scale) as f32
    }

    /// Builds this frame's overlay, or returns `None` at once while hidden.
    pub fn build(&mut self, width: u32, height: u32, snapshot: &Snapshot, info: &FrameInfo) -> Option<Output> {
        if !self.visible {
            return None;
        }
        let started = Instant::now();
        let _scope = xsemu_telemetry::alloc::owner_scope(xsemu_telemetry::Owner::Overlay);
        let ppp = self.pixels_per_point();
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width as f32 / ppp, height as f32 / ppp))),
            time: Some(self.started.elapsed().as_secs_f64()),
            focused: true,
            events: std::mem::take(&mut self.events),
            ..Default::default()
        };
        raw.viewports.entry(egui::ViewportId::ROOT).or_default().native_pixels_per_point = Some(ppp);
        let store = self.store.clone();
        let build_ms = self.build_ms;
        let out = self.pass_panels(raw, &store, snapshot, info, build_ms);
        let textures = out.textures_delta;
        let primitives = self.ctx.tessellate(out.shapes, out.pixels_per_point);
        self.build_ms = started.elapsed().as_secs_f32() * 1000.0;
        Some(Output { primitives, textures, pixels_per_point: out.pixels_per_point })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xsemu_telemetry::frames::Frame;

    fn store() -> Arc<Store> {
        let mut defs = SETTINGS.to_vec();
        defs.push(Def {
            id: "gpu.raytracing",
            group: "GPU",
            label: "Ray tracing",
            help: "",
            kind: Kind::Bool { default: false },
            apply: Apply::Restart,
        });
        Arc::new(Store::new(defs).unwrap())
    }

    fn info() -> FrameInfo {
        FrameInfo {
            frames: (0..240).map(|i| Frame { interval_ms: 16.0 + (i % 7) as f32, cpu_ms: 3.0, gpu_ms: 9.0 }).collect(),
            gpu_frame_ms: 9.0,
            notes: vec!["synthetic".into()],
            title: vec![TitleSection {
                name: "Traps".into(),
                summary: "kernel.traps = log · 1 call, 3 times".into(),
                rows: vec![TitleRow::new("mode", "log"), TitleRow::alert("last", "kernel32 GetThing x3")],
            }],
            ..FrameInfo::default()
        }
    }

    #[test]
    fn hidden_costs_nothing_and_shown_draws_panels() {
        let mut o = Overlay::new(store()).unwrap();
        assert!(o.build(1280, 720, &Snapshot::default(), &info()).is_none());
        o.toggle();
        let mut first = o.build(1280, 720, &Snapshot::default(), &info()).unwrap();
        assert!(!first.textures.set.is_empty(), "the first frame uploads the font atlas");
        first.textures.clear();
        let mut second = o.build(1280, 720, &Snapshot::default(), &info()).unwrap();
        second.textures.clear();
        assert!(!second.primitives.is_empty(), "egui lays a new window out on its first pass and draws it from the second");
    }

    fn texts(shape: &egui::Shape, out: &mut Vec<(egui::FontId, String)>) {
        match shape {
            egui::Shape::Text(t) => {
                for section in &t.galley.job.sections {
                    out.push((
                        section.format.font_id.clone(),
                        t.galley.job.text[section.byte_range.start.0..section.byte_range.end.0].to_owned(),
                    ));
                }
            }
            egui::Shape::Vec(v) => v.iter().for_each(|s| texts(s, out)),
            _ => {}
        }
    }

    /// Runs the panels for one pass on a view of `width` x `height` points.
    fn pass(o: &mut Overlay, width: f32, height: f32) -> egui::FullOutput {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height))),
            ..Default::default()
        };
        let store = o.store.clone();
        let s = Snapshot { queues: vec![xsemu_telemetry::gpu::QueueLoad { name: "direct0".into(), load: 0.25 }], ..Snapshot::default() };
        let mut out = o.pass_panels(raw, &store, &s, &info(), 0.0);
        out.textures_delta.clear();
        out
    }

    #[test]
    fn every_character_drawn_has_a_glyph_in_its_font() {
        let s = store();
        s.set("overlay.title_collapsed", xsemu_settings::Value::Bool(false), xsemu_settings::Source::File).unwrap();
        let mut o = Overlay::new(s).unwrap();
        pass(&mut o, 1280.0, 720.0);
        let mut found = Vec::new();
        for c in pass(&mut o, 1280.0, 720.0).shapes {
            texts(&c.shape, &mut found);
        }
        assert!(found.iter().any(|(_, t)| t == "frame interval"), "the legend is drawn");
        assert!(found.iter().any(|(_, t)| t.starts_with("queue direct0 · 25%")), "each queue's GPU time is drawn");
        for text in ["Title", "Traps", "kernel.traps = log · 1 call, 3 times", "last", "kernel32 GetThing x3"] {
            assert!(found.iter().any(|(_, t)| t == text), "the Title panel draws {text:?}");
        }
        for (font, text) in found {
            for ch in text.chars().filter(|c| !c.is_whitespace()) {
                assert!(o.ctx.fonts_mut(|f| f.has_glyph(&font, ch)), "{ch:?} in {text:?} has no glyph in {font:?}");
            }
        }
    }

    #[test]
    fn the_window_opens_as_tall_as_the_view_and_never_past_it() {
        let mut o = Overlay::new(store()).unwrap();
        let mut rect = |height: f32| {
            o.ctx.memory_mut(|m| m.reset_areas());
            pass(&mut o, 1280.0, height);
            pass(&mut o, 1280.0, height);
            o.ctx.memory(|m| m.area_rect(ui::window_id())).unwrap()
        };
        let tall = rect(720.0);
        assert!(tall.height() > 600.0 && tall.bottom() <= 720.0, "{tall:?}");
        let short = rect(400.0);
        assert!(short.bottom() <= 400.0, "a short view scrolls instead: {short:?}");
    }

    /// With one panel chosen to start open, it is drawn whole and the others only as their headers.
    #[test]
    fn a_start_panel_opens_alone() {
        let drawn = |panel: u32| {
            let s = store();
            s.set("overlay.start_panel", xsemu_settings::Value::Choice(panel), xsemu_settings::Source::File).unwrap();
            s.set("overlay.title_collapsed", xsemu_settings::Value::Bool(false), xsemu_settings::Source::File).unwrap();
            let mut o = Overlay::new(s).unwrap();
            pass(&mut o, 1280.0, 720.0);
            let mut found = Vec::new();
            for c in pass(&mut o, 1280.0, 720.0).shapes {
                texts(&c.shape, &mut found);
            }
            found.into_iter().map(|(_, t)| t).collect::<Vec<_>>()
        };
        let all = drawn(0);
        assert!(all.iter().any(|t| t == "kernel32 GetThing x3") && all.iter().any(|t| t.starts_with("process: commit")), "all open");
        let memory = drawn(ui::PANELS.iter().position(|&p| p == "memory").unwrap() as u32);
        assert!(memory.iter().any(|t| t.starts_with("process: commit")), "the memory panel is open");
        assert!(memory.iter().any(|t| t == "Title"), "the Title panel's header is drawn");
        assert!(!memory.iter().any(|t| t == "kernel32 GetThing x3"), "but not its rows");
    }

    /// The Title panel starts as its header only, follows the setting live, and opens at start
    /// when it is the start panel.
    #[test]
    fn the_title_panel_starts_collapsed_and_follows_its_setting() {
        let texts_of = |o: &mut Overlay| {
            let mut found = Vec::new();
            for c in pass(o, 1280.0, 720.0).shapes {
                texts(&c.shape, &mut found);
            }
            found.into_iter().map(|(_, t)| t).collect::<Vec<_>>()
        };
        let s = store();
        let mut o = Overlay::new(s.clone()).unwrap();
        o.ctx.all_styles_mut(|style| style.animation_time = 0.0);
        pass(&mut o, 1280.0, 720.0);
        let collapsed = texts_of(&mut o);
        assert!(collapsed.iter().any(|t| t == "Title"), "its header is drawn");
        assert!(!collapsed.iter().any(|t| t == "kernel32 GetThing x3"), "but not its rows");
        assert!(collapsed.iter().any(|t| t.starts_with("process: commit")), "the other panels stay open");
        s.set("overlay.title_collapsed", xsemu_settings::Value::Bool(false), xsemu_settings::Source::Overlay).unwrap();
        pass(&mut o, 1280.0, 720.0);
        assert!(texts_of(&mut o).iter().any(|t| t == "kernel32 GetThing x3"), "turning it off opens the panel");
        s.set("overlay.title_collapsed", xsemu_settings::Value::Bool(true), xsemu_settings::Source::Overlay).unwrap();
        pass(&mut o, 1280.0, 720.0);
        assert!(!texts_of(&mut o).iter().any(|t| t == "kernel32 GetThing x3"), "and turning it on collapses it again");
        let window = |o: &Overlay, open: bool| {
            let id = ui::window_id().with("collapsing");
            let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(&o.ctx, id, true);
            state.set_open(open);
            state.store(&o.ctx);
        };
        window(&o, false);
        s.set("overlay.title_collapsed", xsemu_settings::Value::Bool(false), xsemu_settings::Source::Overlay).unwrap();
        pass(&mut o, 1280.0, 720.0);
        assert!(!texts_of(&mut o).iter().any(|t| t == "kernel32 GetThing x3"), "a collapsed window draws no panels");
        window(&o, true);
        pass(&mut o, 1280.0, 720.0);
        assert!(texts_of(&mut o).iter().any(|t| t == "kernel32 GetThing x3"), "reopened, the window shows the change made meanwhile");
        let focused = store();
        focused.set("overlay.start_panel", xsemu_settings::Value::Choice(1), xsemu_settings::Source::File).unwrap();
        let mut o = Overlay::new(focused).unwrap();
        pass(&mut o, 1280.0, 720.0);
        assert!(texts_of(&mut o).iter().any(|t| t == "kernel32 GetThing x3"), "the Title start panel opens it");
    }

    #[test]
    fn the_setting_opens_it_from_the_start() {
        assert!(!Overlay::new(store()).unwrap().visible(), "closed by default");
        let open = store();
        open.set("overlay.open", xsemu_settings::Value::Bool(true), xsemu_settings::Source::File).unwrap();
        assert!(Overlay::new(open).unwrap().visible());
    }

    #[test]
    fn input_is_dropped_while_hidden() {
        let mut o = Overlay::new(store()).unwrap();
        o.input(Input::PointerMoved { x: 10.0, y: 10.0 });
        assert!(o.events.is_empty());
        o.set_visible(true);
        o.input(Input::PointerMoved { x: 10.0, y: 10.0 });
        o.input(Input::Button { primary: true, down: true });
        assert_eq!(o.events.len(), 2);
    }
}
