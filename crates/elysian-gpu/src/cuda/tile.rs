//! Tile [`crate::ContourKernel`]: `elysian_slicer::triangle_plane_segment`
//! over masked vectors of [`LANES`] candidates.
//!
//! cutile's index gather is `unsafe` at this revision, so the host gathers
//! each candidate's triangle into one structure-of-arrays tensor and the
//! kernel only does the math. Every branch of the CPU code is a lane mask and
//! `select`; each candidate owns one output slot, so there are no atomics.

use std::sync::Arc;

use cutile::prelude::*;
use elysian_geom::{Point, TriangleMesh};
use glam::Vec3;

use crate::{Candidate, ContourKernel, CudaError};

/// Candidates per tile block.
const LANES: usize = 128;
/// Rows of the input tensor: `ax ay az bx by bz cx cy cz z`.
const ROWS: usize = 10;
/// Batches are padded to this many lanes. cutile specializes kernels on the
/// power-of-two divisibility of tensor extents (capped at 16), so a fixed
/// multiple keeps every batch on the one kernel the warm-up compiled.
const PAD: usize = 16;
/// Largest |coordinate| in mm whose scaled value stays exact in the device's
/// f64 → i64 conversion and in the snap's `± 16`. The CPU's `as i64` would
/// saturate instead; a mesh this far out is rejected, never clamped.
const MAX_ABS_MM: f32 = 1.0e12;

#[cutile::module]
mod contour {
    use cutile::core::*;

    /// `snap(scale(mm))` from `elysian_slicer::slice_plane`: round half away
    /// from zero (`f64::round`), then to the nearest multiple of 32 with ties
    /// away from zero via truncating division.
    fn snap<const B: i32>(mm: Tile<f64, { [B] }>) -> Tile<i64, { [B] }> {
        let mega: Tile<f64, { [B] }> = constant(1.0e6f64, mm.shape());
        let scaled: Tile<f64, { [B] }> = mm * mega;
        // Exact: |scaled| < 2^62 (host-checked) and `scaled - trunc(scaled)`
        // is representable.
        let whole: Tile<i64, { [B] }> = ftoi(scaled, rounding::NearestIntToZero);
        let back: Tile<f64, { [B] }> = itof(whole, rounding::NearestEven);
        let frac: Tile<f64, { [B] }> = scaled - back;
        let one: Tile<i64, { [B] }> = constant(1i64, mm.shape());
        let zero: Tile<i64, { [B] }> = constant(0i64, mm.shape());
        let pos_half: Tile<f64, { [B] }> = constant(0.5f64, mm.shape());
        let neg_half: Tile<f64, { [B] }> = constant(-0.5f64, mm.shape());
        let is_up: Tile<bool, { [B] }> = ge_tile(frac, pos_half);
        let is_down: Tile<bool, { [B] }> = le_tile(frac, neg_half);
        let up: Tile<i64, { [B] }> = select(is_up, one, zero);
        let down: Tile<i64, { [B] }> = select(is_down, one, zero);
        let v: Tile<i64, { [B] }> = whole + up - down;
        let plus: Tile<i64, { [B] }> = constant(16i64, mm.shape());
        let minus: Tile<i64, { [B] }> = constant(-16i64, mm.shape());
        let nonneg: Tile<bool, { [B] }> = ge_tile(v, zero);
        let half: Tile<i64, { [B] }> = select(nonneg, plus, minus);
        let grid: Tile<i64, { [B] }> = constant(32i64, mm.shape());
        let biased: Tile<i64, { [B] }> = v + half;
        let cells: Tile<i64, { [B] }> = biased / grid;
        cells * grid
    }

