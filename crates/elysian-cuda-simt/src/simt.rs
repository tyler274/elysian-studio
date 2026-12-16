use std::sync::Arc;

use cuda_core::{CudaContext, DeviceBuffer, LaunchConfig1D};
use cuda_device::{cuda_module, kernel, launch_contract, thread, DisjointSlice};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

const BLOCK: u32 = 256;

#[cuda_module]
mod kernels {
    use super::*;

    /// `out[i] = 1` when `z[i] >= plane`.
    #[launch_contract(domain = 1, block = (256, 1, 1), requires = (z.len() >= out.len()))]
    #[kernel]
    pub fn crosses(z: &[f32], plane: f32, mut out: DisjointSlice<u32>) {
        let idx = thread::index_1d();
        let i = idx.get();
        if let Some(o) = out.get_mut(idx) {
            *o = if z[i] >= plane { 1 } else { 0 };
        }
    }

    /// For edge `(a[i], b[i])`, the f64 bits of the x where it crosses `plane`,
    /// scaled by `scale`. Exercises u32/f32/f64 inputs, f64 mul/add (FMA
    /// contraction candidates) and an i64 output.
    #[launch_contract(
        domain = 1,
        block = (256, 1, 1),
        requires = (a.len() >= out.len(), b.len() >= out.len())
    )]
    #[kernel]
    pub fn edge_cross_x(
        a: &[u32],
        b: &[u32],
        xs: &[f64],
        zs: &[f64],
        scale: f32,
        plane: f64,
        mut out: DisjointSlice<i64>,
    ) {
        let idx = thread::index_1d();
        let i = idx.get();
        if let Some(o) = out.get_mut(idx) {
            let (ia, ib) = (a[i] as usize, b[i] as usize);
            let t = (plane - zs[ia]) / (zs[ib] - zs[ia]);
            let x = xs[ia] + t * (xs[ib] - xs[ia]);
            *o = (x * scale as f64).to_bits() as i64;
        }
    }
}

/// CPU reference for [`edge_cross_x`], written exactly like the kernel.
pub fn edge_cross_x_cpu(
    a: &[u32],
    b: &[u32],
    xs: &[f64],
    zs: &[f64],
    scale: f32,
    plane: f64,
) -> Vec<i64> {
    a.iter()
        .zip(b)
        .map(|(&ia, &ib)| {
            let (ia, ib) = (ia as usize, ib as usize);
            let t = (plane - zs[ia]) / (zs[ib] - zs[ia]);
            let x = xs[ia] + t * (xs[ib] - xs[ia]);
            (x * scale as f64).to_bits() as i64
        })
        .collect()
}

/// One CUDA context plus the loaded SIMT module.
pub struct Simt {
    ctx: Arc<CudaContext>,
    module: kernels::LoadedModule,
}

impl Simt {
    pub fn new(device: usize) -> Result<Self, Error> {
        let ctx = CudaContext::new(device)?;
        let module = load_module(&ctx)?;
        Ok(Self { ctx, module })
    }

    /// Count of `z >= plane`, computed on the GPU.
    pub fn count_crossing(&self, z: &[f32], plane: f32) -> Result<u32, Error> {
        let stream = self.ctx.default_stream();
        let zd = DeviceBuffer::from_host(&stream, z)?;
        let mut out = DeviceBuffer::<u32>::zeroed(&stream, z.len())?;
        let prep = self.module.prepare_crosses(grid(z.len()))?;
        self.module.crosses(&stream, &prep, &zd, plane, &mut out)?;
        Ok(out.to_host_vec(&stream)?.iter().sum())
    }

    pub fn edge_cross_x(
        &self,
        a: &[u32],
        b: &[u32],
        xs: &[f64],
        zs: &[f64],
        scale: f32,
        plane: f64,
    ) -> Result<Vec<i64>, Error> {
        let stream = self.ctx.default_stream();
        let ad = DeviceBuffer::from_host(&stream, a)?;
        let bd = DeviceBuffer::from_host(&stream, b)?;
        let xd = DeviceBuffer::from_host(&stream, xs)?;
        let zd = DeviceBuffer::from_host(&stream, zs)?;
        let mut out = DeviceBuffer::<i64>::zeroed(&stream, a.len())?;
        let prep = self.module.prepare_edge_cross_x(grid(a.len()))?;
        self.module
            .edge_cross_x(&stream, &prep, &ad, &bd, &xd, &zd, scale, plane, &mut out)?;
        Ok(out.to_host_vec(&stream)?)
    }
}

fn grid(n: usize) -> LaunchConfig1D {
    LaunchConfig1D::new((n as u32).div_ceil(BLOCK), BLOCK, 0)
}

#[allow(unsafe_code)]
fn load_module(
    ctx: &Arc<CudaContext>,
) -> Result<kernels::LoadedModule, cuda_host::EmbeddedModuleError> {
    // SAFETY: `kernels::load` looks up the bundle named after this package
    // (`elysian-cuda-simt`) in the running executable. The only producer of
    // that bundle is the `#[cuda_module] mod kernels` above, compiled by
    // `cargo oxide` from this same source, so the embedded PTX matches the
    // typed launch signatures the loader hands back.
    unsafe { kernels::load(ctx) }
}
