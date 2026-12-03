//! Console shader binaries to DXIL (decode, IR, passes, emitter), pipeline states, the async compile pool and the L0-L3 caches
//! (docs/core/ARCHITECTURE.md, section 7). Ray-tracing shader stages go in `src/rt/`.
//!
//! - [`binding`]: the contract between translated shaders and the gpu crate's binder (registers, `b1`'s layout, the
//!   title-memory directory).
//! - [`container`]: what a title hands to pipeline creation. A DXBC container whose `DXIL` part may carry the console
//!   compiler's index of blobs around the bitcode, among them the GFX10 machine code with its register and root layout.
//! - [`dxil`]: DXIL out. An LLVM 3.7 module and its bitcode, the shader's metadata and the unsigned container the host's
//!   validator signs.
//! - [`translate`]: GFX10 programs to DXIL, through the IR; what it can't take yet is refused by name.
//! - [`census`]: counts over a set of containers (forms, stages, wave sizes, failures), for runs on the PC that must bring
//!   back numbers and nothing else.

pub mod binding;
mod bytes;
pub mod cache;
pub mod census;
pub mod container;
pub mod dxil;
mod hash;
pub mod ir;
pub mod isa;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod translate;

use std::fmt;

/// Why a shader could not be read or translated. Titles' shaders are untrusted input: every malformed byte is an error,
/// never a panic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The bytes don't start with a DXBC header.
    NotDxbc,
    /// The bytes break the format: a size, offset or count that doesn't hold.
    Malformed(&'static str),
    /// Well formed, but a version or construct this crate doesn't read yet.
    Unsupported(&'static str),
}

impl Error {
    /// A short, stable label for counting failures (the census keys on it).
    pub fn reason(&self) -> &'static str {
        match self {
            Error::NotDxbc => "not a DXBC container",
            Error::Malformed(why) | Error::Unsupported(why) => why,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotDxbc => f.write_str("not a DXBC container"),
            Error::Malformed(why) => write!(f, "malformed shader: {why}"),
            Error::Unsupported(why) => write!(f, "unsupported shader: {why}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