    /// One `push_edge_hit(p, q)`: up to two hits, `(m1, p)` then `(m2, h2)`.
    fn edge_hits<const B: i32>(
        px: Tile<f64, { [B] }>,
        py: Tile<f64, { [B] }>,
        pz: Tile<f64, { [B] }>,
        qx: Tile<f64, { [B] }>,
        qy: Tile<f64, { [B] }>,
        qz: Tile<f64, { [B] }>,
        z: Tile<f64, { [B] }>,
    ) -> (
        Tile<bool, { [B] }>,
        Tile<i64, { [B] }>,
        Tile<i64, { [B] }>,
        Tile<bool, { [B] }>,
        Tile<i64, { [B] }>,
        Tile<i64, { [B] }>,
    ) {
        let eps: Tile<f64, { [B] }> = constant(1.0e-9f64, z.shape());
        let dp: Tile<f64, { [B] }> = pz - z;
        let dq: Tile<f64, { [B] }> = qz - z;
        let adp: Tile<f64, { [B] }> = absf(dp);
        let adq: Tile<f64, { [B] }> = absf(dq);
        let on_p: Tile<bool, { [B] }> = le_tile(adp, eps);
        let on_q: Tile<bool, { [B] }> = le_tile(adq, eps);
        let fzero: Tile<f64, { [B] }> = constant(0.0f64, z.shape());
        let prod: Tile<f64, { [B] }> = dp * dq;
        let crosses: Tile<bool, { [B] }> = lt_tile(prod, fzero);
        let den: Tile<f64, { [B] }> = dp - dq;
        let t: Tile<f64, { [B] }> = dp / den;
        let ex: Tile<f64, { [B] }> = qx - px;
        let ey: Tile<f64, { [B] }> = qy - py;
        let ox: Tile<f64, { [B] }> = ex * t;
        let oy: Tile<f64, { [B] }> = ey * t;
        let ix: Tile<f64, { [B] }> = px + ox;
        let iy: Tile<f64, { [B] }> = py + oy;
        let off_p: Tile<bool, { [B] }> = gt_tile(adp, eps);
        let cross_only: Tile<bool, { [B] }> = off_p & crosses;
        let m2: Tile<bool, { [B] }> = on_q | cross_only;
        let spx: Tile<i64, { [B] }> = snap(px);
        let spy: Tile<i64, { [B] }> = snap(py);
        let sqx: Tile<i64, { [B] }> = snap(qx);
        let sqy: Tile<i64, { [B] }> = snap(qy);
        let six: Tile<i64, { [B] }> = snap(ix);
        let siy: Tile<i64, { [B] }> = snap(iy);
        let x2: Tile<i64, { [B] }> = select(on_q, sqx, six);
        let y2: Tile<i64, { [B] }> = select(on_q, sqy, siy);
        (on_p, spx, spy, m2, x2, y2)
    }

    /// Folds hit `(hit, hx, hy)` into the first two entries of the
    /// consecutive-deduplicated hit list. Every earlier hit equals the first,
    /// so "differs from the previous hit" is "differs from the first".
    /// `acc_h0`/`acc_h1` are 0/1 flags: bool constant tiles miscompile here
    /// (`constant(false)` reads as set), so masks only come from comparisons.
    #[allow(clippy::too_many_arguments)]
    fn push<const B: i32>(
        acc_h0: Tile<i64, { [B] }>,
        acc_x0: Tile<i64, { [B] }>,
        acc_y0: Tile<i64, { [B] }>,
        acc_h1: Tile<i64, { [B] }>,
        acc_x1: Tile<i64, { [B] }>,
        acc_y1: Tile<i64, { [B] }>,
        hit: Tile<bool, { [B] }>,
        hx: Tile<i64, { [B] }>,
        hy: Tile<i64, { [B] }>,
    ) -> (
        Tile<i64, { [B] }>,
        Tile<i64, { [B] }>,
        Tile<i64, { [B] }>,
        Tile<i64, { [B] }>,
        Tile<i64, { [B] }>,
        Tile<i64, { [B] }>,
    ) {
        let ps_zero: Tile<i64, { [B] }> = constant(0i64, hx.shape());
        let ps_one: Tile<i64, { [B] }> = constant(1i64, hx.shape());
        let has0: Tile<bool, { [B] }> = ne_tile(acc_h0, ps_zero);
        let no0: Tile<bool, { [B] }> = eq_tile(acc_h0, ps_zero);
        let no1: Tile<bool, { [B] }> = eq_tile(acc_h1, ps_zero);
        let dx: Tile<bool, { [B] }> = ne_tile(hx, acc_x0);
        let dy: Tile<bool, { [B] }> = ne_tile(hy, acc_y0);
        let differs: Tile<bool, { [B] }> = dx | dy;
        let hit_has0: Tile<bool, { [B] }> = hit & has0;
        let hit_has0_no1: Tile<bool, { [B] }> = hit_has0 & no1;
        let set1: Tile<bool, { [B] }> = hit_has0_no1 & differs;
        let set0: Tile<bool, { [B] }> = hit & no0;
        let n_h0: Tile<i64, { [B] }> = select(set0, ps_one, acc_h0);
        let n_x0: Tile<i64, { [B] }> = select(set0, hx, acc_x0);
        let n_y0: Tile<i64, { [B] }> = select(set0, hy, acc_y0);
        let n_h1: Tile<i64, { [B] }> = select(set1, ps_one, acc_h1);
        let n_x1: Tile<i64, { [B] }> = select(set1, hx, acc_x1);
        let n_y1: Tile<i64, { [B] }> = select(set1, hy, acc_y1);
        (n_h0, n_x0, n_y0, n_h1, n_x1, n_y1)
    }

