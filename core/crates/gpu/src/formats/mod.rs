//! The console GPU's data formats, in pure Rust: the descriptors its shaders read
//! ([`descriptors`]), the DXGI formats as the GPU names them ([`dxgi`]) and the console's texture
//! layouts and tiling ([`xg_layout`]).

pub mod descriptors;
pub mod dxgi;
pub mod xg_layout;
