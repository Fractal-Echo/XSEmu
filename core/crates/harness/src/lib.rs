//! The Phase 1 harness: a workload whose GPU cost, CPU threads and memory are live settings, so
//! every panel of the overlay moves when a knob turns. Its threads are named `title-sim/<n>` with
//! the harness role, and its memory is charged to the owners a title's would be (`title.graphics`
//! for RAM, `gpu.textures` for VRAM), so the census reads as it will with a title.

#[cfg(windows)]
pub mod gpu;
#[cfg(windows)]
pub mod title;
pub mod workload;

use xsemu_settings::{Apply, Def, Kind};

pub const SETTINGS: &[Def] = &[
    Def {
        id: "harness.title",
        group: "Harness",
        label: "Synthetic title",
        help: "Run a synthetic title on the console's d3d12 (d3d12_xs) in place of the harness's own drawing: it clears and copies into its own display resources and presents them at its frame rate.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
    Def {
        id: "harness.title_hz",
        group: "Harness",
        label: "Synthetic title frame rate",
        help: "The frame interval the synthetic title sets with SetFrameIntervalX.",
        kind: Kind::Int { min: 15, max: 120, default: 30, unit: "Hz" },
        apply: Apply::Live,
    },
    Def {
        id: "harness.gpu_iterations",
        group: "Harness",
        label: "GPU work per pixel",
        help: "Loop iterations of the full-screen shader; raise it to make the frame GPU-bound.",
        kind: Kind::Int { min: 0, max: 4000, default: 48, unit: "iterations" },
        apply: Apply::Live,
    },
    Def {
        id: "harness.draws",
        group: "Harness",
        label: "Full-screen draws",
        help: "Draws of the shader per frame.",
        kind: Kind::Int { min: 1, max: 64, default: 2, unit: "draws" },
        apply: Apply::Live,
    },
    Def {
        id: "harness.cpu_threads",
        group: "Harness",
        label: "Title-like threads",
        help: "Worker threads that stand in for a title's threads.",
        kind: Kind::Int { min: 0, max: 32, default: 4, unit: "threads" },
        apply: Apply::Live,
    },
    Def {
        id: "harness.cpu_busy",
        group: "Harness",
        label: "Thread load",
        help: "How busy each worker is.",
        kind: Kind::Int { min: 0, max: 100, default: 30, unit: "%" },
        apply: Apply::Live,
    },
    Def {
        id: "harness.present_cpu_ms",
        group: "Harness",
        label: "Present-thread work",
        help: "CPU time the present thread spends per frame before recording, like a submission cost.",
        kind: Kind::Float { min: 0.0, max: 50.0, default: 1.0, unit: "ms" },
        apply: Apply::Live,
    },
    Def {
        id: "harness.hitch_ms",
        group: "Harness",
        label: "Hitch length",
        help: "A stall added once every \"hitch interval\" frames, to see spikes in the graph.",
        kind: Kind::Int { min: 0, max: 500, default: 0, unit: "ms" },
        apply: Apply::Live,
    },
    Def {
        id: "harness.hitch_every",
        group: "Harness",
        label: "Hitch interval",
        help: "Frames between hitches.",
        kind: Kind::Int { min: 1, max: 600, default: 120, unit: "frames" },
        apply: Apply::Live,
    },
    Def {
        id: "harness.title_ram_mb",
        group: "Harness",
        label: "Title RAM",
        help: "Memory held and touched as if it were the title's graphics memory.",
        kind: Kind::Int { min: 0, max: 8192, default: 512, unit: "MB" },
        apply: Apply::Live,
    },
    Def {
        id: "harness.vram_mb",
        group: "Harness",
        label: "Texture VRAM",
        help: "VRAM held in 64 MB buffers, as if it were textures.",
        kind: Kind::Int { min: 0, max: 8192, default: 256, unit: "MB" },
        apply: Apply::Live,
    },
];
