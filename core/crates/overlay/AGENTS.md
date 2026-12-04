# `core/crates/overlay/`

The F3 overlay: its panels, the frame-time graph and its own D3D12 renderer.

The map of this crate: what each file owns and where its tests are. A PR that adds, moves or removes
a path in this crate updates this file. The Core's rules and how to build and test it are in the
root [AGENTS.md](../../../AGENTS.md).

## Owns

The F3 overlay: panels (`ui.rs`, with the Title panel that draws the `TitleSection`s the executable hands it in `FrameInfo::title`), the frame-time graph's scale (`graph.rs`), input, the settings `overlay.scale` and `overlay.open` (open from the first frame), `overlay.start_panel` (one panel starts open, the rest as their summaries) and `overlay.title_collapsed` (the Title panel shows its header only, on by default, followed live) in `lib.rs`, and its own D3D12 renderer (`d3d12.rs`)

## Tests

`lib.rs`, `graph.rs` (headless egui)
