# `core/crates/memory/`

The console address space: reserved regions, page protections and write tracking.

The map of this crate: what each file owns and where its tests are. A PR that adds, moves or removes
a path in this crate updates this file. The Core's rules and how to build and test it are in the
root [AGENTS.md](../../../AGENTS.md).

## Owns

The console address space. Now: page protections and page spans (`protect.rs`), the console's page protections split into the host's and a coherency class (`console.rs`), the console profile, `console.profile` (Series S by default, or Series X): its title memory and GPU-optimal share, which the kernel's `xmem.rs` budgets and reports, its OEM `ConsoleMode` (`registry.rs`), and the names the DXGI adapter and the protocol's `hello` give it (`profile.rs`), `Region`: address space reserved at an exact address, anywhere, or anywhere below an address, committed and protected by page, its committed bytes charged to an owner, optionally watched for writes (`region.rs`, Windows), title memory backed by pagefile sections: which section and offset each view of title addresses maps, the runs under a range and whether they are one section in order, for the GPU to open one heap per section (`sections.rs`, plain Rust), write tracking by reader: per-64 KiB units with their coherency class and interned reader sets, turning written pages into per-mirror update ranges (`tracking.rs`), write tracking for title memory the OS's write watch can't see (section views): ranges a consumer arms turn read-only, a vectored handler takes each page's first write and gives it its access back, `take_written` hands the written pages over and arms them again, a page the OS won't make read-only (held open by the GPU driver as a heap) is watched by a digest of its bytes instead, `writing` for the Core's kernel-mode writes, `replaced` when xmem maps or unmaps a view, `mapped`/`unmapped` for which memory each view holds, so every other address of a watched memory is armed as a shadow and a write through any of them is seen at each watched one, its cost in `STATS` (`watch.rs`; the state machine plain Rust, the handler Windows). Remapping physical pages for the GPU's page pools: batches that alias the 64 KiB pages mapped at one run of title addresses at another, map one page many times or unmap, all or nothing, with errors by name and their cost in `STATS`; the kernel installs the implementation when a title starts (`pages.rs`, plain Rust). Phase 4 still to come: VRAM budget, pools

## Tests

beside each file (`pages.rs`: each kind of source; the remaps themselves are tested in the kernel's `xmem.rs`); `lib.rs` (OS write watch into the tracker, Windows); `watch.rs` (the state machine on a fake OS, aliases of one memory and pages the OS won't protect included, and on Windows the fault path on a section view from two threads, a `ReadFile` into an armed page, faults handed on, guard pages)
