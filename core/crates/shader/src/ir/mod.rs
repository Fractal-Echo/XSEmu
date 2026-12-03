//! The translator's intermediate form of a native program: its reachable instructions in basic blocks with explicit
//! control flow ([`cfg`]), and what each instruction reads and writes in the register files ([`effects`]). The DXIL
//! emitter walks this form; the census uses it to count what a program needs.
//!
//! Control flow on GFX10 is always wave-uniform: a branch tests SCC, VCCZ or EXECZ, and per-lane divergence is the EXEC
//! mask, which is data. So the blocks here are the host's blocks too, and every branch the host takes is uniform across
//! the lanes of one console wave.

pub mod cfg;
pub mod effects;
pub mod halves;
pub mod sources;

pub use cfg::{Block, BlockId, Cond, Program, Term};
pub use effects::{Effects, Reg};
