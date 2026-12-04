# XSEmu Core: architecture

Status: design for the rebuild that starts 2026-12-02 (ZOR-770). Phase 1 (telemetry, the F3 overlay, live settings, the embedded harness) is built in this tree, Phase 2 is built (section 11), and Phases 4, 3 and 5 are under way (sections 12, 13 and 14); everything else is the plan. The map of folders is [AGENTS.md](../../AGENTS.md), and this doc says why the folders are cut the way they are.

The XSEmu Core runs Xbox Series X|S titles on Windows PCs. The title's x64 code runs natively, and the Core supplies the console's operating system, memory, graphics, audio, input and storage on top of Windows and Direct3D 12. It's a general translation layer. It never contains code for one title: no addresses, hashes, offsets or byte patterns of a specific game. When a title shows a missing piece, the Core fixes the whole family it belongs to (an ABI, a format class, a memory path).

Priorities, in this order: built-in troubleshooting, performance, memory efficiency, fast texture loading, compatibility. The reference PC has 16 GB of RAM and an 8 GB card. NVIDIA (the user's RTX 3080) comes first, AMD is supported.

## 1. What we learned, and what each lesson decides

The old cores (XCL, the VIctory lineage, Darner) ran titles, and we measured them for a month. Each lesson below became a rule of this design. The reports are in the captain Drive.

| Lesson (source) | Rule here |
|---|---|
| Per-frame copies of title memory cost more CPU than anything else: ~45 MB a frame, ~12 ms of copying on the submitting thread (CORE-V2-UNIFIED-MEMORY, CAPA-118) | No CPU-side copy of title memory exists by default. GPU mirrors are filled by the GPU's copy engine from the title's own pages (section 5.4). |
| Write tracking with guard pages, a global lock and kernel asks per flush cost 30 ms of lock waits and ~216 kernel asks a frame (CAPA-118, ZOR-750) | Tracking is per page, by reader: a page only counts as dirty for the mirrors that read it, and it's sampled once per title submission, never per draw or per flush (section 5.5). |
| The 4.8 GB of "windows" and 0.9 GB of CPU sides of buffers were host copies the console doesn't have (CORE-V2-MEMORY-DEEP-DIVE) | Title memory has exactly one copy in RAM. The census flags any owner that shadows title bytes in RAM. |
| Reading title memory in place from the GPU only pays when the bytes are contiguous and in VRAM. Direct was 50.6 ms against 48.3 ms copied (#163, CAPA-119) | GPU-hot data lives in VRAM mirrors. In-place reads are a measured per-class policy, off by default. |
| Command lists recorded on the title's threads with a separate sender thread are what keeps the submitting thread short (handoffs/zor-750 submit profile) | Title threads record host lists directly. One sender thread per queue does the late work and submits. |
| A memory census was added late and still left 4.8 GB unnamed (CAPA-113, ZOR-753) | Every allocation has an owner from day one, and the census reconciles the owners against the process's own counters every second. |
| Shader stutter came from frames waiting on compiles by policy, from loads throttled behind compiles, and from building pipelines no frame drew (CORE-V2-SHADER-ARCH) | Async pipelines, a never-wait-while-presenting rule, a durable sharded pipeline library and a draw record (section 7). |
| Completion signals must not run ahead of the host GPU; frame pacing ended on a wall-clock tick instead of the host present (CAPA-121) | Title-visible fences only move after the host fence. Frame events come from host present statistics (section 6.5). |
| Placed buffers sized by "room left" instead of by use put 46x slower memory under the hottest passes (CORE-V2-UNIFIED-MEMORY section 4) | Placement is decided by measured reads per frame, never by how much VRAM is free. |
| 200 MB of VRAM went to 16-byte hash arrays that each took a 64 KiB allocation (CORE-V2-MEMORY-DEEP-DIVE) | Small GPU allocations are suballocated from owner-tagged pools. Nothing small gets its own heap. |

## 2. Process model: the Core inside the launcher's window

The user's rule: the Core runs inside the XSEmu launcher's window, and F3 toggles the troubleshooting overlay over it.

**Recommendation: a separate Core process that renders into a child window of a launcher widget.** That's the shape the launcher already speaks (`--host-hwnd`, `--control-pipe`, [launcher-protocol.md](../launcher-protocol.md)), so the launcher side mostly exists.

```mermaid
flowchart LR
  subgraph L[launcher process, Qt]
    IG[InGameView<br/>host widget, native HWND]
    EC[EmulatorController<br/>QLocalServer]
  end
  subgraph C[xsemu-core.exe]
    WT[window thread<br/>child HWND, input]
    RT[present thread<br/>swap chain, overlay pass]
    TS[telemetry sampler]
    ST[settings store]
  end
  IG -- parent of --> WT
  EC <-- JSON lines, named pipe --> ST
  TS -- stats once a second --> EC
  RT -- DXGI flip model --> DWM[(DWM)]
```

The two options, weighed:

| | Separate process, child HWND (chosen) | Core as a library in the launcher |
|---|---|---|
| Crash isolation | A title or driver crash ends the Core only. The launcher shows the exit screen and offers relaunch. | Any crash in title code (native x64), the driver or the Core takes the launcher with it. |
| Address space | The Core reserves the console's virtual layout (low 32-bit graphics range, the title's fixed bases) before any other DLL loads. | Qt, its plugins and the GPU driver already sit in the address space, so the console layout can't be guaranteed. This alone rules the library out. |
| Memory accounting | The process is the title's budget. The census can reconcile against the process's own commit. | Qt's few hundred MB mix into the title's numbers. |
| Input focus | Cross-process parent and child share an input queue (Windows attaches them). A Core window thread that blocks would hang the launcher's UI. Rule: the Core's window thread only pumps messages and never takes a lock shared with render or title threads. | No issue. |
| Latency and present | Flip-model swap chain on the child HWND. In a window, DWM composes it like any windowed game: about one refresh more latency than independent flip. In fullscreen the launcher makes its top-level window borderless on the monitor and the child covers it. Independent flip is then possible, but we measure it with PresentMon in Phase 1 instead of assuming it. | Same composition rules, since the HWND is a child either way. No gain. |
| Shutdown | The launcher's job object kills the tree if the Core doesn't exit 5 s after `stop`. | A hung title hangs the launcher. |

Child-window presentation rules we follow:
- Swap chain: `FLIP_DISCARD`, 3 buffers, frame-latency waitable object, `ALLOW_TEARING` when the adapter supports it (VRR in fullscreen). Created with `CreateSwapChainForHwnd` on the child HWND from the present thread. The window thread owns the HWND, and the present thread owns the swap chain.
- Resizes come from the window thread as a size message. The present thread calls `ResizeBuffers` at the start of the next frame. The window thread never waits for it.
- The child is `WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN`, letterboxed to the title's aspect, and follows the host's client rect, as protocol v1 says.
- If the host HWND goes away, the Core ends the title with reason `stopped`.
- The Core's window is the only one a person sees: under the launcher it is the host's child, never top-level, and a direct `run` without `--host-hwnd` gets one top-level window. A title's own top-level windows (`CreateWindowEx`) are real windows on the title's thread, so their messages pump, but they are never shown, sized to the console's output and never activated; the title presents through `PresentX` into the Core's swap chain, not into its window (kernel `windowing.rs`).

A cross-process DirectComposition surface would avoid the shared input queue, but it adds a composition path the launcher doesn't have and changes nothing in presentation. Not now.

### 2.1 Where the F3 overlay is drawn

The Core draws it into its own swap chain, as the last pass before `Present`, on the present thread.

Launcher-side panels can't do this job well. Qt can't paint over a foreign child HWND unless it uses a second native window stacked above it. That window would be composed separately by DWM, it would lag the frame it describes, and it could keep the game out of independent flip. The overlay also has to show the exact frame it measures. The launcher keeps its own panels (boot screen, paused card, exit screen) for when no frame is being drawn.

Cost while hidden: the overlay builds no UI, tessellates nothing, uploads nothing and records no commands. It's one branch on an atomic per frame. Telemetry keeps sampling, because the launcher's `stats` line and the overlay's history need it. Its budget is under 0.1 ms of one core per frame, plus a 4 Hz sampler thread, and it reports its own cost under the `telemetry` owner so the claim is checked live. Shown, the overlay is one draw list in one pass with one pipeline state. It measures itself (CPU build time, GPU time of its pass) in its own panel.

F3 handling keeps the launcher as the one owner of shortcuts, as in protocol v1. When the Core's child window has focus, it sends `{"ev":"key","key":"F3"}` and doesn't pass F3 to the title. The launcher answers with `{"cmd":"overlay"}`. When the launcher has focus, it sends `overlay` directly. A pipe round trip is well under a millisecond. With the overlay visible, the mouse goes to the overlay while the pointer is over a panel and to the title elsewhere. The keyboard goes to the overlay only while one of its fields is being edited.

### 2.2 How live settings flow

One schema, owned by the Core (`core/crates/settings`). Each setting has an id (`gpu.raytracing`), a type (bool, integer, float, choice), a range, a default, a label, a group, and an apply class:
- `live`: takes effect from the next frame. The hot path reads it from a lock-free atomic, so a read costs a relaxed load.
- `restart`: the title reads it at boot (for example ray tracing, because a title picks its renderer when it queries capabilities). The overlay shows it with "applies on relaunch", and the launcher can relaunch.

```mermaid
sequenceDiagram
  participant O as overlay (in Core)
  participant S as settings store (in Core)
  participant L as launcher
  L->>S: start: --settings <file.toml> (the game's profile)
  S-->>L: {"ev":"settings","schema":[...],"values":{...}}
  O->>S: user drags a slider
  S-->>O: value visible next frame
  S-->>L: {"ev":"setting","id":"...","value":...,"source":"overlay"}
  L->>L: saves it in the game's profile
  L->>S: {"cmd":"set","id":"...","value":...}
  S-->>L: {"ev":"setting","id":"...","value":...,"source":"launcher"}
```

The launcher owns persistence, because it already owns per-game profiles. The Core never writes the user's settings files. Invalid values are clamped by the store, and the echo carries the value actually applied. Protocol v2 adds `settings`, `setting` and `set`, and both sides keep ignoring messages they don't know, so v1 launchers still work.

## 3. Module map

`core/` is its own Cargo workspace. One crate per module, one folder per crate, and one owner each: the module that owns a piece of state is the only one that mutates it. Others ask through its API.

| Module | Folder | Owns | Talks to |
|---|---|---|---|
| core (binary) | `core/crates/core` | Process start, ordering, the `xsemu-core.exe` command line. Reserves the console address space before anything else loads. | everything |
| shell | `core/crates/shell` | The child window, its input queue, the launcher protocol (control pipe), the crash handler | settings, telemetry, input |
| loader | `core/crates/loader` | The title package layout, PE image mapping at the title's base, relocations, TLS, import binding through the kernel's `Resolver`, the census of unresolved imports | memory |
| kernel | `core/crates/kernel` | The console OS surface: threads (title cores onto host CPU sets), synchronisation, time, XMem front end, system services, the export tables and where each import is answered (the Core, a DLL the title ships, the host, a named trap) | loader, memory, storage, telemetry |
| memory | `core/crates/memory` | The console address space, physical pages and bands, page protections and their coherency class, page pools, per-page reader tracking, the VRAM budget, the RAM/VRAM census | telemetry |
| gpu | `core/crates/gpu` | D3D12.X to D3D12: device, resources, descriptors, command list translation, queues, fences, presentation and pacing. Presentation and pacing in `core/crates/gpu/src/present/`, ray tracing in `core/crates/gpu/src/rt/`, texture and tiling formats in `core/crates/gpu/src/formats/`, GPU packet decoding in `core/crates/gpu/src/packets/`. | memory, shader, telemetry |
| shader | `core/crates/shader` | Console shader binaries to DXIL, pipeline states, the async compile pool, the durable caches (L0-L3). Ray-tracing shader stages in `core/crates/shader/src/rt/`. | gpu, telemetry |
| audio | `core/crates/audio` | XAudio2 and the console's audio processors, XMA/Opus decode, the host voice graph | kernel |
| input | `core/crates/input` | GameInput and controller APIs, keyboard/mouse to pad mapping, pause gating | shell |
| storage | `core/crates/storage` | The package file system, saves (per title, outside the package), the console's streaming/decompression API, BCPack and zlib workers, optional DirectStorage | kernel, memory |
| telemetry | `core/crates/telemetry` | Owners and the memory ledger, the thread registry, frame timeline, GPU timestamps, CPU/GPU/memory samplers, the bottleneck verdict | nothing (everything reports into it) |
| overlay | `core/crates/overlay` | The F3 overlay: panels, the frame-time graph, live settings widgets, and its own small D3D12 renderer | telemetry, settings |
| settings | `core/crates/settings` | The schema, the live store, the launcher's settings messages | nothing |
| harness | `core/crates/harness` | A synthetic workload (GPU, CPU threads, memory owners) that stands in for a title until titles run | telemetry, settings, overlay |

Dependency direction is one way: `telemetry` and `settings` at the bottom, then `memory`, then `loader`, then `kernel`/`gpu`/`shader`/`audio`/`input`/`storage`, then `shell`, `overlay`, and `core` on top. The loader asks for bindings through its `Resolver` trait, and the kernel implements it. Windows-only code sits behind `cfg(windows)` inside each crate, so the logic (verdicts, ledgers, ring buffers, schema, decoders) builds and tests on Linux CI.

### 3.1 Title cores on host cores

A Series X|S title sees 7 cores. The 8th belongs to the system. SMT is off by default and set per title in its game config: off gives 7 logical processors, on gives 14. The OS only runs on the last two title cores, so cores 1-5 are the title's alone. Titles pin threads with plain affinity masks (a bit per core) and set plain Win32 priorities. They name threads with the ordinary thread-description call.

The kernel module mirrors that on a PC with 8-16 cores:
- it reports 7 or 14 logical processors, following the title's SMT setting;
- it maps the title's core bits onto a host CPU set chosen at start: one physical host core per title core where the PC has them, with the title's SMT pairs on the same host core;
- Core threads (submit, completion, present, compile pool, audio, I/O) run on the host cores the title doesn't get, or share with the title's cores 6-7, the ones the console's OS shares too. They never share the cores the title treats as its own;
- priorities pass through, and the console's "time-sensitive thread" flag is a per-thread flag that the overlay shows.

Stack: Rust 2024, D3D12 and DXGI through `windows` (windows-rs), the D3D12 Agility SDK's runtime shipped next to the exe once we need its features. No C++ in the Core. The overlay UI is `egui` (MIT/Apache-2.0), which gives us tessellated triangles and nothing else. Its D3D12 renderer is our own, about 400 lines, so the overlay has no second graphics API and no dependency on a GPU crate we don't control. I found no reason to leave Rust + windows-rs.

## 4. Telemetry contract

Every subsystem reports into `core/crates/telemetry`. The contract has four parts, and a module isn't done until it reports through all that apply.

### 4.1 Memory: every byte has an owner

`Owner` is one closed enum, so adding an owner is a code change reviewed with the module that needs it. Each owner has a domain, RAM or VRAM. Phase 1 has:

| Owner | Domain | What |
|---|---|---|
| `title.heap` | RAM | The title's own allocations (XMemAlloc, heaps, stacks it asked for) |
| `title.graphics` | RAM | The title's graphics memory: the console pool as host pages |
| `gpu.textures` | VRAM | Host textures (detiled) |
| `gpu.targets` | VRAM | Render targets, depth, UAV textures |
| `gpu.buffers` | VRAM | VRAM mirrors of hot title buffers |
| `gpu.staging` | RAM | Upload and readback rings: root constants, texture fills |
| `gpu.descriptors` | RAM and VRAM | The host's descriptor heaps and the bindless tables (the title's own descriptor heaps are `title.graphics`) |
| `gpu.raytracing` | VRAM | Acceleration structures and scratch (zero while RT is off) |
| `gpu.objects` | RAM | The Core's own state behind the title's D3D12 objects: pipelines and their programs and code, lists, views, fences; never the title's memory, so never counted against its budget |
| `shader.cache` | RAM | Translations and pipeline library mappings |
| `audio` | RAM | Voices, decoded buffers |
| `storage` | RAM | Read and decompression buffers |
| `overlay` | RAM and VRAM | The overlay's own memory |
| `telemetry` | RAM | Rings, histories |
| `core.heap` | RAM | Anything else on the Rust heap |
| `harness` | RAM and VRAM | The synthetic workload's memory |
| `host.heaps` | RAM | Measured, never charged: the process heaps outside the Core's ranges, less the Core's own blocks in them (the title's Win32 heap and C runtime, the host DLLs') |
| `host.driver` | RAM | Measured, never charged: private memory outside the Core's ranges and those heaps, which the GPU driver and the D3D12 runtime allocate on their own, and the host DLLs' writable data |

