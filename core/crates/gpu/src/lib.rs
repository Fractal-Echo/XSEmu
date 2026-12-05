//! D3D12.X to D3D12 (docs/core/ARCHITECTURE.md, section 6).
//!
//! Phase 1 holds the host side the overlay and harness need: the adapter and device
//! ([`device`]), the swap chain, frame slots and GPU timestamps ([`present`]), and the GPU
//! settings. The console's d3d12 is [`xs`], the console GPU's descriptors and formats are
//! [`formats`], and the console's `xg_xs` layout library [`xg`]; packets and ray tracing come later (`src/packets/`, `src/rt/`).

#[cfg(windows)]
pub mod blit;
pub mod cpu_times;
#[cfg(windows)]
pub mod d3d;
#[cfg(windows)]
pub mod debug_layer;
#[cfg(windows)]
pub mod device;
#[cfg(windows)]
pub mod dispatch;
pub mod formats;
#[cfg(windows)]
pub mod present;
#[cfg(windows)]
pub mod removed;
#[cfg(windows)]
pub mod shader;
pub mod xg;
pub mod xs;

use xsemu_settings::{Apply, Def, Kind};

/// `gpu.section_window`'s choices, and their sizes in bytes.
pub const SECTION_WINDOWS: &[&str] = &["16mib", "2mib", "64kib"];
pub const SECTION_WINDOW_BYTES: [u64; 3] = [16 << 20, 2 << 20, 64 << 10];
/// `gpu.section_window`'s default: a window is the buffer's own bytes, rounded out to 64 KiB.
pub const SECTION_WINDOW_DEFAULT: usize = 2;

