//! Backend-neutral host side of the CUDA contour pass.
//!
//! A [`ContourKernel`] answers one question per candidate: where does
//! triangle `t` cross plane `z`, exactly as
//! [`elysian_slicer::triangle_plane_segment`] computes it. This module owns
//! everything else: culling triangles by Z range (same inclusive pad as the
//! CPU slicer), bounded candidate batches, restoring triangle order per layer,
//! loop stitching and the CPU union. It builds without CUDA so its tests run
//! everywhere against [`CpuReferenceKernel`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use elysian_geom::{union_polygons, Point, TriangleMesh};
use elysian_slicer::{loops_from_segments, triangle_plane_segment, PlaneContours, SlicerError};
use rayon::prelude::*;

/// Which CUDA Rust implementation of the contour kernel to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CudaKernel {
    /// cuda-oxide SIMT: one thread per (triangle, layer) candidate.
    Simt,
    /// cutile-rs Tile: masked vectors of candidates.
    Tile,
}

impl CudaKernel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Simt => "cuda-simt",
            Self::Tile => "cuda-tile",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Simt => "CUDA SIMT",
            Self::Tile => "CUDA Tile",
        }
    }
}

impl std::fmt::Display for CudaKernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the caller asked for. Kept apart from [`crate::SliceBackend`], which
/// records what actually ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SliceRequest {
    /// Existing behavior: Vulkan when available, else CPU.
    #[default]
    Default,
    Cpu,
    /// Vulkan compute, no fallback.
    Vulkan,
    /// One CUDA kernel, no fallback.
    Cuda(CudaKernel),
}

impl SliceRequest {
    /// Parse a `--cuda[=simt|tile]` value. Bare `--cuda` (`None`) means SIMT.
    pub fn parse_cuda(value: Option<&str>) -> Result<Self, String> {
        match value.map(str::to_ascii_lowercase).as_deref() {
            None | Some("simt") => Ok(Self::Cuda(CudaKernel::Simt)),
            Some("tile") => Ok(Self::Cuda(CudaKernel::Tile)),
            Some(other) => Err(format!(
                "unknown --cuda kernel '{other}' (expected simt or tile)"
            )),
        }
    }

    pub fn cuda_kernel(self) -> Option<CudaKernel> {
        match self {
            Self::Cuda(k) => Some(k),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum CudaError {
    #[error(
        "this build has no CUDA support; rebuild with `--features cuda` via scripts/cuda-env.sh"
    )]
    NotBuilt,
    #[error("{0}")]
    Driver(String),
    #[error("kernel returned {got} results for {expected} candidates")]
    ResultCount { expected: usize, got: usize },
}

/// One triangle crossing one plane: the triangle index and the plane height
/// as the CPU slicer sees it (`f32`, widened to `f64` inside the kernel).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Candidate {
    pub tri: u32,
    pub z: f32,
}

/// Device side of the contour pass. Implementations must return exactly one
/// entry per candidate, in candidate order, equal to
/// `triangle_plane_segment(a, b, c, z)` for that triangle.
pub trait ContourKernel {
    fn kind(&self) -> &'static str;
    /// Upload `mesh` once; later [`Self::segments`] calls index into it.
    fn load_mesh(&mut self, mesh: &TriangleMesh) -> Result<(), CudaError>;
    fn segments(
        &mut self,
        batch: &[Candidate],
        out: &mut Vec<Option<(Point, Point)>>,
    ) -> Result<(), CudaError>;
}

/// The CPU oracle behind the [`ContourKernel`] interface. Used to test the
/// host orchestration and as the parity reference in hardware tests.
#[derive(Default)]
pub struct CpuReferenceKernel {
    mesh: TriangleMesh,
}

impl ContourKernel for CpuReferenceKernel {
    fn kind(&self) -> &'static str {
        "cpu-reference"
    }

    fn load_mesh(&mut self, mesh: &TriangleMesh) -> Result<(), CudaError> {
        self.mesh = mesh.clone();
        Ok(())
    }

    fn segments(
        &mut self,
        batch: &[Candidate],
        out: &mut Vec<Option<(Point, Point)>>,
    ) -> Result<(), CudaError> {
        out.extend(batch.iter().map(|c| {
            let [a, b, c3] = self.mesh.triangle(self.mesh.indices[c.tri as usize]);
            triangle_plane_segment(a, b, c3, c.z)
        }));
        Ok(())
    }
}

