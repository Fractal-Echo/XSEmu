# `core/crates/storage/`

The console's DirectStorage (`xcrdapi`): its ABI, requests, queue order and zlib; the objects and reads to come.

The map of this crate: what each file owns and where its tests are. A PR that adds, moves or removes
a path in this crate updates this file. The Core's rules and how to build and test it are in the
root [AGENTS.md](../../../AGENTS.md).

## Owns

Phase 7, the console's DirectStorage first (`xcrdapi.dll`, its own API, not the PC's `dstorage.dll`). The console's ABI as values: the interface IDs, each interface's methods in slot order with the extended interfaces continuing their bases' slots, the queue description, queue info, request, error record and stats structures with their sizes and offsets, the request options' bit fields, the BCPack and swizzle modes, and the errors (`abi.rs`). One request checked by the console's rules and planned (a file or memory source, copied or inflated from zlib), and what the Core doesn't do yet (BCPack, swizzling, physical pages) refused by name with `E_NOTIMPL` and counted by kind (`request.rs`). A queue's completion order: requests complete in any order, a status, fence signal or event fires once submitted and every request before it completed, a status takes the first failure in enqueue order since the status before it, requests cancelled before a submit complete as successes (`ledger.rs`). zlib (RFC 1950) inflated on the CPU straight into the destination, with the console's errors (`inflate.rs`). Still to come: the factory, file, queue and status-array objects, `DStorageGetFactory`, the reads on the Core's own I/O threads, `storage.dstorage`, the telemetry on the overlay

## Tests

beside each file
