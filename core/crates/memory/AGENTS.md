# `core/crates/memory/`

The console address space: reserved regions, page protections and write tracking.

The map of this crate: what each file owns and where its tests are. A PR that adds, moves or removes
a path in this crate updates this file. The Core's rules and how to build and test it are in the
root [AGENTS.md](../../../AGENTS.md).

## Owns

The console address space. Now: page protections and page spans (`protect.rs`), the console's page protections split into the host's and a coherency class (`console.rs`), `Region`: address space reserved at an exact address, anywhere, or anywhere below an address, committed and protected by page, its committed bytes charged to an owner, optionally watched for writes (`region.rs`, Windows), title memory backed by pagefile sections: which section and offset each view of title addresses maps, the runs under a range and whether they are one section in order, for the GPU to open one heap per section (`sections.rs`, plain Rust), write tracking by reader: per-64 KiB units with their coherency class and interned reader sets, turning written pages into per-mirror update ranges (`tracking.rs`). Phase 4 still to come: VRAM budget, pools

## Tests

beside each file; `lib.rs` (OS write watch into the tracker, Windows)
