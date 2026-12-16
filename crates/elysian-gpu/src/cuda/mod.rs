//! cutile-rs Tile kernels (feature `cuda`). Fully safe: no `unsafe` here.
//!
//! Tile kernels are JIT-compiled by `tileiras` at first launch, so this module
//! builds with plain `cargo`; only the SIMT crate needs `cargo oxide`.

use std::sync::Arc;

use cutile::prelude::*;

pub use cutile::error::Error as TileError;

/// Tile width. Inputs need not be a multiple; the last tile is partial.
const B: usize = 128;

#[cutile::module]
mod kernel {
    use cutile::core::*;

    #[cutile::entry()]
    fn crosses<const B: i32>(
        out: &mut Tensor<f32, { [B] }>,
        z: &Tensor<f32, { [-1] }>,
        plane: f32,
    ) {
        let tz: Tile<f32, { [B] }> = z.load_like(out);
        let tp: Tile<f32, { [B] }> = plane.broadcast(const_shape![B]);
        let one: Tile<f32, { [B] }> = constant(1.0f32, const_shape![B]);
        let zero: Tile<f32, { [B] }> = constant(0.0f32, const_shape![B]);
        out.store(select(ge_tile(tz, tp), one, zero));
    }

    /// Same math as `elysian_cuda_simt::edge_cross_x_cpu`, over endpoints
    /// already gathered on the host (`xa[i] = xs[a[i]]`, ...).
    #[cutile::entry()]
    fn edge_cross_x<const B: i32>(
        out: &mut Tensor<i64, { [B] }>,
        xa: &Tensor<f64, { [-1] }>,
        xb: &Tensor<f64, { [-1] }>,
        za: &Tensor<f64, { [-1] }>,
        zb: &Tensor<f64, { [-1] }>,
        scale: f32,
        plane: f64,
    ) {
        let xa: Tile<f64, { [B] }> = xa.load_like(out);
        let xb: Tile<f64, { [B] }> = xb.load_like(out);
        let za: Tile<f64, { [B] }> = za.load_like(out);
        let zb: Tile<f64, { [B] }> = zb.load_like(out);
        let p: Tile<f64, { [B] }> = plane.broadcast(const_shape![B]);
        let s32: Tile<f32, { [B] }> = scale.broadcast(const_shape![B]);
        let s: Tile<f64, { [B] }> = convert_tile(s32);
        let t: Tile<f64, { [B] }> = (p - za) / (zb - za);
        let x: Tile<f64, { [B] }> = xa + t * (xb - xa);
        let bits: Tile<i64, { [B] }> = bitcast(x * s);
        out.store(bits);
    }
}

fn upload<T: DType>(v: Vec<T>) -> impl DeviceOp<Output = Tensor<T>> {
    api::copy_host_vec_to_device(&Arc::new(v))
}

/// Count of `z >= plane` via the Tile kernel.
pub fn tile_count_crossing(z: &[f32], plane: f32) -> Result<u32, TileError> {
    let out = api::zeros::<f32>(&[z.len()]).partition([B]);
    let (out, _z, _p) = kernel::crosses(out, upload(z.to_vec()), plane).sync()?;
    let host: Vec<f32> = out.unpartition().to_host_vec().sync()?;
    Ok(host.iter().map(|&v| v as u32).sum())
}

/// Tile twin of `elysian_cuda_simt::Simt::edge_cross_x`. The host gathers
/// endpoints because cutile's index gather is `unsafe` at this revision.
pub fn tile_edge_cross_x(
    a: &[u32],
    b: &[u32],
    xs: &[f64],
    zs: &[f64],
    scale: f32,
    plane: f64,
) -> Result<Vec<i64>, TileError> {
    let gather =
        |src: &[f64], idx: &[u32]| idx.iter().map(|&i| src[i as usize]).collect::<Vec<_>>();
    let out = api::zeros::<i64>(&[a.len()]).partition([B]);
    let (out, ..) = kernel::edge_cross_x(
        out,
        upload(gather(xs, a)),
        upload(gather(xs, b)),
        upload(gather(zs, a)),
        upload(gather(zs, b)),
        scale,
        plane,
    )
    .sync()?;
    Ok(out.unpartition().to_host_vec().sync()?)
}

mod simt;
mod tile;
pub use tile::tile_kernel;

pub use simt::simt_kernel;

/// The requested contour kernel on CUDA device 0. Never substitutes another.
pub(crate) fn new_kernel(
    kind: crate::CudaKernel,
) -> Result<Box<dyn crate::ContourKernel>, crate::CudaError> {
    match kind {
        crate::CudaKernel::Simt => simt::new_kernel(),
        crate::CudaKernel::Tile => tile::new_kernel(),
    }
}
