//! Simt [`crate::ContourKernel`] adapter over `elysian_cuda_simt::PlaneSegments`.

use elysian_cuda_simt::PlaneSegments;
use elysian_geom::{Point, TriangleMesh};

use crate::{Candidate, ContourKernel, CudaError};

pub(super) fn new_kernel() -> Result<Box<dyn ContourKernel>, CudaError> {
    Ok(Box::new(simt_kernel()?))
}

/// The SIMT contour kernel on CUDA device 0, unboxed for direct parity tests.
pub fn simt_kernel() -> Result<impl ContourKernel, CudaError> {
    Ok(SimtKernel(PlaneSegments::new(0).map_err(driver)?))
}

struct SimtKernel(PlaneSegments);

impl ContourKernel for SimtKernel {
    fn kind(&self) -> &'static str {
        crate::CudaKernel::Simt.as_str()
    }

    fn load_mesh(&mut self, mesh: &TriangleMesh) -> Result<(), CudaError> {
        let verts: Vec<f32> = mesh.vertices.iter().flat_map(|v| v.to_array()).collect();
        let idx: Vec<u32> = mesh.indices.iter().flatten().copied().collect();
        self.0.load_mesh(&verts, &idx).map_err(driver)
    }

    fn segments(
        &mut self,
        batch: &[Candidate],
        out: &mut Vec<Option<(Point, Point)>>,
    ) -> Result<(), CudaError> {
        let segs = self
            .0
            .segments(batch.iter().map(|c| (c.tri, c.z)))
            .map_err(driver)?;
        out.extend(segs.iter().map(|&[x0, y0, x1, y1, valid]| {
            (valid != 0).then(|| (Point::new(x0, y0), Point::new(x1, y1)))
        }));
        Ok(())
    }
}

fn driver(e: elysian_cuda_simt::Error) -> CudaError {
    CudaError::Driver(e.to_string())
}