    #[cutile::entry()]
    fn segments<const B: i32>(
        x0: &mut Tensor<i64, { [B] }>,
        y0: &mut Tensor<i64, { [B] }>,
        x1: &mut Tensor<i64, { [B] }>,
        y1: &mut Tensor<i64, { [B] }>,
        valid: &mut Tensor<i64, { [B] }>,
        soa: &Tensor<f32, { [-1, -1] }>,
    ) {
        let pid: i32 = get_tile_block_id().0;
        let ax: Tile<f32, { [1, B] }> = soa.load_tile(const_shape![1, B], [0i32, pid]);
        let ax: Tile<f64, { [B] }> = convert_tile(ax.reshape(const_shape![B]));
        let ay: Tile<f32, { [1, B] }> = soa.load_tile(const_shape![1, B], [1i32, pid]);
        let ay: Tile<f64, { [B] }> = convert_tile(ay.reshape(const_shape![B]));
        let az: Tile<f32, { [1, B] }> = soa.load_tile(const_shape![1, B], [2i32, pid]);
        let az: Tile<f64, { [B] }> = convert_tile(az.reshape(const_shape![B]));
        let bx: Tile<f32, { [1, B] }> = soa.load_tile(const_shape![1, B], [3i32, pid]);
        let bx: Tile<f64, { [B] }> = convert_tile(bx.reshape(const_shape![B]));
        let by: Tile<f32, { [1, B] }> = soa.load_tile(const_shape![1, B], [4i32, pid]);
        let by: Tile<f64, { [B] }> = convert_tile(by.reshape(const_shape![B]));
        let bz: Tile<f32, { [1, B] }> = soa.load_tile(const_shape![1, B], [5i32, pid]);
        let bz: Tile<f64, { [B] }> = convert_tile(bz.reshape(const_shape![B]));
        let cx: Tile<f32, { [1, B] }> = soa.load_tile(const_shape![1, B], [6i32, pid]);
        let cx: Tile<f64, { [B] }> = convert_tile(cx.reshape(const_shape![B]));
        let cy: Tile<f32, { [1, B] }> = soa.load_tile(const_shape![1, B], [7i32, pid]);
        let cy: Tile<f64, { [B] }> = convert_tile(cy.reshape(const_shape![B]));
        let cz: Tile<f32, { [1, B] }> = soa.load_tile(const_shape![1, B], [8i32, pid]);
        let cz: Tile<f64, { [B] }> = convert_tile(cz.reshape(const_shape![B]));
        let z: Tile<f32, { [1, B] }> = soa.load_tile(const_shape![1, B], [9i32, pid]);
        let z: Tile<f64, { [B] }> = convert_tile(z.reshape(const_shape![B]));

        let zero: Tile<i64, { [B] }> = constant(0i64, z.shape());
        let (e1m1, e1x1, e1y1, e1m2, e1x2, e1y2) = edge_hits(ax, ay, az, bx, by, bz, z);
        let (e2m1, e2x1, e2y1, e2m2, e2x2, e2y2) = edge_hits(bx, by, bz, cx, cy, cz, z);
        let (e3m1, e3x1, e3y1, e3m2, e3x2, e3y2) = edge_hits(cx, cy, cz, ax, ay, az, z);
        let (k0h0, k0x0, k0y0, k0h1, k0x1, k0y1) =
            push(zero, zero, zero, zero, zero, zero, e1m1, e1x1, e1y1);
        let (k1h0, k1x0, k1y0, k1h1, k1x1, k1y1) =
            push(k0h0, k0x0, k0y0, k0h1, k0x1, k0y1, e1m2, e1x2, e1y2);
        let (k2h0, k2x0, k2y0, k2h1, k2x1, k2y1) =
            push(k1h0, k1x0, k1y0, k1h1, k1x1, k1y1, e2m1, e2x1, e2y1);
        let (k3h0, k3x0, k3y0, k3h1, k3x1, k3y1) =
            push(k2h0, k2x0, k2y0, k2h1, k2x1, k2y1, e2m2, e2x2, e2y2);
        let (k4h0, k4x0, k4y0, k4h1, k4x1, k4y1) =
            push(k3h0, k3x0, k3y0, k3h1, k3x1, k3y1, e3m1, e3x1, e3y1);
        let (k5h0, k5x0, k5y0, k5h1, k5x1, k5y1) =
            push(k4h0, k4x0, k4y0, k4h1, k4x1, k4y1, e3m2, e3x2, e3y2);

        x0.store(k5x0);
        y0.store(k5y0);
        x1.store(k5x1);
        y1.store(k5y1);
        valid.store(k5h1);
    }
}