/// Same inclusive pad as the CPU slicer's Z-overlap cull.
const CULL_EPS: f32 = 1e-5;
/// Default cap on candidates per kernel launch (bounded scratch buffers).
pub const DEFAULT_BATCH: usize = 1 << 20;

/// Wall-clock split of one job, accumulated across meshes.
#[derive(Debug, Clone, Copy, Default)]
pub struct JobStats {
    pub init: Duration,
    pub mesh_upload: Duration,
    /// Kernel launches including host↔device transfers of each batch.
    pub kernel: Duration,
    pub host_cull: Duration,
    pub host_stitch: Duration,
    pub meshes: usize,
    pub batches: usize,
    pub candidates: usize,
}

/// One explicitly requested CUDA kernel plus its context and buffers, reused
/// across every mesh, object and plate of a slice job, in order.
pub struct CudaContourJob {
    name: &'static str,
    kernel: Box<dyn ContourKernel>,
    batch: usize,
    pub stats: JobStats,
}

impl CudaContourJob {
    /// Create the requested CUDA kernel. Never substitutes another backend.
    pub fn new(kind: CudaKernel) -> Result<Self, CudaError> {
        let t = Instant::now();
        let kernel = new_cuda_kernel(kind)?;
        let mut job = Self::with_kernel(kind.as_str(), kernel);
        job.stats.init = t.elapsed();
        Ok(job)
    }

