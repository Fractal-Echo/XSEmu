# `core/crates/overlay/`

The F3 overlay: its panels, the frame-time graph and its own D3D12 renderer.

The map of this crate: what each file owns and where its tests are. A PR that adds, moves or removes
a path in this crate updates this file. The Core's rules and how to build and test it are in the
root [AGENTS.md](../../../AGENTS.md).

## Owns

The F3 overlay: panels (`ui.rs`), the frame-time graph's scale (`graph.rs`), input, and its own D3D12 renderer (`d3d12.rs`)

## Tests

`lib.rs`, `graph.rs` (headless egui)
