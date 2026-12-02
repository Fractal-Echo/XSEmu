//! Console shader binaries to DXIL (decode, IR, passes, emitter), pipeline states, the async compile pool and the L0-L3 caches. Ray-tracing shader stages go in `src/rt/`.
//!
//! - [`binding`]: the contract between translated shaders and the gpu crate's binder (registers, `b1`'s layout, the
//!   title-memory directory). The rest of Phase 6 of docs/core/ARCHITECTURE.md fills in the crate.

pub mod binding;