Title memory is split further by the console's own tags. Every console allocation carries an allocator id (the title's own range, the platform's range with graphics, audio, networking and others, and a middleware range) and an object type. The memory module keeps a sub-ledger of `title.heap` and `title.graphics` by allocator id and type, so the overlay can open "title.graphics" into "graphics: render targets, textures, command buffers".

Two derived rows close the books: `driver and other` (process private bytes minus the ledger's RAM owners) and `unattributed VRAM` (DXGI's local usage minus the ledger's VRAM owners). If either is over 5% of its total, the overlay shows it in red, because an unnamed GB is a bug in the census.

How charges are made:
- Explicit allocations (virtual memory, D3D12 heaps and resources, staging rings) call `ledger.charge(owner, bytes)` and keep the returned `Charge`, which gives the bytes back on drop. A charge can't be forgotten or freed twice.
- The Rust heap goes through `TaggedAlloc`, the global allocator. It charges the owner of the current thread's scope (`owner_scope(Owner::ShaderCache)`), and keeps the owner in a 16-byte header so a free always credits the owner that allocated it, on whatever thread it happens. Default owner `core.heap`. Counters are per-owner relaxed atomics. There is no lock.
- Every second the sampler reads the process's private bytes and working set (and DXGI's local and non-local usage) and fills the derived rows.
- The Core's address ranges (xmem's reservations, regions, and the D3D12 buffers it maps and charges) are held as `telemetry::ranges::Span`s. Every 2 s the sampler walks the address space with `VirtualQuery`, counts the private memory in allocations no span meets, and takes the process heaps' committed bytes (`HeapSummary`) among it. That is `host.heaps` and `host.driver`, so the unnamed row is left with the Core's own slack. On one title (December 2026), 836 MB went unnamed: 436 MB of write-combined chunks the driver made as the title created D3D12 objects, 138 MB committed in a 1 GiB reservation made during D3D12 device creation, about 120 MB of other host chunks, and the process heap.

### 4.2 Threads have names and roles

Every host thread the Core starts goes through `telemetry::thread::spawn(name, role, f)`. That sets the OS thread description (so PIX, debuggers and the overlay see the same name), registers its handle, and gives it a `Role`: `title`, `gpu.record`, `gpu.submit`, `gpu.complete`, `present`, `shader.compile`, `audio`, `io`, `window`, `telemetry`, `harness`. Title threads are registered by the kernel when the title creates them, named `title/<n>` plus the title's own name if it sets one. The sampler reads each registered thread's CPU time at 4 Hz, and the overlay lists the busiest threads with their share of one core.

### 4.3 Frames and GPU time

- Frame boundaries come from presents: `frames.present(now)` records the interval into a 512-entry ring.
- Each queue's work is bracketed by GPU timestamp queries, one pair per host `ExecuteCommandLists` batch, written into a query heap and resolved into a readback ring that's read two frames later. No CPU wait. GPU busy time per frame is the union of the spans per queue, which gives GPU load without vendor counters.
- Named CPU spans (`span!("gpu.submit")`) write two timestamps into a per-thread ring. The coarse ones are always on. Fine-grained spans are diagnostics, behind a switch that's off by default.
- Titles' own PIX events are a free source of names. On the console, CPU PIX events are inlined into the title and write into a per-thread block found through a thread-environment slot, falling back to a runtime call when the block is full. The kernel gives every title thread an empty block, so every event takes the fallback, and the fallback forwards the title's ranges into the span rings (diagnostics switch, off by default). GPU markers in title lists become host PIX markers.

### 4.4 The bottleneck verdict

One pure function over the last second of samples, with fixed thresholds, so it's unit-tested and the same in every build. In priority order:

1. VRAM over budget (DXGI local usage over the budget): the driver is paging, and nothing else matters until that's fixed.
2. RAM pressure (available physical memory under 5% of total, or commit near the limit).
3. GPU-bound: GPU busy over 90% of the frame interval.
4. CPU-bound on one thread: a thread over 90% of one core. It names the thread and its role. A title thread and a Core thread are different problems, and the verdict says which.
5. CPU-bound overall: all cores' mean load over 90%.
6. Shader compiles: frames waiting on pipelines (counts from the shader module).
7. Present-limited: the frame interval matches the refresh interval and nothing above holds. That means vsync, a frame cap, or a title that paces itself.
8. Otherwise "balanced", with the largest of CPU or GPU named.

The verdict carries its evidence (the numbers it decided on), and the overlay prints both.

## 5. Memory model (16 GB RAM, 8 GB VRAM)

### 5.1 The budget

On a 16 GB PC, Windows, the launcher and a browser leave roughly 10-11 GB for the Core. The card has 8 GB, of which DXGI's budget is what we may use. The default console profile is Series S: 8 GB of title memory.

| RAM, the Core's process | Budget |
|---|---|
| Title memory as the title commits it (heaps and graphics pool), one copy | up to the console's title budget (Series S ~8 GB), mostly not resident until touched |
| Core overhead: shader translations, pipeline library (file-backed mappings), tables, thread stacks | 1.0 GB |
| Staging rings (upload, readback) | 256 MB |
| Driver (user-mode driver, command memory) | measured, ~0.7 GB on the 3080 |
| Audio, storage buffers | 256 MB |

| VRAM | Budget |
|---|---|
| Headroom kept free under DXGI's budget | 10% |
| Render targets, depth, UAV textures | what the title creates |
| Textures | everything else, managed LRU against the budget |
| Hot buffer mirrors | measured share, capped |
| Descriptor heaps, pipelines, overlay | ~150 MB |

Two numbers that look like RAM and aren't: Windows charges commit for every VRAM allocation (the 8.4 GB "card mirror" in the old census), and section pages mapped at two addresses count twice in the working set. The census shows both separately so nobody chases them.

### 5.2 The console's contract, and how the PC carries it

On the console there's one physical pool, one CPU+GPU address space, and the title allocates graphics memory itself and places resources at addresses of its choosing. Coherency is a property of the page protection (write-combined, coherent, cached non-coherent, GPU-uncached), not of the API that uses it. The PC has two pools and a driver that owns VRAM placement. The Core's mapping:

- Title memory is host virtual memory at the console addresses. That's the only RAM copy. The memory module records each range's coherency class from its protection.
- GPU-only resources (render targets, depth, UAV textures) exist only in VRAM. The title's pages under them are committed (the title did that) but never touched, so they cost commit and no RAM.
- Textures are detiled into host textures in VRAM when the title's bytes for them are written. The title's pages stay the title's.
- Buffers the GPU reads are classified by use (5.4).
- Command buffers and fence writeback memory (GPU-uncached) are read by the Core's sender thread, never by the GPU.

### 5.3 Pages and classes