    pub fn with_kernel(name: &'static str, kernel: Box<dyn ContourKernel>) -> Self {
        Self {
            name,
            kernel,
            batch: DEFAULT_BATCH,
            stats: JobStats::default(),
        }
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn with_batch(mut self, batch: usize) -> Self {
        self.batch = batch.max(1);
        self
    }

    /// Contours for every `zs` entry, in order. Matches
    /// [`elysian_slicer::cpu_plane_contours`] exactly when the kernel honors
    /// its contract.
    pub fn plane_contours(
        &mut self,
        mesh: &TriangleMesh,
        zs: &[f64],
        cancel: Option<&AtomicBool>,
    ) -> Result<PlaneContours, SlicerError> {
        let name = self.name;
        let err = move |e: CudaError| SlicerError::ContourBackend(format!("{name}: {e}"));
        let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
        if cancelled() {
            return Err(SlicerError::Cancelled);
        }
        self.stats.meshes += 1;
        let mut segs: Vec<Vec<(Point, Point)>> = vec![Vec::new(); zs.len()];
        if !mesh.indices.is_empty() && !zs.is_empty() {
            let t = Instant::now();
            self.kernel.load_mesh(mesh).map_err(err)?;
            self.stats.mesh_upload += t.elapsed();
            let t = Instant::now();
            let per_layer = cull(mesh, zs);
            self.stats.host_cull += t.elapsed();

            let mut batch: Vec<Candidate> = Vec::with_capacity(self.batch.min(1 << 16));
            let mut owner: Vec<usize> = Vec::with_capacity(batch.capacity());
            let mut out = Vec::with_capacity(batch.capacity());
            for (layer, tris) in per_layer.iter().enumerate() {
                let z = zs[layer] as f32;
                for &tri in tris {
                    batch.push(Candidate { tri, z });
                    owner.push(layer);
                    if batch.len() == self.batch {
                        if cancelled() {
                            return Err(SlicerError::Cancelled);
                        }
                        self.flush(&mut batch, &mut owner, &mut out, &mut segs)
                            .map_err(err)?;
                    }
                }
            }
            if !batch.is_empty() {
                if cancelled() {
                    return Err(SlicerError::Cancelled);
                }
                self.flush(&mut batch, &mut owner, &mut out, &mut segs)
                    .map_err(err)?;
            }
        }
        if cancelled() {
            return Err(SlicerError::Cancelled);
        }
        let t = Instant::now();
        let layers = segs
            .par_iter()
            .map(|s| union_polygons(&loops_from_segments(s)))
            .collect();
        self.stats.host_stitch += t.elapsed();
        Ok(layers)
    }

    fn flush(
        &mut self,
        batch: &mut Vec<Candidate>,
        owner: &mut Vec<usize>,
        out: &mut Vec<Option<(Point, Point)>>,
        segs: &mut [Vec<(Point, Point)>],
    ) -> Result<(), CudaError> {
        out.clear();
        let t = Instant::now();
        self.kernel.segments(batch, out)?;
        self.stats.kernel += t.elapsed();
        if out.len() != batch.len() {
            return Err(CudaError::ResultCount {
                expected: batch.len(),
                got: out.len(),
            });
        }
        self.stats.batches += 1;
        self.stats.candidates += batch.len();
        for (&layer, hit) in owner.iter().zip(out.iter()) {
            if let Some((p0, p1)) = *hit {
                if p0 != p1 {
                    segs[layer].push((p0, p1));
                }
            }
        }
        batch.clear();
        owner.clear();
        Ok(())
    }
}

/// Triangles overlapping each plane, in triangle order, via a Z sweep so the
/// work is proportional to candidates rather than triangles × layers.
fn cull(mesh: &TriangleMesh, zs: &[f64]) -> Vec<Vec<u32>> {
    let ranges: Vec<(f32, f32)> = mesh
        .indices
        .iter()
        .map(|&idx| {
            let [a, b, c] = mesh.triangle(idx);
            (a.z.min(b.z).min(c.z), a.z.max(b.z).max(c.z))
        })
        .collect();
    let mut by_min: Vec<u32> = (0..ranges.len() as u32).collect();
    by_min.sort_by(|&a, &b| ranges[a as usize].0.total_cmp(&ranges[b as usize].0));
    let mut layer_order: Vec<usize> = (0..zs.len()).collect();
    layer_order.sort_by(|&a, &b| (zs[a] as f32).total_cmp(&(zs[b] as f32)));

    let mut out = vec![Vec::new(); zs.len()];
    let mut active: Vec<u32> = Vec::new();
    let mut next = 0;
    for layer in layer_order {
        let z = zs[layer] as f32;
        while next < by_min.len() && ranges[by_min[next] as usize].0 - CULL_EPS <= z {
            active.push(by_min[next]);
            next += 1;
        }
        // Planes ascend, so a triangle that ended below this one never returns.
        active.retain(|&t| ranges[t as usize].1 + CULL_EPS >= z);
        let mut hits = active.clone();
        hits.sort_unstable();
        out[layer] = hits;
    }
    out
}

#[cfg(feature = "cuda")]
fn new_cuda_kernel(kind: CudaKernel) -> Result<Box<dyn ContourKernel>, CudaError> {
    crate::cuda::new_kernel(kind)
}

#[cfg(not(feature = "cuda"))]
fn new_cuda_kernel(_kind: CudaKernel) -> Result<Box<dyn ContourKernel>, CudaError> {
    Err(CudaError::NotBuilt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use elysian_slicer::cpu_plane_contours;
    use glam::Vec3;

    fn reference_job(batch: usize) -> CudaContourJob {
        CudaContourJob::with_kernel("cpu-reference", Box::<CpuReferenceKernel>::default())
            .with_batch(batch)
    }

    fn sloped_mesh() -> TriangleMesh {
        // Tetrahedron with a vertex exactly on a plane and an edge in another.
        TriangleMesh {
            vertices: vec![
                Vec3::new(0.0, 0.0, 0.0),
                Vec3::new(10.0, 0.0, 0.0),
                Vec3::new(0.0, 10.0, 0.0),
                Vec3::new(3.3, 3.1, 7.7),
            ],
            indices: vec![[0, 2, 1], [0, 1, 3], [1, 2, 3], [2, 0, 3]],
        }
    }

    fn fixtures() -> Vec<(&'static str, TriangleMesh)> {
        vec![
            ("cube", TriangleMesh::cube(20.0)),
            ("sloped", sloped_mesh()),
            ("bridge", TriangleMesh::bridge_beam(5.0, 8.0, 6.0, 2.0)),
            ("tab", TriangleMesh::cube_with_tab(10.0, 3.0, 2.0, 2.0, 4.0)),
        ]
    }

    #[test]
    fn reference_kernel_matches_cpu_contours_bit_exact() {
        // Planes on vertices, on coplanar faces, between layers, and outside.
        let zs = [
            -1.0, 0.0, 0.1, 2.0, 4.0, 6.0, 7.7, 8.0, 9.95, 10.0, 19.9, 20.0, 25.0,
        ];
        for (name, mesh) in fixtures() {
            for batch in [1, 3, 7, DEFAULT_BATCH] {
                let got = reference_job(batch)
                    .plane_contours(&mesh, &zs, None)
                    .unwrap();
                let want = cpu_plane_contours(&mesh, &zs, None).unwrap();
                assert_eq!(got, want, "{name} batch={batch}");
            }
        }
    }

    #[test]
    fn unsorted_planes_keep_caller_order() {
        let mesh = sloped_mesh();
        let zs = [5.0, 0.5, 3.0, 0.5, 7.0];
        let got = reference_job(2).plane_contours(&mesh, &zs, None).unwrap();
        assert_eq!(got, cpu_plane_contours(&mesh, &zs, None).unwrap());
    }

    #[test]
    fn empty_mesh_and_empty_layers_keep_one_entry_per_z() {
        let got = reference_job(4)
            .plane_contours(&TriangleMesh::default(), &[1.0, 2.0], None)
            .unwrap();
        assert_eq!(got.len(), 2);
        let got = reference_job(4)
            .plane_contours(&TriangleMesh::cube(5.0), &[], None)
            .unwrap();
        assert!(got.is_empty());
    }

    #[test]
    fn batches_are_bounded() {
        let mesh = TriangleMesh::cube(20.0);
        let zs: Vec<f64> = (1..100).map(|i| i as f64 * 0.2).collect();
        let mut job = reference_job(5);
        job.plane_contours(&mesh, &zs, None).unwrap();
        assert!(job.stats.batches >= job.stats.candidates / 5);
        assert!(job.stats.candidates > 0);
    }

    #[test]
    fn cancel_stops_job() {
        let cancel = AtomicBool::new(true);
        let err = reference_job(4)
            .plane_contours(&TriangleMesh::cube(5.0), &[1.0], Some(&cancel))
            .unwrap_err();
        assert!(matches!(err, SlicerError::Cancelled));
    }

    struct ShortKernel;
    impl ContourKernel for ShortKernel {
        fn kind(&self) -> &'static str {
            "short"
        }
        fn load_mesh(&mut self, _: &TriangleMesh) -> Result<(), CudaError> {
            Ok(())
        }
        fn segments(
            &mut self,
            batch: &[Candidate],
            out: &mut Vec<Option<(Point, Point)>>,
        ) -> Result<(), CudaError> {
            out.extend(std::iter::repeat_n(None, batch.len().saturating_sub(1)));
            Ok(())
        }
    }

    #[test]
    fn short_kernel_output_is_a_backend_error() {
        let err = CudaContourJob::with_kernel("short", Box::new(ShortKernel))
            .plane_contours(&TriangleMesh::cube(5.0), &[1.0], None)
            .unwrap_err();
        assert!(
            matches!(err, SlicerError::ContourBackend(ref m) if m.contains("short")),
            "{err}"
        );
    }

    #[test]
    fn cuda_request_parsing() {
        assert_eq!(
            SliceRequest::parse_cuda(None),
            Ok(SliceRequest::Cuda(CudaKernel::Simt))
        );
        assert_eq!(
            SliceRequest::parse_cuda(Some("Tile")),
            Ok(SliceRequest::Cuda(CudaKernel::Tile))
        );
        assert!(SliceRequest::parse_cuda(Some("vulkan")).is_err());
    }

    #[cfg(not(feature = "cuda"))]
    #[test]
    fn cuda_request_without_feature_explains_itself() {
        for k in [CudaKernel::Simt, CudaKernel::Tile] {
            assert!(matches!(CudaContourJob::new(k), Err(CudaError::NotBuilt)));
        }
    }
}
