# `core/crates/harness/`

The synthetic workload and the synthetic title that stand in for a title.

The map of this crate: what each file owns and where its tests are. A PR that adds, moves or removes
a path in this crate updates this file. The Core's rules and how to build and test it are in the
root [AGENTS.md](../../../AGENTS.md).

## Owns

The synthetic workload that stands in for a title: CPU threads and title RAM (`workload.rs`), GPU shader load and texture VRAM (`gpu.rs`), a synthetic title that drives `d3d12_xs` through its exports and tables (clears, copies, `PresentX` at the rate it sets; setting `harness.title`) (`title.rs`), all live settings

## Tests

`workload.rs`; `title.rs` (Windows)
