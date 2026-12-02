//! The console GPU's data formats, in pure Rust: the descriptors its shaders read
//! ([`descriptors`]) and the DXGI formats as the GPU names them ([`dxgi`]). Tiled layouts come
//! here with their tiling code.

pub mod descriptors;
pub mod dxgi;
