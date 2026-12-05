//! The telemetry contract (docs/core/ARCHITECTURE.md, section 4). Every module reports into this
//! crate, and nothing here depends on another XSEmu crate.
//!
//! - [`owner`] and [`ledger`]: every byte has an owner. Explicit allocations hold a [`ledger::Charge`];
//!   the Rust heap goes through [`alloc::TaggedAlloc`].
//! - [`ranges`]: the address ranges the Core holds, so the books can name the host's memory.
//! - [`thread`]: every host thread has a name and a [`thread::Role`].
//! - [`frames`] and [`gpu`]: frame intervals, CPU and GPU time per frame.
//! - [`sampler`]: a 4 Hz thread that turns all of it into a [`sampler::Snapshot`] with a
//!   [`verdict::Verdict`].

pub static DIAG: [std::sync::atomic::AtomicI64; 10] = [const { std::sync::atomic::AtomicI64::new(0) }; 10];

pub mod alloc;
pub mod frames;
pub mod gpu;
pub mod ledger;
pub mod owner;
pub mod ranges;
pub mod sampler;
mod sys;
pub mod thread;
pub mod verdict;

pub use ledger::{Charge, charge, charge_section};
pub use owner::{Domain, Owner};
