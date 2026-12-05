//! DXIL out: an LLVM 3.7 module ([`module`]), its bitcode ([`bitcode`] over [`bitstream`]), what the shader declares
//! ([`entry`]), a mesh shader's outputs and calls ([`mesh`]) and the DXBC container around it ([`container`]). The container comes out unsigned;
//! [`container::sign`] gives it the validator's hash, which the runtime checks, and the tests run the validator itself.

pub mod bitcode;
mod bitstream;
pub mod container;
pub mod entry;
mod facts;
pub mod md5;
pub mod mesh;
pub mod module;
mod reads;
mod simplify;

#[cfg(test)]
pub(crate) mod tests;

pub use entry::{Class, Element, Entry, Kind, MeshInfo, Resource, Topology};
pub use module::{Attr, BinOp, BlockId, Builder, CastOp, Const, FuncId, Md, Module, Op, Pred, RmwOp, Type, TypeId, Value};