pub const SETTINGS: &[Def] = &[
    Def {
        id: "gpu.raytracing",
        group: "GPU",
        label: "Ray tracing",
        help: "Off: the title is told there's no ray tracing, builds and ray dispatches are dropped (the acceleration-structure builder's compute pipelines with them), and traversal finds an empty structure.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.log_failures",
        group: "GPU",
        label: "Log GPU failures",
        help: "Log every failing result a d3d12_xs or xg_xs function or method returns to the title, with the method and its inputs, once per method and result (a pipeline's once per reason).",
        kind: Kind::Bool { default: true },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.activity",
        group: "GPU",
        label: "Log GPU activity",
        help: "Diagnostics: every 10 seconds, log how many presents, frame events, frame intervals, submits, fence signals and waits, draws and dispatches the title made since the last line, what filling placed textures from title memory cost, write tracking's pages and faults, and the host queues' load.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.time_calls",
        group: "GPU",
        label: "Time draws and dispatches",
        help: "Diagnostics: bracket each draw and dispatch with two GPU timestamps and, with gpu.activity on, log every 10 seconds the programs whose calls took the most GPU time. Costs two timestamps a call.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.cpu_times",
        group: "GPU",
        label: "Time D3D12.X calls on the CPU",
        help: "Diagnostics: time each D3D12.X call the title's threads make into the Core (draws, dispatches, ExecuteIndirect, pipeline and root argument sets, barriers, copies, clears, ExecuteCommandLists, page remaps, presents) and, with gpu.activity on, log every 10 seconds each kind's calls, time, time a call and longest call. Costs two clock reads a call.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.slow_compiles",
        group: "GPU",
        label: "Log slow pipeline compiles",
        help: "Diagnostics: log each driver compile of a pipeline that takes at least this many seconds, with its programs as gpu.time_calls names them, each one's DXIL size and VGPRs, and the buffer words it was built for. 0 is off.",
        kind: Kind::Int { min: 0, max: 3600, default: 0, unit: "s" },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.probe",
        group: "GPU",
        label: "Watch one dword of title memory",
        help: "Diagnostics: read one dword of title memory back after every draw, dispatch, copy, UAV clear, query resolve and immediate write, on every queue, and with gpu.activity on log every 10 seconds how often it went up and down and after which calls. 0 is off, 1 follows the arguments of the indirect dispatch that took the most GPU time (with gpu.time_calls), anything else is the dword's title GPU address. Costs a global barrier and a copy a call.",
        kind: Kind::Int { min: 0, max: 1 << 47, default: 0, unit: "" },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.capture_shaders",
        group: "GPU",
        label: "Capture shaders",
        help: "Diagnostics: write each distinct shader container the title hands to pipeline creation, and each distinct serialized pipeline it deserializes, to xsemu-captured-shaders in the run's sandbox, for xsemu-core shaders to count.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.shader_cache",
        group: "GPU",
        label: "Translation cache",
        help: "Keep each program's translation in xsemu-shader-cache and each compiled pipeline in xsemu-pipeline-cache in the run's sandbox, so the next launch reads them back instead of translating and compiling again.",
        kind: Kind::Bool { default: true },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.async_pipelines",
        group: "GPU",
        label: "Compile pipelines in the background",
        help: "Hand the title each pipeline at once and compile it on background threads; the first draw or dispatch that uses it waits for it, or is skipped under gpu.skip_compiling. Off compiles each in its creation call.",
        kind: Kind::Bool { default: true },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.section_window",
        group: "GPU",
        label: "Title memory window",
        help: "How much of a section of the title's memory is opened as one GPU heap around a buffer placed on it: the buffer's bytes rounded out to this grid. Opening a heap commits and pins every page of it, so a smaller window keeps the title's memory nearer to what it uses, at the cost of more heaps.",
        kind: Kind::Choice { options: SECTION_WINDOWS, default: SECTION_WINDOW_DEFAULT as u32 },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.lazy_pipelines",
        group: "GPU",
        label: "Build pipelines when first used",
        help: "A pipeline is translated and compiled the first time a draw or dispatch binds it, not when the title creates it: titles create thousands they never draw with. The first draw with it is skipped under gpu.skip_compiling and gpu.async_pipelines; with async pipelines off it waits for the build. A program the translator refuses no longer fails the creation call: each draw with it is dropped, and the refusal is logged and counted at its first bind. Off builds each in its creation call.",
        kind: Kind::Bool { default: true },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.specialize_buffers",
        group: "GPU",
        label: "Build pipelines for the buffers bound",
        help: "With lazy pipelines, a pipeline is built for the formats and range modes of the buffers its first draws bind (each V#'s word 3, read where the program loads it), so the driver compiles only that shape's decode instead of every format's. Another shape gets its own build, up to 4 a pipeline; past them, the build that decodes each buffer as it runs. Off builds each pipeline once, for any buffer.",
        kind: Kind::Bool { default: true },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.skip_compiling",
        group: "GPU",
        label: "Skip draws while pipelines compile",
        help: "A draw or dispatch whose pipeline's background compile is still running is skipped and counted, so a slow driver compile never stops the title's frames. Off, it waits for the compile.",
        kind: Kind::Bool { default: true },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.queued_remaps",
        group: "GPU",
        label: "Page remaps return once queued",
        help: "A queue's CopyPageMappingsX, CopyPageMappingsBatchX and ClearPageMappingsX return once their records are checked and queued, and are applied when the queue reaches them, its later signals and presents waiting for them; a refusal is logged then. Off, the call returns once the pages are remapped.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.untile_on_gpu",
        group: "GPU",
        label: "Untile textures on the GPU",
        help: "A texture filled from title memory is untiled by a compute program reading the title's bytes in place, where one host heap holds them all and it is a 2D colour texture, instead of read and untiled on the title's thread. Volumes and the rest stay on the CPU.",
        kind: Kind::Bool { default: false },
        apply: Apply::Live,
    },
    Def {
        id: "gpu.fill_take_ms",
        group: "GPU",
        label: "Take written texture pages ahead",
        help: "How often a thread of the Core's takes the texture pages the title wrote, ahead of its submits, so a submit only takes what was written since; a page written since the thread's last look waits for its next one. 0 takes them all at each submit.",
        kind: Kind::Int { min: 0, max: 100, default: 0, unit: "ms" },
        apply: Apply::Live,
    },
    Def {
        id: "gpu.spill_user_data",
        group: "GPU",
        label: "Spill compute user data past 16 registers",
        help: "A compute program whose root layout reaches past the stage's 16 user registers gets the dwords from 16 on in a table of the list's allocator, its address in SGPRs 0 and 1, as the console's driver spills them. Off, such a dispatch is dropped and counted.",
        kind: Kind::Bool { default: true },
        apply: Apply::Restart,
    },
    Def {
        id: "gpu.compile_threads",
        group: "GPU",
        label: "Pipeline compile threads",
        help: "How many threads translate and compile pipelines in the background, taking the pipeline a draw waits on first. 0 is the PC's hardware threads less 4 kept for the title and the Core's other threads. Compile threads run below normal priority and start no compile while another runs and less than 3 GiB of memory is free.",
        kind: Kind::Int { min: 0, max: 64, default: 0, unit: "threads" },
        apply: Apply::Live,
    },
    Def {
        id: "gpu.dred",
        group: "GPU",
        label: "Device removal details",
        help: "When the host GPU device is removed (a hang or a fault), also log each unfinished list's last command and the faulting address. Costs a little on every command.",
        kind: Kind::Bool { default: false },
        apply: Apply::Restart,
    },
    Def {
        id: "present.vsync",
        group: "Present",
        label: "Vsync",
        help: "Wait for the display's refresh. Off presents at once (tearing where the display allows it).",
        kind: Kind::Bool { default: true },
        apply: Apply::Live,
    },
    Def {
        id: "present.frame_cap",
        group: "Present",
        label: "Frame cap",
        help: "Highest frame rate; 0 is no cap.",
        kind: Kind::Int { min: 0, max: 360, default: 0, unit: "fps" },
        apply: Apply::Live,
    },
];
