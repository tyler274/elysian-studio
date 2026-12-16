use std::sync::Arc;

use cuda_core::{CudaContext, CudaStream, DeviceBuffer, LaunchConfig1D};
use cuda_device::{cuda_module, kernel, launch_contract, thread, DisjointSlice};

use crate::segment::{edge_ab_crossing_bits, round, triangle_plane_segment, Segment};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

const BLOCK: u32 = 256;

#[cuda_module]
mod kernels {
    use super::*;

    /// `out[i]`: where triangle `tris[i]` of the mesh (`verts` flat xyz,
    /// `idx` flat triangle corners) crosses plane `zs[i]`.
    #[launch_contract(
        domain = 1,
        block = (256, 1, 1),
        requires = (tris.len() >= out.len(), zs.len() >= out.len())
    )]
    #[kernel]
    pub fn plane_segments(
        verts: &[f32],
        idx: &[u32],
        tris: &[u32],
        zs: &[f32],
        mut out: DisjointSlice<[i64; 5]>,
    ) {
        let tid = thread::index_1d();
        let i = tid.get();
        if let Some(o) = out.get_mut(tid) {
            let t = tris[i] as usize * 3;
            *o = triangle_plane_segment(
                vertex(verts, idx[t]),
                vertex(verts, idx[t + 1]),
                vertex(verts, idx[t + 2]),
                zs[i],
            );
        }
    }

    /// `out[i]`: unsnapped crossing bits of edge `ab[6i..6i+3]`–`ab[6i+3..6i+6]`
    /// at `zs[i]`, to catch FMA contraction the snap would hide.
    #[launch_contract(
        domain = 1,
        block = (256, 1, 1),
        requires = (ab.len() >= 6 * out.len(), zs.len() >= out.len())
    )]
    #[kernel]
    pub fn edge_crossing_bits(ab: &[f32], zs: &[f32], mut out: DisjointSlice<[u64; 2]>) {
        let tid = thread::index_1d();
        let i = tid.get();
        if let Some(o) = out.get_mut(tid) {
            let j = i * 6;
            *o = edge_ab_crossing_bits(
                [ab[j], ab[j + 1], ab[j + 2]],
                [ab[j + 3], ab[j + 4], ab[j + 5]],
                zs[i],
            );
        }
    }

    /// `out[i] = round(xs[i])`: pins device `f64::round` (ties away from
    /// zero) and the saturating cast to the host's semantics.
    #[launch_contract(domain = 1, block = (256, 1, 1), requires = (xs.len() >= out.len()))]
    #[kernel]
    pub fn round_values(xs: &[f64], mut out: DisjointSlice<i64>) {
        let tid = thread::index_1d();
        let i = tid.get();
        if let Some(o) = out.get_mut(tid) {
            *o = round(xs[i]);
        }
    }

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

fn vertex(verts: &[f32], v: u32) -> [f32; 3] {
    let j = v as usize * 3;
    [verts[j], verts[j + 1], verts[j + 2]]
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
        let prep = self.module.prepare_crosses(grid(z.len())?)?;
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
        let prep = self.module.prepare_edge_cross_x(grid(a.len())?)?;
        self.module
            .edge_cross_x(&stream, &prep, &ad, &bd, &xd, &zd, scale, plane, &mut out)?;
        Ok(out.to_host_vec(&stream)?)
    }

    /// [`round`] of every `xs` entry, computed on the GPU.
    pub fn round(&self, xs: &[f64]) -> Result<Vec<i64>, Error> {
        if xs.is_empty() {
            return Ok(Vec::new());
        }
        let stream = self.ctx.default_stream();
        let xd = DeviceBuffer::from_host(&stream, xs)?;
        let mut out = DeviceBuffer::<i64>::zeroed(&stream, xs.len())?;
        let prep = self.module.prepare_round_values(grid(xs.len())?)?;
        self.module.round_values(&stream, &prep, &xd, &mut out)?;
        Ok(out.to_host_vec(&stream)?)
    }

    /// [`edge_ab_crossing_bits`] per `(a, b, z)`, computed on the GPU.
    pub fn edge_crossing_bits(
        &self,
        edges: &[([f32; 3], [f32; 3], f32)],
    ) -> Result<Vec<[u64; 2]>, Error> {
        if edges.is_empty() {
            return Ok(Vec::new());
        }
        let ab: Vec<f32> = edges
            .iter()
            .flat_map(|(a, b, _)| a.iter().chain(b))
            .copied()
            .collect();
        let zs: Vec<f32> = edges.iter().map(|e| e.2).collect();
        let stream = self.ctx.default_stream();
        let abd = DeviceBuffer::from_host(&stream, &ab)?;
        let zd = DeviceBuffer::from_host(&stream, &zs)?;
        let mut out = DeviceBuffer::<[u64; 2]>::zeroed(&stream, edges.len())?;
        let prep = self.module.prepare_edge_crossing_bits(grid(edges.len())?)?;
        self.module
            .edge_crossing_bits(&stream, &prep, &abd, &zd, &mut out)?;
        Ok(out.to_host_vec(&stream)?)
    }
}

