//! cuda-oxide SIMT kernels for Elysian Studio.
//!
//! [`segment`] is the per-candidate math, plain Rust that builds everywhere.
//! The kernels need the `cuda` feature, and then the crate must be built
//! through `cargo oxide` so the `#[cuda_module]` is compiled to device code
//! and embedded in the final binary.

pub mod segment;

#[cfg(feature = "cuda")]
mod simt;

#[cfg(feature = "cuda")]
pub use simt::*;
