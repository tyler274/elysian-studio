//! cuda-oxide SIMT kernels for Elysian Studio.
//!
//! Empty unless the `cuda` feature is on. With it, the crate must be built
//! through `cargo oxide` so the `#[cuda_module]` below is compiled to device
//! code and embedded in the final binary.

#[cfg(feature = "cuda")]
mod simt;

#[cfg(feature = "cuda")]
pub use simt::*;