/// The triangle–plane contour kernel: one context, stream and module for its
/// whole life, the current mesh resident on the device, and per-batch scratch
/// buffers reused while the batch length repeats.
pub struct PlaneSegments {
    stream: Arc<CudaStream>,
    module: kernels::LoadedModule,
    verts: DeviceBuffer<f32>,
    idx: DeviceBuffer<u32>,
    tris: DeviceBuffer<u32>,
    zs: DeviceBuffer<f32>,
    out: DeviceBuffer<Segment>,
    host_tris: Vec<u32>,
    host_zs: Vec<f32>,
    host_out: Vec<Segment>,
}

impl PlaneSegments {
    pub fn new(device: usize) -> Result<Self, Error> {
        let ctx = CudaContext::new(device)?;
        let module = load_module(&ctx)?;
        let stream = ctx.default_stream();
        Ok(Self {
            verts: DeviceBuffer::from_host(&stream, &[])?,
            idx: DeviceBuffer::from_host(&stream, &[])?,
            tris: DeviceBuffer::from_host(&stream, &[])?,
            zs: DeviceBuffer::from_host(&stream, &[])?,
            out: DeviceBuffer::zeroed(&stream, 0)?,
            stream,
            module,
            host_tris: Vec::new(),
            host_zs: Vec::new(),
            host_out: Vec::new(),
        })
    }

    /// Replace the resident mesh: `verts` flat xyz, `idx` flat triangle
    /// corners (three per triangle).
    pub fn load_mesh(&mut self, verts: &[f32], idx: &[u32]) -> Result<(), Error> {
        self.verts = DeviceBuffer::from_host(&self.stream, verts)?;
        self.idx = DeviceBuffer::from_host(&self.stream, idx)?;
        Ok(())
    }

    /// One [`Segment`] per `(triangle, plane z)` candidate, in order.
    pub fn segments(
        &mut self,
        candidates: impl ExactSizeIterator<Item = (u32, f32)>,
    ) -> Result<&[Segment], Error> {
        let n = candidates.len();
        self.host_tris.clear();
        self.host_zs.clear();
        for (tri, z) in candidates {
            self.host_tris.push(tri);
            self.host_zs.push(z);
        }
        if n == 0 {
            return Ok(&[]);
        }
        let config = grid(n)?;
        // Transfers move whole buffers, so scratch is reallocated whenever
        // the batch length changes (in practice: the last, partial batch).
        if self.tris.len() != n {
            self.tris = DeviceBuffer::from_host(&self.stream, &self.host_tris)?;
            self.zs = DeviceBuffer::from_host(&self.stream, &self.host_zs)?;
            self.out = DeviceBuffer::zeroed(&self.stream, n)?;
        } else {
            self.tris.copy_from_host(&self.stream, &self.host_tris)?;
            self.zs.copy_from_host(&self.stream, &self.host_zs)?;
        }
        let prep = self.module.prepare_plane_segments(config)?;
        self.module.plane_segments(
            &self.stream,
            &prep,
            &self.verts,
            &self.idx,
            &self.tris,
            &self.zs,
            &mut self.out,
        )?;
        self.host_out.resize(n, [0; 5]);
        self.out.copy_to_host(&self.stream, &mut self.host_out)?;
        Ok(&self.host_out)
    }
}

/// One thread per element; an element count beyond the `u32` grid is an
/// error, never a truncated launch.
fn grid(n: usize) -> Result<LaunchConfig1D, Error> {
    let n = u32::try_from(n).map_err(|_| format!("{n} elements exceed one CUDA launch"))?;
    Ok(LaunchConfig1D::new(n.div_ceil(BLOCK), BLOCK, 0))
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