The memory module tracks title memory in 64 KiB units (the console's small page). Each unit has its coherency class from the title's protection, and a reader set: which GPU mirrors were made from it. The per-unit state is 8 bytes, so 8 GB of title memory costs 1 MB of tracking.

### 5.4 Buffers the GPU reads

| Use, measured per buffer by the GPU module | Where the GPU reads it | How it gets there |
|---|---|---|
| Read more than once a frame (constants, hot vertex data) | VRAM mirror | Only the written 64 KiB units are copied, by a copy queue, from the title's pages opened as a heap (`OpenExistingHeapFromAddress`) |
| Written by the CPU and read once (streamed vertices, dynamic data) | A staging ring slice | One CPU write-combined copy of the written range at submit, the copy the title would otherwise make the GPU fetch over PCIe anyway |
| Read rarely, large, contiguous | In place, measured per class, off by default | No copy |

The CPU never copies a whole buffer per frame. Where a copy is needed, the GPU's copy engine makes it, and the submitting thread only describes ranges. That's the lesson of CAPA-118 made structural. Opening title pages as a heap pins them, so the module opens only the ranges that have hot readers, in 2 MiB chunks, and closes them when they cool down.

### 5.5 Write tracking

The title's own sync points are the only moments the Core looks for writes: each queue submission, fence signal and explicit flush. At those points the sender thread asks the memory module, once for each range that has GPU readers, which pages were written since the last time, intersects the dirty units with their reader sets, and schedules updates only for mirrors that read a dirty unit. No global lock (per-range state, one writer: the sender thread), and nothing per draw.

The OS's write watch (`GetWriteWatch`) can't answer that for title memory: it only records writes to private memory reserved with `MEM_WRITE_WATCH`, and title memory is views of pagefile sections (xmem maps them so the GPU can open the same pages as heaps). The Core's own reservations, descriptor heaps among them, still use it, and so do the title's plain allocations, which xmem reserves with it so pages a GPU heap pins (whose protection the host won't change) are still tracked. Title memory is tracked by page protection instead: the memory module write-protects the pages a reader is armed on, and the first write to each takes one exception that marks it written and opens it again, so a page costs one fault per sync interval at most. The memory module owns that tracking and the kernel's exception handler; the GPU module only asks it which pages were written.

Write-combined pages that the title declared GPU-read-only after upload (the streaming pattern) are hashed once when their mirror is made and re-checked only when the write watch says so.

### 5.6 VRAM residency

The memory module owns the VRAM budget. It reads `QueryVideoMemoryInfo` at 4 Hz and on the budget-change notification. Above 90% of the budget it evicts textures least recently used, oldest first, and never anything used in the last two frames. Small GPU allocations come from owner-tagged pools in 64 MiB blocks with best-fit placement. Free space inside blocks is a census row, and block compaction is a later lever (the old core lost 1.4 GB there).

## 6. GPU path: D3D12.X to D3D12

### 6.1 Objects

The title gets console interface objects (device, command lists, queues, heaps, fences) with the console's own vtable layouts at GDK 261000 (CAPA-94). Each one wraps the host D3D12 object, or several. The console-only methods (placed-at-address resources, page pool mapping, console barriers, the extra indirect-argument types) are translated in the gpu module. Nothing is forwarded to the PC's D3D12 by slot arithmetic.

### 6.2 Threads

```mermaid
flowchart LR
  T1[title thread A<br/>records list 1] --> Q
  T2[title thread B<br/>records list 2] --> Q
  Q[[per-queue submit queue]] --> S[gpu.submit thread<br/>one per queue]
  S --> H[(host queue)]
  H --> C[gpu.complete thread<br/>host fence events]
  C --> F[title-visible fences and events]
  P[present thread] --> SW[(swap chain)]
  S -.present request.-> P
```

- Title threads record host command lists directly, translating state as they go. One host allocator per title list, pooled per thread.
- `ExecuteCommandLists` on a title queue pushes the batch to that queue's submit thread and returns. The submit thread does what needs the whole batch: write-tracking sample, mirror updates on the copy queue, descriptor translations whose source pages changed, fence waits between queues, then the host `ExecuteCommandLists`.
- One completion thread waits on every host fence with one event per queue and moves the title's fences and events. No polling.
- The present thread waits on the swap chain's waitable object, runs the overlay pass, presents, and records present statistics.

Queues: a title gets one graphics queue, compute queues on the console's compute pipes (more through the console's queue-creation call, with a 7-level priority), and a DMA engine that it drives through its own DMA command list type, since the console has no standard copy lists. They map to a host direct queue, host compute queues (priority folded to the host's normal/high) and a host copy queue. The Core has its own copy queue for mirrors, so title copies never wait behind ours.

Three console rules shape the submit thread:
- Console queues aren't thread-safe. Titles serialise their own submissions, so the Core adds no lock of its own on the title's path.
- A title may submit a list that's still open. The queue holds later work until the list closes, and a kickoff call pushes the part recorded so far. Submission is therefore a stream of segments, not one closed list per host submit. The submit thread closes a host list at each kickoff or close and keeps the order.
- Titles signal with the console's flushing signal and fence before they free. Resource lifetime is the title's, and the Core only defers the host release until the host fence passes.

Bundles closed by the title live in title memory, and "build-your-own" bundles are raw GPU packet buffers the title writes itself. The gpu module decodes those packets (`core/crates/gpu/src/packets/`, Phase 5) instead of treating them as opaque.

### 6.3 Descriptors

Console descriptors are bytes in title memory that the GPU reads at execution: RDNA2 buffer, image and sampler descriptors (V#, T#, S#; `gpu/src/formats/descriptors.rs`), which titles write, copy and patch themselves. The device's view methods write the same bytes the console's driver would. The Core translates them into host descriptors in one shader-visible heap (1,000,000 entries on NVIDIA's tier 3) plus a sampler heap. Translations are cached by their source bytes, and the cache is invalidated by the same per-unit reader tracking as buffers, with the translation cache registered as a reader. The heap never runs out mid-frame. It's sized for the worst frame seen, and the Core grows it at a frame boundary instead of skipping draws.

The host side (`gpu/src/xs/bindless.rs`, `heaps.rs`): the device owns one shader-visible CBV/SRV/UAV heap of 1,000,000 descriptors. Shader-visible console heaps are reserved below 4 GiB, because the console hands a shader a descriptor table's address in one 32-bit user SGPR. Each shader-visible console CBV/SRV/UAV heap gets a range of the resource remap (4M entries, one per console slot) when created, and each console sampler heap a range of the sampler remap, so a descriptor-table address resolves to `base + (address - heap start) / stride` in its remap (unresolved when no heap holds it or it falls between descriptors). A console heap can be bigger than the host heap: titles make them past a million slots. Title GPU addresses reach memory through a two-level directory: a top level per 4 GiB, then blocks of one entry per 64 KiB page naming the raw views (read, and write where the host memory allows) that cover the page. Buffers with memory of their own (CPU-visible upload buffers, GPU-only buffers) map their pages while they live; title memory opened as a heap gets one raw buffer over the whole chunk, so every buffer placed in it is reachable without views of its own. The directory and the remap are upload buffers written in place, changing only when the memory behind an entry appears or goes.

A mirrored slot that holds a view takes a pair of host descriptors from a pool in the heap's lower half (`translate.rs`, `mirror.rs`): the read view, and its write twin `uav_offset` above, half the heap. Its resource remap entry names the read view; a slot that holds no view gives its pair back and its entry names one shared null pair, so every entry a shader reads is valid. A full pool fails by name through `gpu.log_failures`, counted, and the slot reads as null until a pair is free: it's tried again at every sync, and later in the same sync once another slot gives a pair back. They're made from the slot's bytes alone, because retail titles write descriptors inline: a T# becomes a typed texture SRV, a V# with a typed-buffer format a typed `Buffer` SRV, any other V# (constant buffers included) a raw view over its range, and the write twin is the same view as a UAV, or null where the host resource can't take unordered access or the host lacks typed UAVs of the format. That null is the exception: the Core makes every GPU-only resource with unordered access wherever the host allows it, which leaves out depth targets, MSAA and formats with no typed-UAV member (CPU-visible buffers can't take it on the host's upload and readback heaps). Depth resources are made in their typeless family so shaders can read them as the console's do, and a depth view the title leaves undescribed is given the resource's own format. A view casts only within a typeless resource's family, so the Core never asks the host for a view it would reject. A slot naming memory no live resource holds mirrors as null views. Samplers are made once per distinct S# in a 2,048-entry host sampler heap, and the remap entry of each console sampler slot names its host sampler. The mirror follows the heap's memory, however the title wrote it (the view methods, descriptor copies, or its own stores): a shader-visible heap is reserved with the OS's write watch, and at each sync the device takes the pages written since the last submit and compares them slot by slot with the bytes the mirror was last made from, a copy of the heap it keeps, re-mirroring the slots that changed and those written for the first time. A slot's host views also depend on the resource at the address its descriptor names: each mirrored slot is indexed by that address, and a resource made or released over it marks the slot stale, so the next sync re-mirrors it whatever its bytes. The sync runs before each `ExecuteCommandLists` and before an open list's `KickoffX` or closing `Close` sends more of it. The device runs one sync at a time, from taking the stale slots to the last heap, so a submit on another queue waits until the mirror is current; each heap's sync also holds that heap's lock, so it can't be released mid-sync. Descriptors the GPU itself writes into a heap aren't seen. Typed UAV loads differ by host: each device asks the host once, format by format, which formats it takes typed UAVs of and which of those load through a typed UAV, and hands that set (`binding::UavFormats`) to the binder and the shader translator. A typed load of a format the host can't load is lowered to a raw load unpacked in the shader, or refused by name; it never runs as is.

The binder (`gpu/src/xs/binder.rs`) turns a list's root arguments into what a translated program binds. Lists record them as the title sets them (`arguments.rs`): per bind point, compute and graphics, a table's GPU handle, a root descriptor's address or root constants per parameter, and the heaps `SetDescriptorHeaps` named. A different root signature drops a bind point's arguments; the same one, or none, keeps them. For a program, `b0` gets the user SGPRs its root layout names, as the console's driver loads them: constants as set, a root descriptor's address as two dwords, a table's or a dynamically indexed heap's address as one (those heaps are below 4 GiB), each at the SGPR the stage takes user-data dword `i` in. A layout reaching past the stage's user registers (16 for compute) is refused by name, because the console spills those dwords into a table in memory, which the Core doesn't make yet. `b1` gets each table's index, resolved in the CBV/SRV/UAV heap or else the sampler remap, since the two kinds of heaps never share an address, and each resource or sampler heap root parameter's index as a table at the start of the heap `SetDescriptorHeaps` named for its kind. A program reaches images only through those indices (`Translated::heap_slots`), so a dispatch whose image slot resolves to nothing (no heap set, or a table outside every shader-visible heap) fails by name and is dropped.

### 6.4 Resources and formats

Placed-at-address resources are recorded by address range in the memory module. Textures are detiled by compute shaders on the GPU, with layouts from the tiling tables in `gpu/src/formats/`. BCPack and other console compression formats are decoded in `storage` workers or on the GPU, never on a title thread.

### 6.5 Presentation and pacing

On the console there's no swap chain. The title creates its own displayable resources, sets a frame interval (a length in microseconds snapped to whole vblanks, 120/60/40/30/20/15 Hz, and a period of 1-4 intervals), schedules where in the interval its CPU is released, waits on that frame event, and presents up to two planes with the token the wait gave it. It may run period minus one frames ahead. A late frame holds back the next origin, so latency stays bounded. Frame statistics give vsync, flip and GPU times per token.

The Core:
- runs one frame clock per output with its own vblank timeline, driven by the host present: the swap chain's waitable object and present statistics, not a wall-clock tick (CAPA-121), so the title can't run ahead of the host;
- releases the title's frame event at the scheduled offset and holds at most period minus one frames, as the console does;
- composes the title's planes (two at most) into the host back buffer on the present thread, then the overlay pass, then presents with sync interval 0 and the waitable object, so pacing happens once, at the frame event, and never twice;
- fills frame statistics from real host fences (GPU process time) and the host present (vsync and flip times), monotonic per token;
- re-arms the interval after suspend and resume, as titles expect;
- treats a present as a scene boundary for the shader record (section 7).

The 120 Hz and VRR flag (titles between 60 and 120 fps on a VRR display) map to tearing-allowed presents in fullscreen, where the launcher's window covers the monitor.

## 7. Shader pipeline

Titles ship console GPU binaries. The Core decodes them, builds an intermediate form, and emits DXIL that D3D12 accepts.

```mermaid
flowchart TD
  A[title creates shader or pipeline] --> B[L0: container, content hash]
  B --> C{drawn before?<br/>L3 record}
  C -- no --> D[keep the key, build on first use]
  C -- yes --> E{L2 pipeline library hit?}
  E -- hit --> F[load inline, 1-50 ms, no queue]
  E -- miss --> G[compile pool: predicted cost + memory permit]
  G --> H[L1 translation if missing: decode, IR, DXIL]
  H --> I[driver compile]
  I --> J[store in this writer's library shard]
```

- Console shader containers come in three kinds: native GPU code only (the docs' preferred mode, and the common one), native code plus DXIL, or DXIL only. When DXIL is present, the Core uses it after rewriting console-only intrinsics, which skips the native decoder entirely. Native-only shaders go through `decode → IR → passes → DXIL emitter`. Both live in `core/crates/shader`, with no DXC at runtime. DXC is used in tests only, as a validator of emitted DXIL.
- Titles may also ship serialized pipeline blobs and derived pipelines (variants of a base pipeline). Both resolve to the same cache keys as pipelines created from scratch, so a derived pipeline costs a library lookup, not a compile.
- Pipelines are built asynchronously by a pool sized to the PC's cores minus the title's threads. Each compile is admitted by its predicted cost (a record of what it cost before) and by a memory permit.
- The never-wait rule: while the title is presenting (a present in the last 250 ms), a draw whose pipeline isn't ready is skipped and counted, and no thread waits. While it isn't presenting (a load screen), waits are allowed. Library loads never queue behind compiles.
- Caches: L0 containers by content hash, L1 translations keyed by container hash and translator version, L2 `ID3D12PipelineLibrary` shards per writer and generation, mapped (not read), saved on their own thread and keyed by adapter and driver, L3 the record of what was drawn, in what order and at what cost. Layers are invalidated independently, and never wholesale. A driver update re-pays the driver compile only.
- The warm start must prove itself: a run with a warm cache logs its compile count, and the target is zero during gameplay.

## 8. Ray tracing toggle

Setting `gpu.raytracing`, default off, apply class `restart`. Series X|S hardware always has ray tracing, and the GDK doesn't require titles to handle its absence. So "off" can't rely only on the capability query. With it off:
- the capability query reports no ray-tracing tier, so a title that checks (cross-generation titles often do) takes its raster path;
- acceleration-structure builds, copies and ray dispatches are accepted and dropped. They're counted, so the overlay shows how much the title asked for, and their scratch memory is never allocated;
- inline ray tracing on the console isn't a DXR ray query. Titles compile the GDK's traversal code into their shaders, and it walks the console's native BVH layout in memory. With RT off, the Core writes an empty but valid BVH root at each build's destination, so that traversal code ends at once with no hit and the shader runs unchanged;
- no RT pipeline states are built, and `gpu.raytracing` memory stays at zero in the census.

With it on, the work goes to `core/crates/gpu/src/rt/` (structure building, the console's BVH layout) and `core/crates/shader/src/rt/` (ray-tracing stages). The other heavy optional features follow the same pattern: a `restart` or `live` setting, off by default, one folder.

## 9. Build order

Each phase ends with `cargo check` for `x86_64-pc-windows-msvc`, clippy with warnings denied, and its unit tests passing. Features are built whole, toggles go in at the end, then one test: reference against on against off.

| Phase | What | Done when |
|---|---|---|
| 1 | Workspace, telemetry, settings, the F3 overlay, the harness embedded in the launcher | The harness runs inside the launcher's in-game view, F3 shows the overlay, a setting changed in it changes the workload the same frame, and the census closes within 5% |
| 2 | Shell and process: protocol v2, address-space reservation at start, crash handler, loader (package, PE mapping, imports) | A title image maps, and every import is bound or listed by the census |
| 3 | Kernel: threads with names and roles, sync, time, XMem, files | A title runs its CPU side up to creating its D3D12 device |
| 4 | Memory: classes, reader tracking, VRAM budget, pools | Unit tests of the tracking against synthetic write patterns; the census owns every title byte |
| 5 | GPU without shaders: device, resources, lists, queues, fences, present, pacing | A title's clears and copies reach the screen at the title's pace |
| 6 | Shaders and pipelines: translator, async pool, caches | First frames drawn; the warm start shows zero compiles in gameplay |
| 7 | Formats, textures, storage, audio, input | Menus are interactive with sound |
| 8 | Milestone 1 (below) | |

Ray tracing comes after milestone 1, behind its toggle.

### 9.1 What compatibility means for milestone 1

Compatibility is measured, not claimed. Milestone 1 is reached when:
- the GDK surface the reference titles import is listed by the loader's census, and every function in it is either implemented or stubbed on purpose with a counted, named stub (no silent zeros);
- the reference titles (Series S profile, offline, no licence faked) boot to an interactive menu and into gameplay, with no title-specific code in the tree;
- the overlay attributes at least 95% of RAM and VRAM to named owners during that run;
- a warm run compiles no pipelines during gameplay;
- the Core fits the reference PC: under 10.5 GB of process working set and under DXGI's VRAM budget, at the measured fps.

Each level is tracked per title: L0 loads (imports bound), L1 boots (first present), L2 menus (interactive, sound), L3 in game, L4 plays through without known issues. Milestone 1 is L3 for the reference titles.

## 10. Phase 1 as built

- `core/crates/telemetry`: owners and ledger with the tagged global allocator, thread registry, frame ring, GPU timestamp spans, CPU (per core, per thread) and memory samplers on Windows (`NtQuerySystemInformation` processor times; every thread of the process from a Toolhelp snapshot, timed with `QueryThreadCycleTime` against the TSC rate measured over the same interval and named by `GetThreadDescription`; `GetProcessMemoryInfo`, `GlobalMemoryStatusEx`) and Linux (`/proc`, for tests), the GPU probe the gpu crate registers (adapter name, DXGI budgets), the verdict.
- `core/crates/settings`: the schema, the atomic store, clamping, protocol v2 messages.
- `core/crates/overlay`: egui panels (frame-time graph with 60/30 fps lines, CPU cores, busiest threads, GPU, memory by owner, verdict, live settings) and its D3D12 renderer. With a title running, the Title panel comes first. It shows the traps (`kernel.traps` mode, the latest call and each call's count), the `gpu.log_failures` sites with their results and counts, DirectStorage (files, queues, requests in flight and failed, bytes, zlib, the BCPack tables, BCPack unpacked and refused), audio (XMA voices, Opus, the DSP and the coprocessor, each with its time), and where GameInput, the game runtime and the sandbox stand. The executable gathers these from each module's own counters (`core/src/panel.rs`), so the overlay depends on none of the modules. `overlay.open` opens the overlay from the first frame, without F3, and `overlay.start_panel` starts it with one panel open and the rest as their one-line summaries, so a frame grab shows that panel whole.
- `core/crates/gpu`: the adapter (high-performance first, software adapters last), the swap chain on the child window, two frame slots, and three GPU timestamps per frame (start, overlay start, end) read back two frames later. Phase 1 asks for feature level 11_0 only.
- `core/crates/shell`: the child window and control pipe (protocol v1 plus v2's settings messages).
- `core/crates/harness`: a synthetic workload whose GPU cost (shader loop count, draws), CPU threads (count, load), present-thread work, hitches, title RAM and texture VRAM are live settings, so every panel of the overlay moves when you turn a knob. Its threads are `title-sim/<n>`, and its memory is charged to `title.graphics` and `gpu.textures`, as a title's would be.
- `core/crates/core`: `xsemu-core.exe`. In Phase 1, `run` starts the harness in place of a title (`run --host-hwnd … --control-pipe … <anything>`), and `harness` opens it in a window of its own for testing without the launcher.

The other modules exist as empty crates (a `lib.rs` that says what the crate owns and which phase fills it), so the map in AGENTS.md points at real folders from day one.

## 11. Phase 2 as built

- `core/crates/loader`: PE32+ x64 images from bytes. `Pe::parse` reads the headers; `Pe::map_into` lays the file out in memory the caller owns; `load` relocates to the base the caller chose, reads the import, delay-import and TLS tables from the mapped image, and writes each import's address into its IAT slot. The kernel answers each import through `Resolver` with `Bound` or `Trap` (a stub that names the import when called, so nothing returns a silent zero). Delay-loaded imports are listed, not bound. The `Census` counts bound, unresolved and delay-loaded imports per module. Every read is bounds-checked: a truncated or corrupted file is an error, never a panic (tested on every truncation and on corrupted header bytes).
- `Package::open` reads a game folder the way the launcher does (`MicrosoftGame.config` found without regard to case, UTF-8 or UTF-16, comments ignored): identity, version, display name, the listed executables, and the first of them that exists. A name that leaves the folder (`..`, a drive, a root) is refused.
- `xsemu-core inspect <exe | game folder>` prints the package, then the loader's view of the executable: sections and protections, relocations, TLS, and the census. Checked against `objdump -p` on the CI-built `xsemu-core.exe`: same base, size, entry, 6313 relocations and 170 imports in 18 modules.
- `core/crates/loader/src/map.rs` with `core/crates/memory`'s `Region`: a title image mapped into this process as it will run. The image's address space is reserved at its preferred base (anywhere else only when it has relocations), committed read-write, laid out and bound by `load`, then each section gets its protection, the headers become read-only, the unwind table (`.pdata`) is registered with `RtlAddFunctionTable` so exceptions and stack walks work through title code, and the instruction cache is flushed. The committed bytes are charged to the new owner `title.image`. `inspect --map` runs it.
- `core/crates/shell/src/crash.rs`: the crash handler. An unhandled fault (`SetUnhandledExceptionFilter`) or a Core panic sends the launcher `{"ev":"exit","reason":"crash"}` naming the exception, the module and offset, and the thread, then the process ends as it would have (the exception code, or an abort for a panic).
- `core/crates/core/src/title.rs`: `run` reserves the title's image range first thing in `main`, from the headers of the executable the package starts, before the window, the control pipe and the GPU driver exist. The DLLs `xsemu-core.exe` imports load before `main`, but they sit at system addresses; the driver's allocations come later, at device creation. Phase 2 only holds the reservation; Phase 3 maps into it with `map_in`. Under Wine, the Core's own exe sits at 0x140000000, the usual title base, so the title moves there; on Windows, ASLR places the Core's exe elsewhere.
- The launcher's side of protocol v2 settings: it parses `settings`, `setting` and `setting_error`, saves every changed value in the title's `core-settings.toml`, and passes that file back with `run --settings`.

## 12. Phase 4 as built so far

- `core/crates/memory/src/tracking.rs`: write tracking by reader (sections 5.3 and 5.5). A `Tracker` covers one reservation of title memory in 64 KiB units with 8 bytes each: the coherency class and the id of an interned, reference-counted reader set, so a buffer's units share one set and freed mirrors leave nothing behind (8 GB of title memory costs 1 MB). `written(pages)` turns the pages the OS saw written into, for each mirror, the merged address ranges of the units it reads, and counts written units nobody reads.
- `Region::reserve_watched` and `take_written`: the OS records writes (`MEM_WRITE_WATCH`), and one `GetWriteWatch` call with reset per reservation and sync point reads them. No guard pages, no `VirtualProtect` on the hot path.
- `watch.rs`: title memory made of section views (physical pages) gets no write watch from the OS, so a consumer arms the ranges it needs, such as a texture placed on title memory. Each writable page turns read-only, keeping its guard and cache bits. A vectored handler, first in the chain, takes the first write to an armed page from any thread: it records the page, gives the page its protection back and resumes the write. Every other fault goes on to the crash handler. `take_written` hands over the written pages and arms them again; a submit takes every armed range's pages in one call (`take_all_written`), so its cost follows the pages written, not the textures watched. A page the OS won't make read-only is pinned by a GPU heap opened in place on its allocation: in the title's plain allocations, which xmem reserves with `MEM_WRITE_WATCH`, it is watched by the OS's record of its writes, asked a run at a time without clearing and cleared only for the pages taken; elsewhere by a digest of its bytes, read at every take. Writes the OS makes from the kernel fail on a read-only page instead of faulting, so the Core's own (DirectStorage's `ReadFile`) call `writing` first, and so do the kernel's stand-ins for the title's `ReadFile` and `ReadFileEx`. The kernel's `VirtualProtect` keeps a page armed through the title's own protection changes and tells the title the protection it set; `XMemVirtualQuery` reports that protection too. Reads the host's CRT makes inside `ucrtbase` (`fread`) go straight to the host's `ReadFile`, so they still fail on an armed page. A title's overlapped read (`ReadFile` pending, `ReadFileEx`) holds its pages until its `OVERLAPPED` no longer says pending, so a take in between neither hands them over nor arms them. A write of the Core's own holds its whole range, watched or not, so a range armed while it runs keeps those pages writable until it ends. A view mapped or unmapped in an armed range counts as written. The faults, their time and the armed and written pages are counted and shown in the overlay's Title panel. The cost is one fault per page per sync interval, paid only on armed ranges.
- Tests: synthetic patterns (sequential, scattered, overlapping mirrors, partial units, clipping, removal), a 2000-step random sequence checked against a naive per-unit model, and on Windows real writes into a watched region reaching only the mirrors that read them.

Still to come in Phase 4: the VRAM budget and residency (5.6), owner-tagged pools, and reading each range's coherency class from the title's own protections into the tracker (`memory/src/console.rs` splits a console protection into the host's and its class; xmem keeps it per reservation).

## 13. Phase 3 as built so far

Binding comes first, decided from the import census of reference titles and the DLLs they ship: hundreds of imports across dozens of modules, a handful of them console modules. `core/crates/kernel` answers every import in this order:

1. The Core's own export table (`exports.rs`), keyed by module family and name. A family drops `.dll` and an API set's contract version, so one entry serves `api-ms-win-core-memory-l1-1-0` and `-l1-1-2`; ordinals are `#N`. The table can take over single functions of any module, a Windows one included (the loader functions, `VirtualAlloc`, threads), which is how the Core owns them while the rest of the module stays the host's.
2. A DLL the title ships in its folder root (`dlls.rs`): the title's own copy wins over the host's, the VC runtime included. A DLL is loaded the first time an import needs it, in two halves (`lay_out`, or `map::stage` live, then `bind`): its exports are known before its own imports are bound through the same binder, so DLLs that import from each other, or from themselves, find each other. Forwarders are followed through the same order, at most 8 deep. `inspect` lays them out at their preferred bases; `inspect --map` maps and binds them.
3. The host's Windows (`host.rs`): every module that isn't a console module, loaded from System32 only, never from the title's folder or the current directory.
4. A named trap (`trap.rs`): a 32-byte thunk per import, in executable blocks charged to `title.image`, that jumps to one handler with the import's id. The handler panics with `title called <module>!<function>, which the Core doesn't implement`, and the crash handler reports it to the launcher.

Console modules (`modules.rs`: xmem, d3d12_xs, xg_xs, xcrdapi, acphal, xapu, chad, gameinput, xaudio2_9, xgameruntime) are never the host's, even where a PC DLL has the same name: the ABI differs, or (`gameinput`) the Core stands in front of the PC's. The Core implements them or they trap. `d3d12_xs` binds to the GPU module's entry points and IIDs (`xsemu_gpu::xs::exports`, added to the kernel's table by `title_exports` in the `xsemu-core` crate), and `run` installs the device the Core presents with before the title starts, so the console device is made on it. `xg_xs` binds to `xsemu_gpu::xg::exports` on every host: the console's layout library, plain Rust over the layouts in `gpu/src/formats/xg_layout/`. The list grows with each title's census. `Binder` applies the order, implements the loader's `Resolver` and counts where imports went; `xsemu-core inspect` prints that count after the census.

Checked under Wine: `inspect --map` of a folder holding the Core's own exe beside copies of two PE system DLLs maps both DLLs with our loader and binds the 26 imports into them and all of their own imports, none trapped.

Starting the images (`start.rs`). A title image reads its `thread_local` data through the thread's TLS array: `mov r64, gs:[0x58]`, then the entry at the index the loader wrote into the image. An executable's index is 0 on Windows and on the console, so its compiler may read the executable's block as the array's first entry without reading the index. In the Core's process the host's array belongs to the host: entry 0 is `xsemu-core.exe`'s, and when a host DLL with TLS loads (`d3d12.dll` and `dxgi.dll` have it, so device creation does) and the array is full, the host's loader gives every thread a new array holding only the entries it knows. Both were measured on the PC: a title executable that read entry 0 read and wrote the Core's own thread-local data and stopped somewhere different on each run (an int3, a fast-fail, a call through a -1 allocator pointer in a static initializer), and with the title's blocks placed in a longer host array, title main's array became the loader's 41 entries and the title faulted on its first thread-local read.

So the title's TLS lives in an array of its own per thread, 64 entries: the executable's block at 0, each DLL with TLS from 1, in load order, and each image's index variable holds its entry. The array's address sits in one of the Core's dynamic TLS slots (`TlsAlloc`, one of the 64 the TEB holds inline, at `gs:[0x1480 + slot * 8]`), which the host's loader never touches. The loader lists every TLS array load in each image's code sections (`ArrayLoad` in `tls.rs`), found by decoding each section as one run of instructions with iced-x86, so bytes inside another instruction or data never match, and the kernel rewrites each in place to read that slot (`tls_loads.rs`): the same nine-byte instruction with another address, so registers, flags and the stack are untouched and `rsp` loads need nothing special. Every thread that runs title code gets its array and each image's block filled from its template; the kernel frees them (charged to `title.heap`) as the thread ends. Then it makes the calls Windows would make, in dependency order: each DLL's TLS callbacks and `DllMain(PROCESS_ATTACH)`, then the executable's TLS callbacks. The Core's own code reads its index (`_tls_index`) and keeps the host's array. Checked under Wine with the synthetic image: a prepared thread reads its template through the rewritten load even after its `gs:[0x58]` is replaced, and the callback and `DllMain` each run once.

The kernel keeps a list of prepared threads, so a DLL the title loads late gives each thread already running its block.

Windows calls each DLL it loaded on every thread that starts and ends, whoever created the thread, and the title's images get the same: the Core puts a TLS callback of its own into its executable's TLS directory, so the host's loader calls it for every thread of the process. Once a title runs, a new thread gets its title TLS, then each started image its TLS callbacks and `DllMain` with `DLL_THREAD_ATTACH`, in start order; as the thread ends, `DLL_THREAD_DETACH` in reverse order, then its title TLS is freed. That covers the title's own `CreateThread` and `_beginthreadex`, thread-pool threads and the driver's threads alike, with nothing for the title to call. `DisableThreadLibraryCalls` on a title DLL turns its `DllMain`'s thread calls off; for an image with TLS of its own it fails, as on Windows. Only a thread that got its title TLS gets the detach calls.

The first Core-owned functions: the library loader (`libloader.rs`), registered for `kernel32`, `kernelbase` and `api-ms-win-core-libraryloader`. The host's loader never saw the title's images, so these answer for them, from the running title (`title.rs`, one per process):
- `LoadLibrary*` of a DLL the title ships (by name, or a path ending in one) loads it through the kernel: mapped, bound, its TLS assigned on every prepared thread, its TLS callbacks and `DllMain` run. A module the title doesn't ship loads from System32 by bare name only; a console module or any other path fails with `ERROR_MOD_NOT_FOUND`.
- `GetModuleHandle(NULL)` is the title's executable; a shipped DLL's handle is its base once loaded.
- `GetProcAddress` resolves through the binder, so the title finds the Core's own functions on the host's modules too (`GetProcAddress(kernel32, "LoadLibraryW")` is the Core's).
- `GetModuleFileName*` gives the title's own paths, truncating as Windows does; `FreeLibrary` of a title module keeps it.
- The title's own loader lock (reentrant) covers loading and starting title DLLs, one thread at a time. It is not the host's (ntdll's): binding loads host modules, and the host's `LoadLibrary` waits for every thread that is starting, which waits for ntdll's lock, so holding that across a load deadlocks once a thread starts. The calls for threads starting and ending, which the host's loader makes under its own lock, never take the title's lock, and a `LoadLibrary` or `GetProcAddress` from outside the title's lock loads the host modules it needs before taking it: those a title DLL and the shipped DLLs it brings in import from (read from their files), and the module a `GetProcAddress` names; a module the process has is only counted again. What can still make a host load under the title's lock: calls a `DllMain` or TLS callback makes while its image starts, a title DLL's export forwarded to a host module not loaded yet, a DLL whose imports can't be read ahead, and a host export forwarded inside the host's own `GetProcAddress`. Each deadlocks only if a thread starting at that moment runs title code that waits for the title's lock. A thread that starts while a DLL starts (a `DllMain` starting a worker) gets that DLL's thread calls once it has started, before the thread's own code runs, when it is the title's thread (`CreateThread`); on Windows it would wait for the DLL as it starts. Each image's start is recorded before its `DllMain` runs, so a nested load never starts it twice, and a DLL whose `DllMain` returned FALSE stays refused (no handle, no exports). `LoadLibraryEx` opens a host module as data or resources when asked; a title DLL can't be (its code would run), and `DONT_RESOLVE_DLL_REFERENCES` isn't supported. The `A` functions convert through the ANSI code page both ways. `GetProcAddress` on the executable answers from its own export table.

`VirtualAlloc`, `VirtualFree`, `VirtualQuery` and the heap functions stay the host's: on the console they behave as they do on Windows (the console's own memory types moved to xmem's `XMemVirtualAlloc`), so the title's memory from them is the host's, one copy, at the addresses the host gives.

The title's threads on the host's processors (section 3.1): `cpus.rs` plans, once, which host logical processors each title processor runs on, from the host's cores (`GetLogicalProcessorInformationEx`), in the processor group with the most of them. The fastest cores go first (performance cores on hybrid CPUs), and the group's first core goes last, since the host's own work lands there most. With SMT off each of the title's 7 cores gets a whole host core; with SMT on, title processors 2k and 2k+1 are the two siblings of one host core. The host cores left over are for the Core's threads; with none left, those share the last two title cores, as the console's OS shares them. A PC with fewer than 7 cores gives several title cores the same host core. `threads.rs` answers in those terms:
- `CreateThread` starts the thread suspended, sets it on all title processors, registers it with telemetry as a title thread, and then resumes it unless the title asked for it suspended.
- `SetThreadAffinityMask`, `Get`/`SetThreadGroupAffinity` (group 0 only), `GetProcessAffinityMask` (the title's 7 or 14 bits), `SetThreadIdealProcessor` and `GetCurrentProcessorNumber` take and give title masks and numbers. Each thread's title mask and ideal processor are kept as the title set them, because the host's mask can't tell apart title processors that share a host core.
- Priorities and `SetProcessPriorityBoost` stay the host's: the GDK documents no console difference.
- The plan uses SMT off until `run` reads the title's `SMTEnabled` (in `VirtualMachine`, MicrosoftGame.config).
- `GetLogicalProcessorInformation` (`sysinfo.rs`) describes the title's processors, never the PC's: 7 cores (SMT pairs with SMT on), each with a 32 KiB L1 data cache, a 32 KiB L1 instruction cache and a 512 KiB L2, an L3 of 4 MiB per cluster (title cores 0-3 and 4-6), one package and one NUMA node, with 64-byte lines. The L1 data and L2 sizes and the two clusters are the GDK's. The L1 instruction size, the associativities and the L3 size are Zen 2's: the GDK doesn't say what the console reports.

`run` runs the title (`core/crates/core/src/title.rs`). The executable's image range is reserved first thing, before the window, the pipe and the GPU driver; a folder with no `MicrosoftGame.config` runs the harness instead, and a package whose executable can't be read or placed fails the run. Once the pipe and the crash handler are up, the executable is staged into its range (its exports known) and recorded as the running title's executable. Everything after that happens on the title's main thread, `title main` (role `title`, with the stack reserve the image asks for), as Windows starts a process on its first thread: the thread gets its title TLS first, then the executable is bound under the title's loader lock, which loads and starts the DLLs its imports need, then `Title::start_exe` starts any DLL not started yet, each after the DLLs it imports from (a failed or refused one among its imports fails the start), then the executable's own TLS and TLS callbacks. So every `DllMain` and TLS callback runs with the TLS it reads. Then the entry point runs, with the process environment block as its argument. `run` waits until the start succeeded or failed before going on. The harness doesn't run beside a title; the window, the overlay and the present loop do. A pause isn't acknowledged while a title runs, since holding its threads is still to come. When the entry point returns, the Core sends `exit` with reason `title_exit` and its value, and the process exits with it; the first call into a trap stops the process through the crash handler with the function's name. Checked under Wine with the synthetic image as a package's executable: the main thread reads the executable's TLS template through `gs:[0x58]`, and its TLS callback ran once for the process start, reading the same template.

A title reads its package and nothing else of the PC, and writes only into its sandbox (`run --sandbox <dir>`, by default `run-sandbox` beside `xsemu-core.exe`). Three layers make sure of that, set up before any of its code runs:
- Withheld imports (`kernel/src/withheld.rs`). Host functions that start processes (`CreateProcess*`, `ShellExecute*`, `WinExec`, the UCRT's `system`, `_spawn*`, `_exec*`, `_popen`), write the registry (the `Reg*` and `SH*` writes; reads stay the host's), or take a path (every path-taking file function of kernel32, ntdll and the UCRT that the Core doesn't own) bind to named traps, and `GetProcAddress` doesn't find them.
- The file functions titles use are the Core's (`files.rs`): `CreateFileW`, `CreateFile2`, `DeleteFileW`, `CreateDirectoryW`, `RemoveDirectoryW`, `Set`/`GetFileAttributes*`, `FindFirstFileW`, `MoveFileExW`, `GetDiskFreeSpaceExW`, `GetTempPath(2)W`, renames by handle, and the UCRT's `fopen`, `_wfopen`, `remove` and `_wstat64`. Every path is made absolute and placed by `sandbox.rs`. The package, at its own path or as the game drive `G:`, is read-only: opening it to write, truncate or delete fails with `ERROR_ACCESS_DENIED` (`EACCES` for the UCRT). Every other drive's path goes under the sandbox, one folder per drive letter (`D:\saves\1.dat` is `<sandbox>\D\saves\1.dat`). Network shares, devices and paths with `.` or `..` left in them are refused. So is any path that passes through a junction or link below the package or the sandbox folder, and the title can't make one: `DeviceIoControl` refuses to set reparse points, and link creation is withheld. ntdll's own loader entry points (`LdrGetProcedureAddress*`, `LdrGetDllHandle*`, `LdrLoadDll`) and kernelbase's `GetProcAddressForCaller` are withheld too, so nothing reaches a withheld function past the Core's `GetProcAddress`. The title starts in its package folder, so relative paths read the package. The rest of the census list is withheld until a title needs it, which its trap says.
- The OS backstop (`files::confine`). The sandbox gets a low mandatory label that its contents inherit, and the process drops to low integrity. From then on Windows refuses the process's writes to anything not labelled low, whatever code makes them: the UCRT's internals, host DLLs, COM. The control pipe, the window and the GPU device already exist by then. A test in a child process checks the confinement on Windows; Wine doesn't enforce integrity levels, so there it prints SKIPPED.

The game runtime (`xgameruntime`) is the PC's by default (setting `kernel.gameruntime`, `kernel/src/modules.rs`). A title loads it by name and asks it for each API family's table, as a PC title does, so with `host` it gets Gaming Services' `System32\xgameruntime.dll`, running inside the sandbox at low integrity like the rest of the process. The Core's own functions stand in front of the PC's one at a time where the console's runtime differs (the export table wins over the host). Saves never reach the PC's runtime, which would sync them with the player's real cloud saves and keep them outside the sandbox: the Core's `QueryApiImpl` (`kernel/src/gameruntime.rs`) answers persistent local storage from `<sandbox>\saves\<title id>\pls\` and the save class (`XGameSave`, `kernel/src/gamesave.rs`) from `<sandbox>\saves\<title id>\gamesave\<SCID>\`, in the layout the launcher's Saves page reads (`kernel/src/saves.rs`, docs/launcher-saves.md), and passes every other class to the PC's. Without a save folder the save class is refused. Nothing syncs: every container is local and reports itself in sync. The asynchronous save calls complete through the PC runtime's XAsync, on the title's queue. With `core` it is a console module: loading it fails until the Core implements it.

xmem, the console's memory module, is the Core's (`kernel/src/xmem.rs`; the ABI as values in `xalloc.rs`, from the GDK's facts in our own words):
- `XMemVirtualAlloc` is `VirtualAlloc` with console page sizes (64 KiB and 2 MiB, aligned to their size), `XMemFlags` (32-bit and narrower address limits, `XMEM_2MB_ALIGN`, the tag), and console protections. A fixed base is rounded down to the boundary and the reservation still reaches the end of what was asked; a commit with no base reserves too, as `VirtualAlloc` does. The host gets each page's CPU protection only, and the console protection is kept with the reservation, so its coherency class (`memory/src/console.rs`) is there for the GPU module's tracking. The bytes committed are charged to `title.heap`, or `title.graphics` for graphics memory. The title frees that memory with `VirtualFree`, which the Core takes over to keep the charges right and passes on to the host.
- `XMemVirtualQuery` adds the `XMemFlags`, page size and tag to the host's answer, and the console's own protection bits (cache mode, GPU access) to the host's current CPU protection of committed pages.
- `XMemAlloc` goes through the title's hooks: the executable's `__XMemAllocationHooks__` export, else `XMemSetAllocationHooks`. `XMemAllocDefault` places a block the way the console's default allocator does: the title's Win32 heap for small CPU blocks, a heap per memory type for the other small blocks (so a page holds one type; each is one fixed 1 GiB range registered like a reservation of its type, so a query on a small block answers as for a large one), and an xmem reservation for large, physical, 32-bit, 2 MiB-page or widely aligned ones. `XMemFreeDefault` finds the block the same way.
- The title's budget is the console profile's (`console.profile`, `memory/src/profile.rs`) in the mode the title's `MicrosoftGame.config` asks of that console (`XboxLockhartTitleMemory`, `XboxAnacondaTitleMemory`; Standard by default): Series S, the default, 7,998 MiB Standard, 7,904 of it GPU-optimal, or 8,572 MiB Advanced, 8,032 GPU-optimal; Series X 10,208 MiB Standard, all GPU-optimal, or 13,312 MiB Advanced, 10,208 GPU-optimal. `XMemGetWorkingSetStatistics` reports it against what the ledger charges to the title. `XMemTransferMemory` gives the system memory in 2 MiB steps, and a retail console has no tools memory.
- Physical pages (`physical.rs`): `XMemAllocatePhysicalPages` hands out page numbers, 64 KiB each, as the console numbers them: 4 KiB frame numbers, so each is a multiple of 16 (titles keep them shifted down by 4), and any other number is refused: plain pages with no page size or `MEM_64K_PAGES`, whole 2 MiB clusters with `MEM_2MB_PAGES`. They come from pagefile-backed sections, closed when all their pages are freed. The title's are reserved and committed on use (`memory.commit_on_use`, on by default; off commits each section whole as a reference): a page is committed, and charged to `title.heap`, the first time anything touches it, through the view that faulted (a vectored handler that runs after write tracking's). What reaches pages without faulting commits them first through `xsemu_memory::commit`: the kernel's `ReadFile` stand-ins and DirectStorage (`watch::writing`), its `WriteFile` stand-ins, write tracking arming them, a texture's fill before it checks its bytes are readable, the title's `VirtualProtect`, and the GPU opening a window of a section as a heap. The title's budget counts its allocated pages whether they're committed yet or not. `XMemVirtualQuery` reports a mapped page not yet used as committed with its view's protection. A section can't decommit, so a page stays committed until its section closes. The commits' sections (`title.graphics`) stay committed whole, since the title committed those pages itself. An allocation takes its pages from one section that has room for all of them, else from a new section of its own, made whole clusters of 32 pages; short of budget for that, from whichever gives more, the section with the most free pages or the biggest new one the budget allows. A section's page numbers follow its offsets. Pages a title allocates together are so one section, which the GPU opens as one heap however the title maps them. Whole contiguous clusters come with `XMEM_2MB_CLUSTERS`, and no more than the title's budget is handed out. A mappable reservation is a host placeholder. Mapping a page splits a 64 KiB piece off it, or a 2 MiB piece for a 2 MiB-page reservation, where one entry is a whole cluster. The piece is replaced with a view of the page's section, so a page mapped at several addresses is one copy, and all of its mappings must share one cache attribute. Unmapping puts the placeholder back. `VirtualFree` releases a mappable reservation whole: every view, then every placeholder piece.
- Still to come: xmem's write watch and heap functions, which trap by name. Graphics memory is given out before a D3D12 device exists, where the console refuses it.

Next in Phase 3: the rest of the boot set: `psm-appnotify`, memory information; then d3d12_xs device creation.

Unimplemented calls (`kernel/src/unimplemented.rs`): by default a call nothing implements stops the title with its name. The diagnostic setting `kernel.traps = log` (off by default) instead logs each such call by name with its count. That covers an import trap and a d3d12_xs slot trap. The call returns its family's honest failure: `E_NOTIMPL` for the console's modules, `STATUS_NOT_IMPLEMENTED` for the native API, `ERROR_CALL_NOT_IMPLEMENTED` for the registry, `INVALID_HANDLE_VALUE` for a file open, or a zero with `ERROR_CALL_NOT_IMPLEMENTED` as the last error. The title's own `int3`, the assertion that usually follows, is logged and stepped over, so one run lists the stops ahead. Contained run 38 in log mode: three d3d12_xs slots (`ID3D12Device::GetCustomHeapProperties`, list slots 131 and 132), then the title's assertion after its GPU start failed, then a null read; GPU start gates everything after it.

## 14. Phase 5 as built so far

The facts the GPU layer is built on were read from GDK 261000 on the user's PC and written down in our own words (captain Drive, `handoffs/ZOR-780-d3d12xs-abi.md`). They refine section 6.1:

- The console's d3d12 isn't COM. Every object starts with a pointer to a flat table of functions, then a u32 of flags and a u32 reference count, and each entry takes the object first. Integer and pointer returns call like COM; struct returns follow the plain C rule (an 8-byte struct in RAX, a larger one through a buffer in RCX with the object in RDX), which is not what a PC COM method does.
- The device's table is `ID3D12Device11`'s, 139 slots (0-43 the PC's base, 44-82 the console's own block, 83-138 Device1-11); the command list's is `ID3D12GraphicsCommandList8`'s, 150 slots; the queue has 38. Copy work goes through a list type of its own (DMA, 16), not D3D12's copy lists. Device8 and GraphicsCommandList5/6 have IIDs that differ from the PC's, and titles import IIDs as data from `d3d12_xs`.
- Titles compile parts of the API into themselves: 23 hot list methods write GPU packets straight into a put buffer inside the list object while it has room, and retail titles write CBV descriptors and copy descriptors into descriptor memory themselves (a CPU descriptor handle is a plain pointer; strides 32, 16, 112 and 128). A list the Core hands out with its put-buffer limits at zero sends every packet method through the table; descriptor heaps are title memory in the console's descriptor format.

Built:
- `core/crates/gpu/src/xs/abi.rs`: every interface a title gets, as its methods in slot order and the IIDs it answers, transcribed from the facts note. It is the source in the repository (the note is GDK-derived and stays off it), maintained by hand and held by its tests: slot counts and anchor slots per interface, unique names, the console IIDs that differ from the PC's. Nothing else in the layer writes a slot number; classes name their methods.
  The queue and both command lists come in two generations: titles built with a GDK before April
  2025 (GXDK edition 250400) have no `InsertGpuMarker`/`InsertTimingMarker`, so every method after
  them sits two slots lower (`Edition::Unmarked`; every reference emulator agrees on this). Each
  object's table is built for its device's edition. A device asked for as `ID3D12Device11` serves
  the marked tables; otherwise the title's GXDK edition decides, which whoever loads the title
  reads from the executable's `.xbld` section (`Edition::gdk_of_xbld`) and passes to
  `xs::set_title_gdk` before the device is created. A title nobody describes gets the 261000
  tables.
- `com.rs`: `Com<T>`, the console's 16-byte header followed by the class's state (its console-visible fields first, `repr(C)`). IUnknown, private data, names and `GetDevice` are shared. Every slot a class doesn't implement holds a trap that stops the process naming the interface, method and slot (`title called d3d12_xs ID3D12Device::CreateHeap (slot 28), which the Core doesn't implement`). The table entry before slot 0 points to the class's info, so shared methods and traps work without knowing the class.
- `entry.rs`: `D3D12XboxCreateDevice` (one device per process, on the host device the Core presents with, `install`) and `D3D12ConfigureVirtualMemoryX` (only before the device; the graphics window from 2 GiB to the end the GDK's PC runtime reported). `xs::exports()` lists them and the IID data symbols for the kernel to bind.
- `device.rs`: the device object with its console-visible fields (a zeroed null constant buffer, the out-of-line flag set so debug-built titles call the table) and the methods that only describe it: node count, descriptor sizes, the adapter LUID, removal reason, and `CheckFeatureSupport` from the host with no ray-tracing tier while `gpu.raytracing` is off.
- `fence.rs`: a console fence is a host fence. Queue signals reach it through the queue's submit thread in order, and CPU signals reach it directly, so a value the title reads has passed on the host GPU.
- `allocator.rs`, `list.rs`: a console list records on the title's thread into a host list from a per-type pool on the device (a segment), which goes back to the pool once the submit thread has handed it to the host. The graphics list object carries the console's 1384-byte field block with its put-buffer limits at zero. Direct and compute lists are graphics lists; DMA lists (type 16) run on a host copy queue. A list executed while still open becomes a stream: the queue holds its later work until the list closes, and `KickoffX` (on the list or the queue) sends the part recorded so far.
- `queue.rs`: `ExecuteCommandLists`, `Signal(X)`, `Wait(X)` and PIX events go to the queue's `gpu.submit/<type><n>` thread and return at once; that thread makes the host calls in order. Console priorities (flags bits 24-27) fold onto the host's normal and high. The flush and sync arguments of `SignalX` and `WaitX` are the coherency a host signal and wait already give.
- `states.rs`: the console's values the host doesn't share, mapped onto the host's: its `PRESENT` state and the "preserve" state bits (compression and DCC hints) drop, the barrier flag that asks not to flush the pipeline drops, the acceleration-structure resource flag moves to the host's bit, and swizzle-mode texture layouts become the host's own choice. A buffer translated shaders can write (every GPU-only buffer, and buffers on title memory) is read through its write view as well, because a translated program can't tell which state the buffer is in when it runs. So every shader use of such a buffer (vertex and constant buffer, unordered access, either shader-resource state) is the host's `UNORDERED_ACCESS`, at creation and in each barrier the title records. A transition between two shader uses becomes a UAV barrier, which keeps the title's ordering. A state that also names a fixed-function use (index buffer, indirect arguments, copies) keeps that use for the host, and is logged by name through `gpu.log_failures` with a count, since shaders then reach the buffer through a view its state doesn't allow. Enhanced barriers would remove that case: buffers with `ACCESS_COMMON` take any access. But they're an optional driver feature, and Windows 10's inbox runtime lacks them without the Agility SDK, so the Core stays on the legacy barriers every runtime and driver has.
- `resource.rs`: a resource's address is its GPU address and the CPU's. A committed CPU-visible buffer (upload, readback, a CPU-visible custom heap) is a host buffer on the matching host heap, mapped for its life; the mapping is its address, so the title's writes are the GPU's data with no copy, and it is charged to `title.graphics`. A GPU-only resource lives in VRAM, charged to `gpu.targets`, `gpu.textures` or `gpu.buffers`, and a committed one reserves an address range with nothing behind it so its address is unique. A buffer `CreatePlacedResourceX` puts on the title's memory is placed in the host's view of those pages as a heap: a window of the pagefile section xmem maps that memory from (found through `xsemu_memory::sections`, where each view is a run of a section at an offset), the bytes the buffer needs rounded out to a grid (`gpu.section_window`: 64 KiB by default, so a window is the buffer's own pages; 2 or 16 MiB as references), opened by address through a view of just that window the Core maps for itself (`OpenExistingHeapFromAddress`: a section opened as a file mapping stays charged to the system's commit until Windows restarts, whatever the process releases), placed at its offset in the window, so a buffer can span any number of views that map the section in order. Opening pins a heap's pages, so a section is opened only where buffers are placed: an open window that covers a buffer is shared, and a buffer across a grid line gets a window over both sides. Each title page a placed buffer holds in the directory points at its section bytes through one window, which stays open while any buffer holds the page there; or else the one allocation holding it (`OpenExistingHeapFromAddress`). A buffer on views that map their sections out of order (physical pages a title maps in its own order) is one host buffer per run of a section's bytes in order, each placed on its section's heap: shaders reach every page through the directory, and buffer copies and barriers split by run. A buffer view, a texture copy's buffer footprint or a query resolve that crosses from one run into the next fails by name through `gpu.log_failures` (the view is null, the command is dropped) and is counted, until a title needs one. The host refuses reserved resources tiled onto such heaps (an RTX 3080 removes its device). A buffer past the end of its section or allocation fails with E_INVALIDARG and says so. Wine's vkd3d doesn't have that call, so there the creation fails with its error, and it is to be proved on Windows with a real adapter. A placed texture keeps the title's address and lives in VRAM; the title's pages under it aren't used. A texture the GPU only reads (no render target, depth or unordered access, one sample) is filled from the title's tiled bytes at the title's next submit after it is placed, and again at the submit after any write to its pages, which the memory module's write tracking reports (section 5.5) (`fill.rs`): untiled on the CPU through the layout's address tables into an upload buffer (`untile.rs`), copied into the host texture on the Core's own direct queue, which every queue's submits wait for while it runs; each fill holds its textures until it's done. The copy starts from the state the title's submitted transitions left each subresource in, tracked per subresource as each list is submitted, and puts it back. A fill after a write copies only the subresources on the written pages (a mip in the packed tail counts the whole tail), with the written pages taken once per submit for every texture on them, so textures sharing pages are all filled. It doesn't wait for earlier submits: on the console the title's CPU write is to the memory the GPU reads, so the title has already finished the GPU work using those subresources, and the other subresources aren't touched. Untiling on the GPU comes next. A texture's size and alignment, in `GetResourceAllocationInfo` and on a heap, are the console's: the layout `xg_xs` gives the same description on the Series S (`states::texture_surface`), which the title's data and its placements are made for. A family the layouts don't cover yet (depth targets under Lockhart) takes the host's size and is logged.
- `descriptors.rs`: a descriptor heap is title memory at the console's strides. `CreateRenderTargetView` and `CreateDepthStencilView` write a 64-byte record into the descriptor (a magic, the view kind, the resource and its serial, the view description), position-independent so the title's byte copies of it stay valid. A list command that uses the descriptor makes the host view from the record (cached on the resource, in host heaps of 256) and skips with a message when the record names no live resource. `CopyDescriptors(Simple)` copy bytes.
- `views.rs` and `gpu/src/formats/`: CBV/SRV/UAV and sampler heaps hold the console's own descriptors. `CreateConstantBufferView` writes the 16 bytes a retail title's inlined version writes (a V# of 16-byte records; a null description views the device's null constant buffer). `CreateShaderResourceView` and `CreateUnorderedAccessView` write a 32-byte entry: a V# (raw, structured, typed, or the console's strided typed) at the resource's title address, or a T# with the view's type, mips and slices (a volume UAV in the hardware's write mode, its W slices at the bound mip), its format from the DXGI table and its component order from DST_SEL; a buffer view's component mapping goes into its V#'s DST_SEL too. `CreateSampler`, `CreateSampler2` and `CreateSamplerX` (the console's 108-byte description with the hardware's filters) write an S#. No resource gives the all-zero null descriptor. T#s carry the resource's swizzle mode, linear while resources are laid out the host's way; custom border colours read as transparent black until heaps have a border table. The descriptor types decode and check plausibility too, for whoever reads heaps the title wrote. Tests: encode and decode round trips, the CBV's qwords, the format tables and junk rejection in plain Rust; through the device's table on Windows and Wine, buffer, constant buffer, texture and sampler views decode from the heap with the resource's address, size, format and type.
- `commands.rs`: `ResourceBarrier`, `ClearRenderTargetView`, `ClearDepthStencilView`, `CopyBufferRegion`, `CopyTextureRegion(X)` and `CopyResource(X)` on the graphics list, and the barriers and copies on the DMA list. A transition whose host states match is dropped (the console's `PRESENT` is the host's `COMMON`).
- Tests run the classes through their tables as a title would, on Windows and under Wine on vkd3d: fences only move when the host gets there, every list type records and runs on its queue across frames, an open list holds its queue until it closes, an upload buffer's mapping is its GPU address, a copy chain through a GPU buffer reaches a readback buffer on the direct and DMA queues, and a clear through a byte-copied title descriptor reaches the target's pixels.

- `compute.rs`, `pipeline.rs`: compute pipelines, the first Phase 6 objects. `CreateComputePipelineState(X)` and `CreatePipelineState` (a compute stream) read the title's container for its GFX10 compute program, translate it (synchronously for now; the pool and caches above come later) and sign the DXIL with the validator's own hash (`shader::dxil::container::sign`, DXC's published algorithm), which every D3D12 runtime accepts with no validator at run time and no Agility SDK; the `BYPASS` sentinel would need runtime 1.615 or later. A DXIL-only container is refused (`E_NOTIMPL`) until the console's intrinsics are rewritten, as is any program the translator refuses, with the reason logged. Every pipeline is made against the binding contract's one host root signature, and keeps the title's root signature as its identity. `SetPipelineState`, `Dispatch` and `DispatchX` (whose flag `0x20` counts threads) bind the host pipeline, the bindless heaps, and `b0` and `b1` from the binder, in upload memory the list's allocator holds until its reset. A console program can read its own code and the constants placed after it (`s_getpc_b64`, then loads relative to it), so each pipeline copies its program's code as stored into upload memory mapped read-only in the address directory (`code.rs`, in 4 MiB chunks of 256-byte spans), as the console's pipeline creation copies it into driver memory, and `b0` carries that copy's address after the user SGPRs. The address stays out of the translation, so the translation is still a function of the shader alone and the durable cache keys on it. A shader-visible descriptor heap's memory is opened as a host heap and mapped in the address directory, so a program reads the V#s its tables name from the title's own bytes, as the translator's memory-addressed form does. Checked under Wine on vkd3d-proton 3.1 and lavapipe, with the translator's `WaveSize` removed for that run only (lavapipe's waves are 8 lanes): a container through all three creation methods writes title memory through the directory with its root constants. Graphics pipelines are made by `CreateGraphicsPipelineState(X)` and by `CreatePipelineState` for a stream with no compute shader, against a second host root signature with a `b0` per stage (vertex, pixel, mesh, amplification, each visible to its stage alone) and `b1` for all: each stage's container is translated (a vertex program as `VS`, or as the merged `GS` stage of a primitive shader; the translator takes no vertex or mesh programs yet, so a title's graphics pipeline is refused with the stage named), and the host gets a pipeline-state stream with no input layout, since translated vertex programs fetch their own vertices. Tessellation, geometry shaders, stream output and view instancing are refused by name. Draws (`draw.rs`): the list keeps its output-merger, rasterizer and input-assembler state (targets and depth through the console views' host views, an index buffer at its host address) and gives it again to each new host segment, since a list cut by a kickoff continues on a fresh host list; `DrawInstanced` and `DrawIndexedInstanced` bind each stage's `b0` from its program's layout over the graphics root arguments, one `b1` with the draw's first instance (`SV_InstanceID` starts at 0) and a V# per input-assembler slot from `IASetVertexBuffers` (title addresses, which a translated vertex program's fetch reads through the directory), and fail by name for a compute pipeline or an image slot that resolves to nothing. `ExecuteIndirect` runs a signature of a single draw, indexed draw or dispatch as the host's own `ExecuteIndirect` over the title's argument and count buffers, bound as a direct draw or dispatch is; each command's first instance stays in GPU memory, so `b1` gives 0 for it. A signature that also sets root constants, root views or buffer views is dropped by name: changing them per command would mean rewriting `b0` and `b1` on the GPU. The console's other draw methods (mesh dispatch, `ExecuteIndirectBundleX`) come next; derived and serialized pipelines are still named traps. What a graphics pipeline asks for is read by `graphics.rs`: `D3D12_GRAPHICS_PIPELINE_STATE_DESC` and graphics streams, whose layouts are the PC's (checked against the PC's headers at compile time) with the console's subobject numbers (AS 0x17, MS 0x18, depth-stencil 2 and rasterizers 1 and 2 at 0x64-0x66), into one form: the newest depth-stencil description, the classic rasterizer one (a float depth bias rounded). Its rectangle and quad topologies and its stencil operations past `DECR` have no host form and are refused by name, as are its own stream subobjects 0x19-0x1d, whose layouts aren't known.

- `pacing.rs`: the console's frame pacing, pure and tested on every platform. The frame interval is a grid of origins at the title's offset into each interval; each origin hands out a new frame pipeline token (a missed origin gives one token, not a backlog); the next origin is held while a presented frame that should be on screen by then hasn't flipped (frames handed out but never presented hold nothing, so a title that waits without presenting isn't stuck); a later interval change applies at the next flip; a flip drops the older frames still on the way. `GetFrameStatisticsX` answers interval, frame event, present and display entries from the last 17 frames, in QPC ticks.
- `frame.rs`: a `gpu.pacing` thread runs that clock on a high-resolution waitable timer, sets the handles a title scheduled with an event, and wakes `WaitFrameEventX` (which can also end on the title's own handles, and with `PROCESS_TOKEN_ON_TIMEOUT` starts a frame early with a token). `PresentX` takes the planes' resources (their first view), source rectangles and placements; the queue's submit thread signals a host fence after the work before it and hands the frame on. The presenter reads frames with `xs::screen::next` (the newest; older ones are dropped), makes its queue wait on the frame's fence, and reports `xs::screen::flipped`, which fires the title's flip event.
- `gpu/src/blit.rs`: draws a frame's planes onto the back buffer, back to front, each at its placement with linear scaling, later planes blended over the first. A plane is read in the state the title presented it in (the host's `COMMON`), promoted to a shader read for the draw.
- Tests (Windows and Wine): a title paced at 30 Hz gets origins about 33 ms apart with a new token each, clears its display resource, presents it, and the presenter's draw of it reads back as the title's colour; after the flip the title's statistics show the present and the display, and its flip event has fired.

- `timing.rs`: GPU time per queue. Each host `ExecuteCommandLists` a submit thread makes is bracketed by two timestamps from lists recorded once per slot (32 slots a queue) and resolved into a mapped readback buffer; a later submit reads every slot the queue's fence has passed and books the busy time under the queue's name (`xsemu_telemetry::gpu::QueueBook`). A submit whose slot is still in flight goes untimed, so nothing waits on the GPU. A copy queue is timed only where the host has copy-queue timestamps (Wine's vkd3d says it has them but refuses the query heap, so DMA queues go untimed there). The sampler turns the books into each queue's busy share over the last second (`Snapshot::queues`), and the F3 overlay's GPU section shows each queue's share and its ms a frame.

- The synthetic title (`core/crates/harness/src/title.rs`, setting `harness.title`) proves the path end to end. It is a thread that uses only what a title gets: the `d3d12_xs` exports and IIDs, and each object's table by slot. It sets its frame interval, waits for each origin, clears one of its two display resources, copies a sprite into it from an upload buffer, transitions it to `PRESENT` and presents it. The Core's present loop (`core/crates/core/src/app.rs`) waits up to 100 ms for the title's next frame, so the title paces the loop. It draws the newest frame with the blit, holds the last few until the GPU is done with them, presents, and reports the flip. Under Wine, the window shows the moving sprite at 30.0 fps with the title at 30 Hz and 59.2 fps at 60 Hz, and the overlay shows the title's direct queue's GPU time.

Next: fill whole method tables from the reference emulators' method lists (pipeline state, root signatures, the rest of the list), then the console's packet path (Phase 6). Still to come for presentation: HDR colour spaces and `SetHDRToneMapperX`, more than one view per plane, `DO_NOT_WAIT`. Still to come for resources: `CreateHeap` and `CreatePlacedResource` on a heap object, untiling on the GPU, volumes and depth among the textures filled, and the VRAM budget.

## 15. Phase 7 as built so far: GameInput

`core/crates/input`. A title imports `gameinput.dll!GameInputCreate` by ordinal 1 and calls it with one argument, the `IGameInput**` it gets back: the original GameInput API. The console's and the PC's are the same API. Checked on the PC against the GDK: its console and PC `GameInput.h` are byte-identical, and the Core's slot tables, interface IDs, callback signatures and errors (`abi.rs`: `IGameInput` 19 methods, `IGameInputReading` 22, `IGameInputDevice` 19, `IGameInputDispatcher` 2) match it. The PC's `System32\GameInput.dll` exports `GameInputCreate` at ordinal 1.

`GameInputCreate` (by ordinal and by name, `input::exports`, added by `title_exports`) hands out one `IGameInput` of the Core's per process (`hub.rs`), in the console's slot order. Whose GameInput stands behind it is the setting `input.gameinput`:

- `host` (default): the PC's (`host.rs`: `System32` only, and its object must answer `QueryInterface` for the console's `IGameInput`), made just before the process is confined to its sandbox, before any title code runs (`input::prepare`, called by `run`'s confine step). At low integrity it can't be made: loading `GameInput.dll` never returned, whether the title asked for it 4 s in or the Core right after confining (contained runs 16 to 22; the title's watchdog ended the runs from title code after 35 s). Made first, it answers and keeps answering once the process is confined (runs 23 and 24). The confinement still holds for everything else: writes outside the sandbox are refused as before. The hub forwards every method, and what they return (devices, readings, dispatchers, force-feedback effects, raw reports) is the PC's own, whose tables are the console's. The hub stands in front only where the console and the PC differ. A callback runs title code on one of GameInput's threads, so the Core's trampoline readies the thread first (`start::ready_thread` in the kernel: its title TLS, for a thread that started before the title ran), then calls the title's function with its own context. The guide-button and keyboard-layout callbacks, where the PC's GameInput answers `E_NOTIMPL`, become registrations of the Core's that are never called, as on a console where no such event comes; their tokens carry the top bit, and stopping or unregistering them never reaches the PC's.
- `core`: the Core's own, with no devices. No reading is found (`GAMEINPUT_E_READING_NOT_FOUND`), no device is found, callbacks are registered and never called, a dispatcher has nothing to dispatch and its wait handle is never signalled, and the clock is the performance counter in microseconds. For PCs without GameInput and for bisecting.

When the PC's GameInput isn't there, can't be created or isn't the console's API, the Core's answers instead, and the log and the overlay (the title's notes) say which answers and why (`input::status`). It never makes up a device.

Checked under Wine: the hub alone, and in front of a stand-in for the PC's GameInput that calls a reading callback from a thread of its own: the PC's clock and token come back, the title's callback gets its own context with the PC's arguments after the thread was readied, the guide-button registration is the Core's, and unregistering frees the trampoline's record.

Contained runs 23 and 24 (host) and 20 (core) both go past GameInput to the next stop, `xcrdapi.dll!DStorageGetFactory` (the console's DirectStorage), about 4 to 5 s in. Whether the PC's GameInput delivers a device's input to the confined process is not checked yet: contained runs make no input.

Still to come: the keyboard and mouse as a pad for titles that read only pads, and pause gating from the launcher.

## 16. Phase 7 as built so far: DirectStorage

The console's DirectStorage is its own API (`xcrdapi.dll`, `dstorage_xs.h`), not the PC's `dstorage.dll`: other interfaces, another request layout, and BCPack and swizzling in the request. `DStorageGetFactory` (`storage::exports`, added by `title_exports`) hands out one `IDStorageFactoryX` (X1, X2) of the Core's per process. Whose DirectStorage answers is the setting `storage.dstorage`: `core` (default), the Core's own; `host`, the PC's behind the console's interface, isn't built yet, so the Core's answers and the log and the overlay say so.

- Files open through the sandbox's path mapping (`kernel::files::read_path`), so the package is read-only and nothing outside the package and the sandbox is reached. The title's `GetHandle` gets a synchronous handle of its own.
- A request is checked by the console's rules (reserved bits, modes, the queue's source type, sizes) and fails with the console's error when it breaks one. What the Core doesn't do yet (swizzling, a source in physical pages, BCPack BC2, and BCPack at all without the format's tables) fails with `E_NOTIMPL` and is counted by name, never guessed. A destination in physical pages (titles stream textures into pages they map with no CPU access) is written through a view of those pages at an address of the Core's own (`xsemu_memory::core_view`, mapped by the kernel's physical module), which write tracking knows as another address of the same memory.
- Reads run on the Core's own I/O threads: four issuing threads take requests by queue priority and start overlapped reads on one completion port, at most 64 in flight; completion threads (every logical processor but two, at least two) finish them, inflating zlib and unpacking BCPack (BC1, BC3 to BC7, alone or after zlib) on the CPU. A destination the CPU can't write (a GPU-only resource's range among them) fails with `E_DSTORAGE_ACCESS_VIOLATION` and is counted.
- A status, a fence signal or an event fires once every request enqueued before it completed; a status carries the first failure in enqueue order since the status before it. Fences are signalled through the GPU module.
- Bytes read and written, requests in flight, latency and refusals are on the overlay, and in the log when the title stops.

Contained runs 29 to 32 go past `DStorageGetFactory`: the title opens 12 files through the Core's DirectStorage and makes no queue before the next stop, `d3d12_xs` `ID3D12Device::GetCustomHeapProperties` (slot 26), about 5 s in.

- BCPack needs the format's constant tables (77,982 bytes), which come from its decompressor, so the repository keeps none: with `storage.bcpack_tables = fetch` (the default) the Core downloads them once, on a thread of its own while the title starts (a BCPack request waits for them), checks their SHA-256 and keeps them in `%LOCALAPPDATA%\XSEmu\core`; with `off`, or without them, BCPack is refused by name. On a Ryzen 9 5900X the decoder unpacks about 25 MB/s on one thread, 207 MB/s on 8 and 461 MB/s on 24 (a request's blocks depend on the 256 before them, so one request is one thread's work); the console's hardware unpacks several GB/s, so a GPU path is the next step for streaming-heavy titles.

Still to come: BC2, a GPU path for BCPack, swizzling and a source in physical pages when a title asks for them, GPU-only destinations through the GPU module, IoRing measured against overlapped reads, and the PC's DirectStorage.

## 17. Phase 7 as built so far: audio

The console's audio is hardware the title drives through console modules: `acphal` (the APU heap with its 32-bit device addresses, SHAPE contexts and the audio coprocessor's command and message queues), `xapu` (Opus decoding and rate conversion) and `chad` (the DSP's convolution). The Core does their work in software, in `core/crates/audio`, on its own audio threads.

XMA2, the codec SHAPE decodes, comes first (`audio::xma`): packets and frames walked the way the hardware walks them, and the WMA Pro frame decoder, FFmpeg's as VIctory-NVIDIA ported it to Rust. Checked against FFmpeg's own decode of `xma2encode` output at 99 dB (mono) and 106 dB (stereo) SNR; a 512-sample frame decodes in about 14 µs.

The APU heap, SHAPE's context arrays and the audio coprocessor (`audio::heap`, `shape`, `acp`) follow the console's ABI, checked against its headers by a probe that printed only sizes, offsets and values. The heap is made once, by `ApuCreateHeap` or with the console's defaults (64 MiB cached, about 1 MiB non-cached) by the first call; both parts are committed whole and charged to the audio owner, and an APU address is the part's base plus the offset. The contexts come from the non-cached part, the coprocessor's queues from the cached part. The coprocessor runs on `audio.acp` on the console's clock, a frame of 128 samples at 48 kHz: frame-start messages, commands at the frame they ask for, notification words and completion messages. Message registration, the XMA context updates and enabling XMA contexts are carried out; every other command stops the title by name when submitted (logged with `kernel.traps = log`).

An enabled XMA context is a voice that `audio.xma` decodes from its input buffers into its ring of 256-byte blocks, as the hardware does: it stops when the ring is full ("valid write" cleared) until the title takes blocks, follows the context's loops and skips, and reports the end of its input in the context's error status. The decoder's overlap carries to the next context through an id in the overlap buffer.

`xapu` (`audio::xapu`): a connection is one kind of processing (Opus decoded, Opus decoded then converted, or float PCM converted) with its base data, the block the title puts its packets and outputs in and the only memory the decoder touches. Commands are copied when queued and carried out in order on `audio.xapu`; a result is pending until its command has run, and the result-ready event is set for a command that asks. Opus is decoded by `opus-pure`; the converter reads between neighbouring frames at a pitch that ramps toward each command's target and gives out whole outputs of the connection's size (all there is with `Flush`).

`chad` (`audio::chad`): streams that convolve blocks of float samples with an impulse response, which the title hands over already in the coprocessor's layout (windows of FFT bins, as VIctory-NVIDIA read them from a retail title's responses; a uniformly partitioned convolution undoes them exactly). Commands are processed in order on `audio.dsp`, which writes the status block the title reads a block later: the last command submitted and processed, and the result. A 24-second response costs about 0.5 ms per 1024-frame block (21 ms of audio). Computed: 512- and 1024-frame blocks, mono, or stereo with one response; a stereo response and the forward and inverse transforms give silence, counted, as their layouts aren't known.

The output (`audio::output`, setting `audio.output`): every stream the title plays goes into the Core's mixer, which folds it to stereo as it is written and reads it at 48 kHz between neighbouring frames, summing the streams with their volumes a period at a time on `audio.mix`. With `wasapi` the mix plays on the PC's default device in shared mode as 48 kHz stereo float, Windows converting it to the device's format; the device is opened before the process is confined and plays only while a stream is open. With `null` the mix is made at the same pace and dropped, so a title runs with no device. The title reaches the mixer through the Core's MMDevice API (`audio::endpoint`): its `CoCreateInstance` of `MMDeviceEnumerator` gets one render device, the Core's, whose `IAudioClient` takes a shared-mode stream in the title's own PCM or float format as a mixer stream and sets the title's event each period; other classes go to the PC's `CoCreateInstance`. A device that fails is replaced by `null` and counted; the overlay's Audio section shows the output, its streams, the seconds mixed, the underruns and the device failures.

Order, from the title's imports: what is still unresolved is `xapu` and `chad`, and the title imports no output module (its mix leaves through COM to a system endpoint). Both reference emulators that ran this title family saw SHAPE used for XMA decoding only. So the DSP came next, and the SHAPE units, flowgraphs and a Core output (`audio.output`) once a title allocates their contexts or loads a flowgraph; until then the coprocessor stops the title by name when it does.
