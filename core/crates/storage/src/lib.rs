//! Storage (Phase 7), the console's DirectStorage first. A title imports
//! `xcrdapi.dll!DStorageGetFactory` and gets the Core's `IDStorageFactoryX`, whose queues read
//! from the title's package files or from memory into title memory. The console's ABI is in
//! `abi.rs`; how one request is checked and planned, and what the Core refuses by name, in
//! `request.rs`; a queue's completion order (statuses, fence signals, events) in `ledger.rs`; zlib
//! on the CPU in `inflate.rs`. The objects and the reads themselves are the Windows side, still to
//! come.

pub mod abi;
pub mod inflate;
pub mod ledger;
pub mod request;