pub(super) fn new_kernel() -> Result<Box<dyn ContourKernel>, CudaError> {
    tile_kernel()
}

/// The Tile contour kernel on CUDA device 0, JIT-compiled and launched once
/// before it is returned so compile and driver failures surface here.
pub fn tile_kernel() -> Result<Box<dyn ContourKernel>, CudaError> {
    let mut kernel = TileKernel {
        vertices: Vec::new(),
        indices: Vec::new(),
        soa: Arc::new(Vec::new()),
    };
    kernel.vertices = vec![Vec3::ZERO, Vec3::X, Vec3::Z];
    kernel.indices = vec![[0, 1, 2]];
    let mut out = Vec::new();
    kernel.segments(&[Candidate { tri: 0, z: 0.5 }], &mut out)?;
    let want = elysian_slicer::triangle_plane_segment(Vec3::ZERO, Vec3::X, Vec3::Z, 0.5);
    if out != [want] {
        return Err(CudaError::Driver(format!(
            "cuda-tile warm-up returned {out:?}, expected [{want:?}]"
        )));
    }
    kernel.vertices.clear();
    kernel.indices.clear();
    Ok(Box::new(kernel))
}

struct TileKernel {
    vertices: Vec<Vec3>,
    indices: Vec<[u32; 3]>,
    /// Host staging for the `[ROWS, lanes]` input, reused across batches.
    soa: Arc<Vec<f32>>,
}

fn driver(e: impl std::fmt::Display) -> CudaError {
    CudaError::Driver(format!("cuda-tile: {e}"))
}

impl ContourKernel for TileKernel {
    fn kind(&self) -> &'static str {
        "cuda-tile"
    }

    fn load_mesh(&mut self, mesh: &TriangleMesh) -> Result<(), CudaError> {
        let n = mesh.vertices.len();
        if let Some(i) = mesh.indices.iter().flatten().find(|&&i| i as usize >= n) {
            return Err(driver(format!(
                "vertex index {i} out of range ({n} vertices)"
            )));
        }
        if let Some(v) = mesh
            .vertices
            .iter()
            .find(|v| !v.is_finite() || v.abs().max_element() > MAX_ABS_MM)
        {
            return Err(driver(format!(
                "vertex {v} is not finite or exceeds ±{MAX_ABS_MM} mm"
            )));
        }
        self.vertices.clone_from(&mesh.vertices);
        self.indices.clone_from(&mesh.indices);
        Ok(())
    }

    fn segments(
        &mut self,
        batch: &[Candidate],
        out: &mut Vec<Option<(Point, Point)>>,
    ) -> Result<(), CudaError> {
        if batch.is_empty() {
            return Ok(());
        }
        let lanes = batch.len().next_multiple_of(PAD);
        if i32::try_from(lanes * ROWS).is_err() {
            return Err(driver(format!(
                "batch of {} candidates is too large",
                batch.len()
            )));
        }
        // Unique once the previous upload has completed, so no copy happens.
        let soa = Arc::make_mut(&mut self.soa);
        soa.clear();
        soa.resize(ROWS * lanes, 0.0);
        for (i, c) in batch.iter().enumerate() {
            let idx = self
                .indices
                .get(c.tri as usize)
                .ok_or_else(|| driver(format!("triangle {} not in loaded mesh", c.tri)))?;
            let [a, b, cc] = idx.map(|v| self.vertices[v as usize]);
            for (r, v) in [a.x, a.y, a.z, b.x, b.y, b.z, cc.x, cc.y, cc.z, c.z]
                .into_iter()
                .enumerate()
            {
                soa[r * lanes + i] = v;
            }
        }

        let input = api::copy_host_vec_to_device(&self.soa)
            .sync()
            .map_err(driver)?
            .reshape(&[ROWS, lanes])
            .map_err(driver)?;
        let lane = || api::zeros::<i64>(&[lanes]).partition([LANES]);
        let (x0, y0, x1, y1, valid, _) =
            contour::segments(lane(), lane(), lane(), lane(), lane(), &input)
                .sync()
                .map_err(driver)?;
        let read = |t: Partition<Tensor<i64>>| t.unpartition().to_host_vec().sync().map_err(driver);
        let [x0, y0, x1, y1, valid] = [read(x0)?, read(y0)?, read(x1)?, read(y1)?, read(valid)?];
        out.extend((0..batch.len()).map(|i| {
            (valid[i] != 0).then(|| (Point::new(x0[i], y0[i]), Point::new(x1[i], y1[i])))
        }));
        Ok(())
    }
}
