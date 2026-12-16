//! FFF slice step machine.
//!
//! **CPU pool:** Rayon replaces TBB. Independent layers (contours, infill,
//! ironing, classic support fills) use ordered `par_iter` / `par_chunks` so
//! join-by-index matches `RAYON_NUM_THREADS=1`. Do not `ThreadPoolBuilder::install`
//! inside a Rayon job. Perimeters stay sequential because `seam_hint` chains
//! across layers. Lightning infill, tree drop, and downward support columns stay sequential.
//! Tokio is UI/LAN only; wgpu stays on the GPU queue. Clipper2 is per-job — never
//! share a document across threads.
//!
//! **SIMD:** `wide` `f32x4`/`i64x4`/`f64x4` culls and scanline tests; leftover
//! lanes use the scalar kernel. Integer Clipper stays scalar. Release builds
//! should pass `-C target-cpu=x86-64-v3` (AVX2) or the host NEON equivalent.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

mod clip;
pub mod elephant_foot;
pub mod filament_group;
mod fuzzy;
mod gap_fill;
mod infill;
mod ironing;
mod lift;
mod perimeters;
mod prepare_infill;
mod raft;
mod seams;
mod skirt_brim;
mod slice_plane;
mod slicing;
mod steps;
mod support;
mod wipe_tower;

use elysian_config::{FlowRole, FuzzySkinType, SeamPosition, SliceSettings};
use elysian_geom::{
    difference_polygons, intersect_polygons, offset_polygons, union_polygons, Point, Polygon,
    Polyline, TriangleMesh,
};
use elysian_model::{ModelVolume, TrianglePaint};
use rayon::prelude::*;
use thiserror::Error;

pub use clip::{
    classify_floating, classify_overhang, classify_polyline, clip_polylines, point_in_polygons,
    ClassifiedPath,
};
pub use elephant_foot::{
    compensate_polygons as elephant_foot_compensate_polygons, elephant_foot_compensation, ExPolygon,
};
pub use filament_group::{apply_filament_group, compute_filament_map, GroupSlot, GroupTray};
pub use infill::rectilinear as fill_rectilinear;
pub use slice_plane::{loops_from_segments, point_from_xy_mm, slice_at_z, triangle_plane_segment};
pub use slicing::{
    generate_object_layers, generate_object_layers_with_profile, layer_plan,
    layer_plan_with_profile, layer_z_values, LayerHeightKnot, LayerHeightProfile, LayerSpec,
};
pub use steps::{PrintObjectStep, PrintStep};
pub use support::compute_support_layers_z;
pub use wipe_tower::{
    support_material_on_wipe_tower, support_material_on_wipe_tower_for_slice,
    SupportWipeTowerObject,
};

/// High-level pipeline stage reported during background slicing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliceStage {
    Contours,
    Perimeters,
    Infill,
    Supports,
    Complete,
}

impl SliceStage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Contours => "Slicing contours…",
            Self::Perimeters => "Generating walls & seams…",
            Self::Infill => "Generating infill & shells…",
            Self::Supports => "Generating supports & brim…",
            Self::Complete => "Slice complete",
        }
    }
}

/// Thread-safe progress snapshot delivered from parallel slicing workers.
#[derive(Debug, Clone, PartialEq)]
pub struct SliceProgress {
    pub stage: SliceStage,
    pub current: usize,
    pub total: usize,
    pub fraction: f32,
}

#[derive(Debug, Error)]
pub enum SlicerError {
    #[error("mesh has no triangles")]
    EmptyMesh,
    #[error("mesh has no bounding box")]
    EmptyBounds,
    #[error("print objects collide on the plate")]
    ObjectConflict,
    #[error("slice cancelled")]
    Cancelled,
    #[error("contour source returned {got} layers for {expected} slice planes")]
    ContourLayerCount { expected: usize, got: usize },
    #[error("contour backend failed: {0}")]
    ContourBackend(String),
}

/// Contours for each requested slice Z of one mesh, in request order. A source
/// returns exactly `zs.len()` entries (empty layers included) or an error; the
/// slicer never substitutes another source.
pub type PlaneContours = Vec<Vec<Polygon>>;

/// CPU triangle–plane contours, one unioned entry per Z.
pub fn cpu_plane_contours(
    mesh: &TriangleMesh,
    zs: &[f64],
    cancel: Option<&AtomicBool>,
) -> Result<PlaneContours, SlicerError> {
    zs.par_iter()
        .map(|&z| {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(SlicerError::Cancelled);
            }
            Ok(union_polygons(&slice_at_z(mesh, z as f32)))
        })
        .collect()
}

fn checked_plane<F>(
    plane: &mut F,
    mesh: &TriangleMesh,
    zs: &[f64],
) -> Result<PlaneContours, SlicerError>
where
    F: FnMut(&TriangleMesh, &[f64]) -> Result<PlaneContours, SlicerError>,
{
    let layers = plane(mesh, zs)?;
    if layers.len() != zs.len() {
        return Err(SlicerError::ContourLayerCount {
            expected: zs.len(),
            got: layers.len(),
        });
    }
    Ok(layers)
}

/// Conservative XY/Z AABB overlap (C++ `ConflictCheck`).
pub fn objects_conflict(a: &TriangleMesh, b: &TriangleMesh) -> bool {
    let (Some(aa), Some(bb)) = (a.aabb(), b.aabb()) else {
        return false;
    };
    aa.max.x >= bb.min.x
        && bb.max.x >= aa.min.x
        && aa.max.y >= bb.min.y
        && bb.max.y >= aa.min.y
        && aa.max.z >= bb.min.z
        && bb.max.z >= aa.min.z
}

/// Print-level `PrintStep::ConflictCheck` before sequential or merged export.
pub fn check_print_object_conflicts(meshes: &[TriangleMesh]) -> Result<(), SlicerError> {
    for (i, a) in meshes.iter().enumerate() {
        for b in meshes.iter().skip(i + 1) {
            if objects_conflict(a, b) {
                return Err(SlicerError::ObjectConflict);
            }
        }
    }
    Ok(())
}

/// C++ extrusion-line pile check after each object is sliced.
pub fn check_print_path_conflicts(results: &[SliceResult]) -> Result<(), SlicerError> {
    for (i, a) in results.iter().enumerate() {
        for b in results.iter().skip(i + 1) {
            if extrusion_piles_conflict(a, b) {
                return Err(SlicerError::ObjectConflict);
            }
        }
    }
    Ok(())
}

fn extrusion_piles_conflict(a: &SliceResult, b: &SliceResult) -> bool {
    for la in &a.layers {
        for lb in &b.layers {
            if (la.print_z_mm - lb.print_z_mm).abs() > la.height_mm.max(lb.height_mm) * 0.51 {
                continue;
            }
            let Some((amin, amax)) = layer_extrusion_aabb(la) else {
                continue;
            };
            let Some((bmin, bmax)) = layer_extrusion_aabb(lb) else {
                continue;
            };
            if amin.x <= bmax.x
                && bmin.x <= amax.x
                && amin.y <= bmax.y
                && bmin.y <= amax.y
                && conflict_layer_segments(la, lb).0
            {
                return true;
            }
        }
    }
    false
}

fn conflict_paths(layer: &Layer) -> impl Iterator<Item = (&Polyline, bool)> {
    [
        (&layer.outer_walls, false),
        (&layer.inner_walls, false),
        (&layer.gap_infill, false),
        (&layer.infill, false),
        (&layer.combined_infill, false),
        (&layer.solid_infill, false),
        (&layer.floating_vertical_shell, false),
        (&layer.top_surface, false),
        (&layer.bottom_surface, false),
        (&layer.bridge, false),
        (&layer.support, true),
        (&layer.support_interface, true),
        (&layer.support_ironing, false),
        (&layer.ironing, false),
        (&layer.prime_tower, false),
        (&layer.skirt, false),
        (&layer.brim, false),
    ]
    .into_iter()
    .flat_map(|(paths, support)| paths.iter().map(move |path| (path, support)))
}

#[derive(Clone, Copy)]
struct ConflictSegment {
    start: Point,
    end: Point,
    support: bool,
}

struct ConflictIndex {
    min: [f64; 2],
    max: [f64; 2],
    children: Option<Box<[ConflictIndex; 2]>>,
}

impl ConflictIndex {
    fn build(segments: &mut [ConflictSegment]) -> Self {
        let mut min = [f64::INFINITY; 2];
        let mut max = [f64::NEG_INFINITY; 2];
        for segment in segments.iter() {
            for p in [segment.start, segment.end] {
                for (axis, value) in [p.x as f64, p.y as f64].into_iter().enumerate() {
                    min[axis] = min[axis].min(value);
                    max[axis] = max[axis].max(value);
                }
            }
        }
        let children = if segments.len() > 8 {
            let axis = usize::from(max[1] - min[1] > max[0] - min[0]);
            let center = |s: &ConflictSegment| {
                if axis == 0 {
                    s.start.x as f64 + s.end.x as f64
                } else {
                    s.start.y as f64 + s.end.y as f64
                }
            };
            let middle = segments.len() / 2;
            segments.select_nth_unstable_by(middle, |a, b| center(a).total_cmp(&center(b)));
            let (left, right) = segments.split_at_mut(middle);
            Some(Box::new([Self::build(left), Self::build(right)]))
        } else {
            None
        };
        Self { min, max, children }
    }

    fn conflicts(
        &self,
        segments: &[ConflictSegment],
        a: ConflictSegment,
        work: &mut usize,
    ) -> bool {
        *work += 1;
        let x = a.start.x as f64;
        let y = a.start.y as f64;
        let dx = a.end.x as f64 - x;
        let dy = a.end.y as f64 - y;
        let length = dx.hypot(dy);
        let distance = (self.min[0] - x)
            .abs()
            .max((self.max[0] - x).abs())
            .hypot((self.min[1] - y).abs().max((self.max[1] - y).abs()));
        // The overlap predicate tolerates angular error, not just a fixed distance.
        // |c-a| <= D and |d-c| <= 2D bound perpendicular drift by 3*epsilon*D.
        // Converting it to Y at overlapping X divides by the query's X direction.
        let padding = if dx == 0.0 {
            // Vertical queries cannot satisfy the overlap branch (0/0 is NaN).
            0.0
        } else {
            (elysian_geom::scale(1e-4) as f64 + 3e-4 * distance) * length / dx.abs()
        };
        let roundoff = 64.0 * f64::EPSILON * (x.abs() + y.abs() + length + distance + 1.0);
        if x.max(a.end.x as f64) + roundoff < self.min[0]
            || x.min(a.end.x as f64) - roundoff > self.max[0]
            || y.max(a.end.y as f64) + padding + roundoff < self.min[1]
            || y.min(a.end.y as f64) - padding - roundoff > self.max[1]
        {
            return false;
        }
        if let Some(children) = &self.children {
            let (left, right) = segments.split_at(segments.len() / 2);
            children[0].conflicts(left, a, work) || children[1].conflicts(right, a, work)
        } else {
            segments.iter().any(|b| {
                *work += 1;
                conflict_segments(a.start, a.end, b.start, b.end, a.support && b.support)
            })
        }
    }
}

fn conflict_layer_segments(a: &Layer, b: &Layer) -> (bool, usize) {
    let mut segments: Vec<_> = conflict_paths(b)
        .flat_map(|(path, support)| {
            path.windows(2).map(move |s| ConflictSegment {
                start: s[0],
                end: s[1],
                support,
            })
        })
        .collect();
    if segments.is_empty() {
        return (false, 0);
    }
    let index = ConflictIndex::build(&mut segments);
    let mut work = 0;
    for (path, support) in conflict_paths(a) {
        for s in path.windows(2) {
            if index.conflicts(
                &segments,
                ConflictSegment {
                    start: s[0],
                    end: s[1],
                    support,
                },
                &mut work,
            ) {
                return (true, work);
            }
        }
    }
    (false, work)
}

fn conflict_segments(a: Point, b: Point, c: Point, d: Point, both_support: bool) -> bool {
    use elysian_geom::scale;
    const EPSILON: f64 = 1e-4;
    let delta = |p: Point, q: Point| (p.x as f64 - q.x as f64, p.y as f64 - q.y as f64);
    let cross = |u: (f64, f64), v: (f64, f64)| u.0 * v.1 - u.1 * v.0;
    let norm = |v: (f64, f64)| v.0.hypot(v.1);
    let parallel = |u, v| cross(u, v).powi(2) < EPSILON.powi(2) * norm(u).powi(2) * norm(v).powi(2);
    let u = delta(b, a);
    let v = delta(d, c);
    let w = delta(c, a);
    let threshold = scale(0.01) as f64;
    if parallel(u, v) && (norm(w) <= scale(EPSILON) as f64 || parallel(u, w)) {
        let overlap_x =
            b.x.max(a.x).min(d.x.max(c.x)) as f64 - b.x.min(a.x).max(d.x.min(c.x)) as f64;
        // Deliberately retain the reference's NaN for vertical collinear lines.
        let overlap = overlap_x.max(0.0) / (u.0.abs() / norm(u));
        if overlap_x >= 0.0 && overlap > threshold {
            return true;
        }
    }
    let denominator = cross(u, v);
    if denominator.abs() < EPSILON {
        return false;
    }
    let t = cross(w, v) / denominator;
    let s = cross(w, u) / denominator;
    if !(0.0..=1.0).contains(&t) || !(0.0..=1.0).contains(&s) {
        return false;
    }
    // Eigen's cast to coord_t truncates the intersection before measuring distance.
    let intersection = Point::new((a.x as f64 + t * u.0) as i64, (a.y as f64 + t * u.1) as i64);
    let clearance = [a, b, c, d]
        .into_iter()
        .map(|p| norm(delta(p, intersection)))
        .fold(f64::INFINITY, f64::min);
    clearance
        > if both_support {
            scale(100.0) as f64
        } else {
            threshold
        }
}

fn layer_extrusion_aabb(layer: &Layer) -> Option<(Point, Point)> {
    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    let mut any = false;
    for (path, _) in conflict_paths(layer) {
        for p in path {
            any = true;
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x);
            max_y = max_y.max(p.y);
        }
    }
    if !any {
        None
    } else {
        Some((Point::new(min_x, min_y), Point::new(max_x, max_y)))
    }
}

/// Optional GPU occupancy samples fed into tree contacts (Clipper stays CPU).
#[derive(Debug, Clone, Default)]
pub struct GpuAssist {
    pub occupancy: Vec<(f64, Vec<Point>)>,
}

/// Per-region fill snapshots (`LayerRegion` infill roles).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RegionFills {
    pub sparse: Vec<Polyline>,
    pub combined: Vec<Polyline>,
    pub combined_height_mm: f64,
    pub solid: Vec<Polyline>,
    pub floating: Vec<Polyline>,
    pub floating_areas: Vec<Polygon>,
    pub top: Vec<Polyline>,
    pub bottom: Vec<Polyline>,
    pub bridge: Vec<Polyline>,
    /// Per-region top-shell polygons (used by per-region ironing).
    pub top_region: Vec<Polygon>,
    /// Per-region ironing paths (when region settings override ironing).
    pub ironing: Vec<Polyline>,
}

impl RegionFills {
    pub fn has_sparse(&self) -> bool {
        !self.sparse.is_empty() || !self.combined.is_empty()
    }

    pub fn has_solid(&self) -> bool {
        !self.solid.is_empty()
            || !self.floating.is_empty()
            || !self.top.is_empty()
            || !self.bottom.is_empty()
            || !self.bridge.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct Layer {
    pub z_mm: f64,
    pub index: usize,
    /// Slab thickness (`Layer::height`). First layer may differ from the rest.
    pub height_mm: f64,
    /// Top of the slab (`Layer::print_z`); G-code Z and toolpath preview.
    pub print_z_mm: f64,
    pub contours: Vec<Polygon>,
    pub outer_walls: Vec<Polyline>,
    pub inner_walls: Vec<Polyline>,
    /// C++ `erGapFill` leftover between walls.
    pub gap_infill: Vec<Polyline>,
    pub infill_region: Vec<Polygon>,
    pub infill: Vec<Polyline>,
    /// C++ combined-infill hatch (`Surface.thickness` is the stacked group height).
    pub combined_infill: Vec<Polyline>,
    /// C++ `Surface.thickness` for [`Self::combined_infill`] (0 if none).
    pub combined_infill_height_mm: f64,
    pub solid_infill: Vec<Polyline>,
    /// C++ `erFloatingVerticalShell` (narrow internal solid over sparse).
    pub floating_vertical_shell: Vec<Polyline>,
    /// C++ `FillFloatingConcentric::lower_layer_unsupport_areas` (sparse below).
    pub floating_areas: Vec<Polygon>,
    pub top_surface: Vec<Polyline>,
    pub bottom_surface: Vec<Polyline>,
    pub bridge: Vec<Polyline>,
    pub support: Vec<Polyline>,
    pub support_interface: Vec<Polyline>,
    pub support_region: Vec<Polygon>,
    pub skirt: Vec<Polyline>,
    pub brim: Vec<Polyline>,
    pub ironing: Vec<Polyline>,
    /// C++ `erSupportIroning` (support-interface recross).
    pub support_ironing: Vec<Polyline>,
    /// C++ `erWipeTower` (`FEATURE: Prime tower`).
    pub prime_tower: Vec<Polyline>,
    /// Top-shell polygons (before infill fill), used by ironing.
    pub top_region: Vec<Polygon>,
    /// Sliced `support_enforcer` volumes at this layer (C++ `slice_support_enforcers`).
    pub support_enforcer: Vec<Polygon>,
    /// Sliced `support_blocker` volumes at this layer (C++ `slice_support_blockers`).
    pub support_blocker: Vec<Polygon>,
    /// Per-region infill islands (C++ `LayerRegion`). Empty means one region.
    pub region_infill: Vec<Vec<Polygon>>,
    /// Settings for [`Self::region_infill`] slots (same length).
    pub region_settings: Vec<SliceSettings>,
    /// Per-region outer walls (same length as [`Self::region_settings`]).
    pub region_outer_walls: Vec<Vec<Polyline>>,
    /// Per-region inner walls (same length as [`Self::region_settings`]).
    pub region_inner_walls: Vec<Vec<Polyline>>,
    /// Per-region gap infill (same length as [`Self::region_settings`]).
    pub region_gap_infill: Vec<Vec<Polyline>>,
    /// Per-region fill paths (same length as [`Self::region_settings`] when set).
    pub region_fills: Vec<RegionFills>,
    /// C++ `Layer::loverhangs` for Auto Z-hop.
    pub lift_overhangs: Vec<Polygon>,
}

impl Layer {
    pub fn perimeters(&self) -> impl Iterator<Item = &Polyline> {
        self.outer_walls.iter().chain(self.inner_walls.iter())
    }

    /// Distinct 1-based filaments that extrude on this layer (writer `T` stand-in).
    pub fn has_toolchange(&self, settings: &SliceSettings) -> bool {
        use std::collections::BTreeSet;
        let mut ids = BTreeSet::new();
        if self.region_settings.len() > 1
            && self.region_outer_walls.len() == self.region_settings.len()
        {
            for (i, cfg) in self.region_settings.iter().enumerate() {
                let used = self
                    .region_outer_walls
                    .get(i)
                    .is_some_and(|p| !p.is_empty())
                    || self
                        .region_inner_walls
                        .get(i)
                        .is_some_and(|p| !p.is_empty())
                    || self.region_gap_infill.get(i).is_some_and(|p| !p.is_empty());
                if used {
                    ids.insert(cfg.wall_filament.max(1));
                }
            }
        } else if !self.outer_walls.is_empty()
            || !self.inner_walls.is_empty()
            || !self.gap_infill.is_empty()
        {
            ids.insert(settings.wall_filament.max(1));
        }
        if self.region_fills.len() > 1 && self.region_fills.len() == self.region_settings.len() {
            for (i, cfg) in self.region_settings.iter().enumerate() {
                let fills = &self.region_fills[i];
                if fills.has_sparse() {
                    ids.insert(cfg.sparse_infill_filament.max(1));
                }
                if fills.has_solid() {
                    ids.insert(cfg.solid_infill_filament.max(1));
                }
            }
        } else {
            if !self.infill.is_empty() || !self.combined_infill.is_empty() {
                ids.insert(settings.sparse_infill_filament.max(1));
            }
            if !self.solid_infill.is_empty()
                || !self.floating_vertical_shell.is_empty()
                || !self.top_surface.is_empty()
                || !self.bottom_surface.is_empty()
                || !self.bridge.is_empty()
            {
                ids.insert(settings.solid_infill_filament.max(1));
            }
        }
        if !self.support.is_empty() && settings.support_filament > 0 {
            ids.insert(settings.support_filament);
        }
        if !self.support_interface.is_empty() && settings.support_interface_filament > 0 {
            ids.insert(settings.support_interface_filament);
        }
        ids.len() > 1
    }
}

#[derive(Debug, Clone)]
pub struct SliceResult {
    pub layers: Vec<Layer>,
}

pub fn slice_mesh(
    mesh: &TriangleMesh,
    settings: &SliceSettings,
) -> Result<SliceResult, SlicerError> {
    slice_mesh_impl(mesh, settings, None)
}

/// Slice a mesh using a variable / adaptive [`LayerHeightProfile`].
pub fn slice_mesh_with_profile(
    mesh: &TriangleMesh,
    settings: &SliceSettings,
    profile: &LayerHeightProfile,
) -> Result<SliceResult, SlicerError> {
    slice_mesh_impl(mesh, settings, Some(profile))
}

/// Run a closure inside a Rayon thread pool with `threads` worker threads
/// (`0` uses the global Rayon pool). Lets callers like `elysian-ui` honor a
/// user-configured slicing thread count without depending directly on `rayon`.
pub fn run_with_threads<R: Send>(threads: usize, f: impl FnOnce() -> R + Send) -> R {
    if threads == 0 {
        return f();
    }
    match rayon::ThreadPoolBuilder::new().num_threads(threads).build() {
        Ok(pool) => pool.install(f),
        Err(_) => f(),
    }
}

/// Slice a single mesh with optional adaptive [`LayerHeightProfile`],
/// cooperative cancellation, and streamed per-stage [`SliceProgress`].
pub fn slice_with_progress(
    mesh: &TriangleMesh,
    settings: &SliceSettings,
    profile: Option<&LayerHeightProfile>,
    cancel: &AtomicBool,
    progress: &(dyn Fn(SliceProgress) + Send + Sync),
) -> Result<SliceResult, SlicerError> {
    slice_mesh_with_planes(
        mesh,
        settings,
        profile,
        Some(cancel),
        progress,
        |mesh, zs| {
            let total = zs.len();
            let done = AtomicUsize::new(0);
            let step = (total / 20).max(1);
            zs.par_iter()
                .map(|&z| {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(SlicerError::Cancelled);
                    }
                    let contours = union_polygons(&slice_at_z(mesh, z as f32));
                    let finished = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if finished.is_multiple_of(step) || finished == total {
                        let frac = 0.02 + 0.23 * (finished as f32 / total.max(1) as f32);
                        progress(SliceProgress {
                            stage: SliceStage::Contours,
                            current: finished,
                            total,
                            fraction: frac.clamp(0.0, 0.25),
                        });
                    }
                    Ok(contours)
                })
                .collect()
        },
    )
}

/// Slice one mesh with contours from `plane` (one entry per slice Z, in order).
/// Applies filament XY shrink before `plane` sees the mesh, honors an adaptive
/// `profile`, and reports a wrong layer count as [`SlicerError::ContourLayerCount`].
pub fn slice_mesh_with_planes<P, F>(
    mesh: &TriangleMesh,
    settings: &SliceSettings,
    profile: Option<&LayerHeightProfile>,
    cancel: Option<&AtomicBool>,
    on_progress: P,
    mut plane: F,
) -> Result<SliceResult, SlicerError>
where
    P: Fn(SliceProgress) + Send + Sync,
    F: FnMut(&TriangleMesh, &[f64]) -> Result<PlaneContours, SlicerError>,
{
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(SlicerError::Cancelled);
    }
    let scaled;
    let mesh = {
        let scale = settings.filament_xy_shrink_scale();
        if (scale - 1.0).abs() < 1e-9 {
            mesh
        } else {
            scaled = {
                let mut copy = mesh.clone();
                copy.scale_xy(scale);
                copy
            };
            &scaled
        }
    };
    let plan = match profile {
        Some(p) => layer_plan_with_profile(mesh, settings, p)?,
        None => layer_plan(mesh, settings)?,
    };
    let total = plan.len();
    on_progress(SliceProgress {
        stage: SliceStage::Contours,
        current: 0,
        total,
        fraction: 0.02,
    });
    let zs: Vec<f64> = plan.iter().map(|s| s.slice_z_mm).collect();
    let contours = checked_plane(&mut plane, mesh, &zs)?;
    on_progress(SliceProgress {
        stage: SliceStage::Contours,
        current: total,
        total,
        fraction: 0.25,
    });
    let mut grouped = settings.clone();
    apply_filament_group(&mut grouped, &[], &[]);
    let settings = &grouped;
    let layers = plan
        .into_iter()
        .zip(contours)
        .map(|(spec, contours)| PreparedContours {
            spec,
            contours,
            enforcers: Vec::new(),
            blockers: Vec::new(),
            regions: Vec::new(),
            region_settings: Vec::new(),
            seam_paint: None,
            fuzzy_paint: false,
        })
        .collect();
    slice_prepared_cancellable(layers, settings, Some(mesh), None, cancel, &on_progress)
}

/// Slice model volumes with optional adaptive [`LayerHeightProfile`],
/// cooperative cancellation, and streamed per-stage [`SliceProgress`].
pub fn slice_volumes_with_progress(
    volumes: &[ModelVolume],
    settings: &SliceSettings,
    profile: Option<&LayerHeightProfile>,
    cancel: &AtomicBool,
    progress: &(dyn Fn(SliceProgress) + Send + Sync),
) -> Result<SliceResult, SlicerError> {
    slice_volumes_with_planes(
        volumes,
        settings,
        profile,
        Some(cancel),
        progress,
        |mesh, zs| cpu_plane_contours(mesh, zs, Some(cancel)),
    )
}

/// Decode a Bambu Studio `paint_color` bit-packed hex string (`TriangleSelector.cpp`)
/// into a 1-based filament ID.
///
/// Format (read right-to-left, LSB nibble is root `xxyy`):
/// - Unsplit leaf (`yy == 0`): `xx == 0` -> `None`, `xx == 1` (`"4"`) -> `Some(1)`,
///   `xx == 2` (`"8"`) -> `Some(2)`, `xx == 3` (`"C"`) -> `3 + ext` from preceding
///   nibble(s) (`"0C"` -> `3`, `"1C"` -> `4`, …, `"EC"` -> `17`, `"0FC"` -> `18`).
/// - Split non-leaf (`yy != 0`): recurses over `yy + 1` child subtrees and returns
///   the dominant non-zero filament ID.
pub fn decode_bambu_paint_color(hex: &str) -> Option<i32> {
    let trimmed = hex.trim();
    if trimmed.is_empty() || trimmed == "0" {
        return None;
    }
    let nibbles: Option<Vec<u8>> = trimmed
        .chars()
        .rev()
        .map(|c| c.to_digit(16).map(|d| d as u8))
        .collect();
    let nibbles = nibbles?;
    if nibbles.is_empty() {
        return None;
    }

    fn walk(nibbles: &[u8], pos: &mut usize, counts: &mut BTreeMap<i32, usize>, depth: usize) {
        if *pos >= nibbles.len() || depth > 32 {
            return;
        }
        let nib = nibbles[*pos];
        *pos += 1;
        let split_sides = nib & 0b11;
        if split_sides == 0 {
            let state2 = (nib >> 2) & 0b11;
            let state = if state2 < 3 {
                i32::from(state2)
            } else {
                let mut total = 3i32;
                while *pos < nibbles.len() {
                    let ext = nibbles[*pos];
                    *pos += 1;
                    total += i32::from(ext);
                    if ext < 15 {
                        break;
                    }
                }
                total
            };
            if state > 0 {
                *counts.entry(state).or_insert(0) += 1;
            }
        } else {
            let children = usize::from(split_sides) + 1;
            for _ in 0..children {
                walk(nibbles, pos, counts, depth + 1);
            }
        }
    }

    let mut pos = 0usize;
    let mut counts: BTreeMap<i32, usize> = BTreeMap::new();
    walk(&nibbles, &mut pos, &mut counts, 0);
    counts
        .into_iter()
        .max_by(|(id_a, cnt_a), (id_b, cnt_b)| cnt_a.cmp(cnt_b).then_with(|| id_b.cmp(id_a)))
        .map(|(id, _)| id)
}

/// Encode a 1-based filament ID into Bambu Studio's unsplit-triangle `paint_color`
/// hex format (`1 -> "4"`, `2 -> "8"`, `3 -> "0C"`, `4 -> "1C"`, …).
pub fn encode_bambu_paint_color(filament_1based: i32) -> String {
    if filament_1based <= 0 {
        return String::from("0");
    }
    match filament_1based {
        1 => String::from("4"),
        2 => String::from("8"),
        n => {
            let mut nibs: Vec<u8> = Vec::new();
            nibs.push(0xC);
            let mut rem = n - 3;
            while rem >= 15 {
                nibs.push(0xF);
                rem -= 15;
            }
            nibs.push(rem as u8);
            nibs.into_iter()
                .rev()
                .map(|d| {
                    char::from_digit(u32::from(d), 16)
                        .unwrap()
                        .to_ascii_uppercase()
                })
                .collect()
        }
    }
}

fn slice_mesh_impl(
    mesh: &TriangleMesh,
    settings: &SliceSettings,
    profile: Option<&LayerHeightProfile>,
) -> Result<SliceResult, SlicerError> {
    slice_mesh_with_planes(
        mesh,
        settings,
        profile,
        None,
        |_| {},
        |mesh, zs| cpu_plane_contours(mesh, zs, None),
    )
}

/// Slice volumes using a variable / adaptive [`LayerHeightProfile`].
pub fn slice_volumes_with_profile(
    volumes: &[ModelVolume],
    settings: &SliceSettings,
    profile: &LayerHeightProfile,
) -> Result<SliceResult, SlicerError> {
    slice_volumes_with_planes(
        volumes,
        settings,
        Some(profile),
        None,
        |_| {},
        |mesh, zs| cpu_plane_contours(mesh, zs, None),
    )
}

/// Slice one object's volumes with stage progress callbacks and cooperative cancellation.
pub fn slice_volumes_cancellable<P>(
    volumes: &[ModelVolume],
    settings: &SliceSettings,
    cancel: &AtomicBool,
    on_progress: P,
) -> Result<SliceResult, SlicerError>
where
    P: Fn(SliceProgress) + Send + Sync,
{
    slice_volumes_with_planes(
        volumes,
        settings,
        None,
        Some(cancel),
        on_progress,
        |mesh, zs| cpu_plane_contours(mesh, zs, Some(cancel)),
    )
}

/// Slice multiple independent objects in parallel via Rayon with progress and cancellation.
pub fn slice_objects_parallel<P>(
    objects: &[Vec<ModelVolume>],
    settings: &SliceSettings,
    cancel: &AtomicBool,
    on_progress: P,
) -> Result<Vec<SliceResult>, SlicerError>
where
    P: Fn(SliceProgress) + Send + Sync,
{
    let total = objects.len();
    if total == 0 {
        return Ok(Vec::new());
    }
    let done = AtomicUsize::new(0);
    on_progress(SliceProgress {
        stage: SliceStage::Contours,
        current: 0,
        total,
        fraction: 0.0,
    });
    let results: Result<Vec<SliceResult>, SlicerError> = objects
        .par_iter()
        .map(|vols| {
            if cancel.load(Ordering::Relaxed) {
                return Err(SlicerError::Cancelled);
            }
            let res = slice_volumes_with_planes(
                vols,
                settings,
                None,
                Some(cancel),
                |_| {},
                |mesh, zs| cpu_plane_contours(mesh, zs, Some(cancel)),
            )?;
            let finished = done.fetch_add(1, Ordering::Relaxed) + 1;
            on_progress(SliceProgress {
                stage: if finished >= total {
                    SliceStage::Complete
                } else {
                    SliceStage::Infill
                },
                current: finished,
                total,
                fraction: (finished as f32 / total as f32).clamp(0.0, 1.0),
            });
            Ok(res)
        })
        .collect();
    results
}

/// Slice multiple build plates in parallel via Rayon with progress and cancellation.
pub fn slice_plates_parallel<P>(
    plates: &[Vec<ModelVolume>],
    settings: &SliceSettings,
    cancel: &AtomicBool,
    on_progress: P,
) -> Result<Vec<SliceResult>, SlicerError>
where
    P: Fn(SliceProgress) + Send + Sync,
{
    slice_objects_parallel(plates, settings, cancel, on_progress)
}

struct PreparedContours {
    spec: LayerSpec,
    contours: Vec<Polygon>,
    enforcers: Vec<Polygon>,
    blockers: Vec<Polygon>,
    /// Slot 0 is leftover model; 1..n are parameter modifiers in volume order.
    regions: Vec<Vec<Polygon>>,
    region_settings: Vec<SliceSettings>,
    /// Painted seam enforcer centroid (`paint_seam`).
    seam_paint: Option<Point>,
    /// Layer intersects `paint_fuzzy_skin`.
    fuzzy_paint: bool,
}

/// Slice model-part meshes, subtract negatives, clip parameter modifiers into
/// regions, and keep support enforcer/blocker contours for [`support::apply`]
/// (C++ `PrintObjectSlice` + `slice_support_volumes`).
pub fn slice_volumes(
    volumes: &[ModelVolume],
    settings: &SliceSettings,
) -> Result<SliceResult, SlicerError> {
    slice_volumes_with_planes(
        volumes,
        settings,
        None,
        None,
        |_| {},
        |mesh, zs| cpu_plane_contours(mesh, zs, None),
    )
}

/// Volume pipeline with a pluggable triangle–plane source. `plane` is called
/// once per distinct mesh (parts, negatives, enforcers, blockers, modifiers) and
/// must return one contour entry per slice Z; every contour the slicer uses
/// comes from it, including the single-part path.
pub fn slice_volumes_with_planes<P, F>(
    volumes: &[ModelVolume],
    settings: &SliceSettings,
    profile: Option<&LayerHeightProfile>,
    cancel: Option<&AtomicBool>,
    on_progress: P,
    mut plane: F,
) -> Result<SliceResult, SlicerError>
where
    P: Fn(SliceProgress) + Send + Sync,
    F: FnMut(&TriangleMesh, &[f64]) -> Result<PlaneContours, SlicerError>,
{
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(SlicerError::Cancelled);
    }
    let parent_settings = settings;
    let mut object_settings = elysian_model::agreed_object_settings(volumes, parent_settings);
    let part_vols: Vec<&ModelVolume> = volumes
        .iter()
        .filter(|v| v.volume_type.is_model_part())
        .collect();
    if !part_vols.is_empty() && part_vols.iter().any(|v| v.has_region_config()) {
        // Apply per-object region overrides (e.g. `wall_loops`, `sparse_infill_density`,
        // `extruder`, `top_shell_layers`, `bottom_shell_layers`, `infill_pattern`) when
        // there is a single model part or all model parts agree on one region config.
        let unique = unique_part_configs(&part_vols, &object_settings);
        if unique.len() == 1 {
            object_settings = unique.into_iter().next().unwrap();
        }
    }
    let settings = &object_settings;
    let parts: Vec<&TriangleMesh> = part_vols.iter().map(|v| &v.mesh).collect();
    let negatives: Vec<&TriangleMesh> = volumes
        .iter()
        .filter(|v| v.volume_type.is_negative())
        .map(|v| &v.mesh)
        .collect();
    let enforcers: Vec<&TriangleMesh> = volumes
        .iter()
        .filter(|v| v.volume_type.is_support_enforcer())
        .map(|v| &v.mesh)
        .collect();
    let blockers: Vec<&TriangleMesh> = volumes
        .iter()
        .filter(|v| v.volume_type.is_support_blocker())
        .map(|v| &v.mesh)
        .collect();
    if parts.is_empty() {
        return Err(SlicerError::EmptyMesh);
    }
    let modifiers: Vec<&ModelVolume> = volumes
        .iter()
        .filter(|v| v.volume_type.is_modifier() && v.has_region_config())
        .filter(|v| v.region_settings(settings) != *settings)
        .collect();
    let unique_parts = if part_vols.len() > 1 && part_vols.iter().any(|v| v.has_region_config()) {
        unique_part_configs(&part_vols, settings)
    } else {
        Vec::new()
    };
    let split_parts = unique_parts.len() > 1;
    let part_cfgs = if split_parts {
        unique_parts
    } else {
        Vec::new()
    };
    let filament_override_differs = settings.wall_filament != parent_settings.wall_filament
        || settings.sparse_infill_filament != parent_settings.sparse_infill_filament
        || settings.solid_infill_filament != parent_settings.solid_infill_filament;
    if negatives.is_empty()
        && parts.len() == 1
        && enforcers.is_empty()
        && blockers.is_empty()
        && modifiers.is_empty()
        && !split_parts
        && !volumes.iter().any(ModelVolume::needs_volume_slice)
        && cancel.is_none()
    {
        let mut res =
            slice_mesh_with_planes(parts[0], settings, profile, None, on_progress, plane)?;
        if filament_override_differs {
            attach_single_region_filament(&mut res, settings);
        }
        return Ok(res);
    }
    let mut merged = TriangleMesh::default();
    for part in &parts {
        merged.append(part);
    }
    let plan = match profile {
        Some(p) => layer_plan_with_profile(&merged, settings, p)?,
        None => layer_plan(&merged, settings)?,
    };
    let n_layers = plan.len();
    on_progress(SliceProgress {
        stage: SliceStage::Contours,
        current: 0,
        total: n_layers,
        fraction: 0.05,
    });
    let zs: Vec<f64> = plan.iter().map(|s| s.slice_z_mm).collect();
    let mut cache: HashMap<usize, Vec<Vec<Polygon>>> = HashMap::new();
    let part_paint_fils = decode_part_paint_filaments(&part_vols, settings);
    let global_region_cfgs =
        build_global_region_cfgs(&part_cfgs, &modifiers, &part_paint_fils, settings);
    for mesh in parts
        .iter()
        .copied()
        .chain(negatives.iter().copied())
        .chain(enforcers.iter().copied())
        .chain(blockers.iter().copied())
        .chain(part_vols.iter().map(|v| &v.mesh))
        .chain(modifiers.iter().map(|v| &v.mesh))
    {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(SlicerError::Cancelled);
        }
        ingest_plane(&mut cache, &mut plane, mesh, &zs)?;
    }
    let done_contours = AtomicUsize::new(0);
    let step_contours = (n_layers / 20).max(1);
    let layers: Result<Vec<PreparedContours>, SlicerError> = plan
        .par_iter()
        .enumerate()
        .map(|(zi, spec)| {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(SlicerError::Cancelled);
            }
            let spec = *spec;
            let pos = union_cached(&cache, &parts, zi);
            let contours = if negatives.is_empty() {
                pos
            } else {
                difference_polygons(&pos, &union_cached(&cache, &negatives, zi))
            };
            let (mut regions, mut region_settings) = split_volume_regions(
                &contours,
                &part_vols,
                &negatives,
                &modifiers,
                &part_cfgs,
                &global_region_cfgs,
                &part_paint_fils,
                &cache,
                zi,
                spec.slice_z_mm as f32,
                settings,
            );
            let contours = if regions.is_empty() {
                contours
            } else {
                let mut acc = Vec::new();
                for r in &regions {
                    acc.extend(r.iter().cloned());
                }
                union_polygons(&acc)
            };
            if regions.len() <= 1 && modifiers.is_empty() {
                regions.clear();
                region_settings.clear();
            }
            let finished = done_contours.fetch_add(1, Ordering::Relaxed) + 1;
            if finished.is_multiple_of(step_contours) || finished == n_layers {
                let frac = 0.05 + 0.20 * (finished as f32 / n_layers.max(1) as f32);
                on_progress(SliceProgress {
                    stage: SliceStage::Contours,
                    current: finished,
                    total: n_layers,
                    fraction: frac.clamp(0.0, 0.25),
                });
            }
            Ok(PreparedContours {
                spec,
                contours,
                enforcers: merge_support(
                    union_cached(&cache, &enforcers, zi),
                    paint_polygons(
                        volumes,
                        spec,
                        |v| &v.triangle_support,
                        |p| p == TrianglePaint::Enforcer,
                    ),
                ),
                blockers: merge_support(
                    union_cached(&cache, &blockers, zi),
                    paint_polygons(
                        volumes,
                        spec,
                        |v| &v.triangle_support,
                        |p| p == TrianglePaint::Blocker,
                    ),
                ),
                regions,
                region_settings,
                seam_paint: paint_centroid(
                    volumes,
                    spec,
                    |v| &v.triangle_seam,
                    |p| p == TrianglePaint::Enforcer,
                ),
                fuzzy_paint: !paint_raw(
                    volumes,
                    spec,
                    |v| &v.triangle_fuzzy_skin,
                    |p| p != TrianglePaint::None,
                )
                .is_empty(),
            })
        })
        .collect();
    let mut res =
        slice_prepared_cancellable(layers?, settings, Some(&merged), None, cancel, &on_progress)?;
    if filament_override_differs {
        attach_single_region_filament(&mut res, settings);
    }
    Ok(res)
}

fn attach_single_region_filament(res: &mut SliceResult, settings: &SliceSettings) {
    for layer in &mut res.layers {
        if !layer.region_settings.is_empty() {
            continue;
        }
        layer.region_settings = vec![settings.clone()];
        layer.region_outer_walls = vec![layer.outer_walls.clone()];
        layer.region_inner_walls = vec![layer.inner_walls.clone()];
        layer.region_gap_infill = vec![layer.gap_infill.clone()];
        layer.region_fills = vec![RegionFills {
            sparse: layer.infill.clone(),
            combined: layer.combined_infill.clone(),
            combined_height_mm: layer.combined_infill_height_mm,
            solid: layer.solid_infill.clone(),
            floating: layer.floating_vertical_shell.clone(),
            floating_areas: layer.floating_areas.clone(),
            bridge: layer.bridge.clone(),
            bottom: layer.bottom_surface.clone(),
            top: layer.top_surface.clone(),
            top_region: layer.top_region.clone(),
            ironing: layer.ironing.clone(),
        }];
    }
}

fn ingest_plane<F>(
    cache: &mut HashMap<usize, PlaneContours>,
    plane: &mut F,
    mesh: &TriangleMesh,
    zs: &[f64],
) -> Result<(), SlicerError>
where
    F: FnMut(&TriangleMesh, &[f64]) -> Result<PlaneContours, SlicerError>,
{
    let key = mesh as *const TriangleMesh as usize;
    if let std::collections::hash_map::Entry::Vacant(e) = cache.entry(key) {
        e.insert(checked_plane(plane, mesh, zs)?);
    }
    Ok(())
}

fn union_cached(
    cache: &HashMap<usize, Vec<Vec<Polygon>>>,
    meshes: &[&TriangleMesh],
    zi: usize,
) -> Vec<Polygon> {
    if meshes.is_empty() {
        return Vec::new();
    }
    let mut acc = Vec::new();
    for mesh in meshes {
        let key = *mesh as *const TriangleMesh as usize;
        if let Some(layers) = cache.get(&key) {
            if let Some(polys) = layers.get(zi) {
                acc.extend(polys.iter().cloned());
            }
        }
    }
    union_polygons(&acc)
}

fn cached_mesh(
    cache: &HashMap<usize, Vec<Vec<Polygon>>>,
    mesh: &TriangleMesh,
    zi: usize,
) -> Vec<Polygon> {
    let key = mesh as *const TriangleMesh as usize;
    cache
        .get(&key)
        .and_then(|layers| layers.get(zi))
        .cloned()
        .unwrap_or_default()
}

fn merge_support(mut a: Vec<Polygon>, b: Vec<Polygon>) -> Vec<Polygon> {
    if b.is_empty() {
        return a;
    }
    a.extend(b);
    union_polygons(&a)
}

fn unique_part_configs(part_vols: &[&ModelVolume], settings: &SliceSettings) -> Vec<SliceSettings> {
    let mut cfgs = Vec::new();
    for vol in part_vols {
        let cfg = part_region_settings(vol, settings);
        if !cfgs.iter().any(|c| c == &cfg) {
            cfgs.push(cfg);
        }
    }
    cfgs
}

fn part_region_settings(vol: &ModelVolume, settings: &SliceSettings) -> SliceSettings {
    let mut cfg = vol.region_settings(settings);
    cfg.clamp_print_filaments();
    cfg
}

/// Per-part expanded leaf facets with exact 1-based filament IDs from Bambu
/// Studio's `TriangleSelector` subdivision tree (`paint_color`).
struct PartPaintFilaments {
    base_filament: i32,
    /// `(tri_verts, filament_1based)` after subdividing painted triangles.
    /// Empty when the part has no `paint_color`.
    facets: Vec<([glam::Vec3; 3], i32)>,
    distinct_painted: Vec<i32>,
}

/// Expand one source triangle according to Bambu Studio `TriangleSelector::deserialize`
/// & `perform_split` so each leaf sub-triangle gets its exact 3D coordinates and
/// 1-based filament ID at every Z height.
fn expand_bambu_paint_triangle(
    tri: [glam::Vec3; 3],
    hex: &str,
    base_filament: i32,
    out: &mut Vec<([glam::Vec3; 3], i32)>,
    distinct: &mut std::collections::BTreeSet<i32>,
) {
    let trimmed = hex.trim();
    if trimmed.is_empty() || trimmed == "0" {
        out.push((tri, base_filament));
        return;
    }
    let Some(nibbles): Option<Vec<u8>> = trimmed
        .chars()
        .rev()
        .map(|c| c.to_digit(16).map(|d| d as u8))
        .collect()
    else {
        out.push((tri, base_filament));
        return;
    };
    if nibbles.is_empty() {
        out.push((tri, base_filament));
        return;
    }

    fn walk(
        tri: [glam::Vec3; 3],
        nibbles: &[u8],
        pos: &mut usize,
        base_filament: i32,
        out: &mut Vec<([glam::Vec3; 3], i32)>,
        distinct: &mut std::collections::BTreeSet<i32>,
        depth: usize,
    ) {
        if *pos >= nibbles.len() || depth > 24 {
            out.push((tri, base_filament));
            return;
        }
        let code = nibbles[*pos];
        *pos += 1;
        let split_sides = code & 0b11;
        if split_sides == 0 {
            let state2 = (code >> 2) & 0b11;
            let state = if state2 < 3 {
                i32::from(state2)
            } else {
                let mut total = 3i32;
                while *pos < nibbles.len() {
                    let ext = nibbles[*pos];
                    *pos += 1;
                    total += i32::from(ext);
                    if ext < 15 {
                        break;
                    }
                }
                total
            };
            let fil = if state > 0 {
                distinct.insert(state);
                state
            } else {
                base_filament
            };
            out.push((tri, fil));
            return;
        }
        let special = ((code >> 2) as usize) % 3;
        let a = tri[special];
        let b = tri[(special + 1) % 3];
        let c = tri[(special + 2) % 3];
        let mab = (a + b) * 0.5;
        let mbc = (b + c) * 0.5;
        let mca = (c + a) * 0.5;
        // C++ `TriangleSelector::perform_split` child layout; `deserialize` reads
        // children in reverse index order (`total_children - 1` down to `0`).
        match split_sides {
            1 => {
                let children = [[a, b, mbc], [mbc, c, a]];
                for ch in children.into_iter().rev() {
                    walk(ch, nibbles, pos, base_filament, out, distinct, depth + 1);
                }
            }
            2 => {
                let children = [[a, mab, mca], [mab, b, mca], [b, c, mca]];
                for ch in children.into_iter().rev() {
                    walk(ch, nibbles, pos, base_filament, out, distinct, depth + 1);
                }
            }
            _ => {
                let children = [[a, mab, mca], [mab, b, mbc], [mbc, c, mca], [mab, mbc, mca]];
                for ch in children.into_iter().rev() {
                    walk(ch, nibbles, pos, base_filament, out, distinct, depth + 1);
                }
            }
        }
    }

    let mut pos = 0usize;
    walk(tri, &nibbles, &mut pos, base_filament, out, distinct, 0);
}

fn decode_part_paint_filaments(
    part_vols: &[&ModelVolume],
    settings: &SliceSettings,
) -> Vec<PartPaintFilaments> {
    part_vols
        .iter()
        .map(|vol| {
            let base_cfg = part_region_settings(vol, settings);
            let base_filament = base_cfg.wall_filament.max(1);
            if vol.triangle_color.is_empty()
                || !vol.triangle_color.iter().any(|c| !c.is_empty() && c != "0")
            {
                return PartPaintFilaments {
                    base_filament,
                    facets: Vec::new(),
                    distinct_painted: Vec::new(),
                };
            }
            let mut distinct = std::collections::BTreeSet::new();
            let mut facets = Vec::with_capacity(vol.mesh.indices.len() * 2);
            for (i, idx) in vol.mesh.indices.iter().enumerate() {
                let tri = vol.mesh.triangle(*idx);
                let hex = vol.triangle_color.get(i).map(String::as_str).unwrap_or("");
                expand_bambu_paint_triangle(tri, hex, base_filament, &mut facets, &mut distinct);
            }
            PartPaintFilaments {
                base_filament,
                facets,
                distinct_painted: distinct.into_iter().collect(),
            }
        })
        .collect()
}

fn paint_region_cfg(base: &SliceSettings, filament: i32) -> SliceSettings {
    let mut cfg = base.clone();
    let f = filament.max(1);
    cfg.wall_filament = f;
    cfg.sparse_infill_filament = f;
    cfg.solid_infill_filament = f;
    cfg.clamp_print_filaments();
    cfg
}

/// Precompute a single uniform region-config table across all layers so that
/// every layer shares identical `region_settings` indices for `prepare_infill`
/// and `elysian-gcode`'s per-region `ToolOrdering`.
fn build_global_region_cfgs(
    part_cfgs: &[SliceSettings],
    modifiers: &[&ModelVolume],
    part_paint_fils: &[PartPaintFilaments],
    settings: &SliceSettings,
) -> Vec<SliceSettings> {
    let any_paint = part_paint_fils
        .iter()
        .any(|p| !p.distinct_painted.is_empty());
    if part_cfgs.is_empty() && modifiers.is_empty() && !any_paint {
        return Vec::new();
    }
    let mut cfgs = if !part_cfgs.is_empty() {
        part_cfgs.to_vec()
    } else {
        vec![settings.clone()]
    };
    for vol in modifiers {
        cfgs.push(vol.region_settings(settings));
    }
    let mut painted_fils = std::collections::BTreeSet::new();
    for p in part_paint_fils {
        for &f in &p.distinct_painted {
            painted_fils.insert(f);
        }
    }
    for filament in painted_fils {
        let cfg = paint_region_cfg(settings, filament);
        if !cfgs.iter().any(|c| c == &cfg) {
            cfgs.push(cfg);
        }
    }
    cfgs
}

/// Split printable contours by model-part extruders, parameter modifiers, and
/// per-triangle `paint_color` MMU segmentation (C++ `slices_to_regions` +
/// `clip_multipart_objects` + `multi_material_segmentation_by_painting`).
#[allow(clippy::too_many_arguments)]
fn split_volume_regions(
    contours: &[Polygon],
    part_vols: &[&ModelVolume],
    negatives: &[&TriangleMesh],
    modifiers: &[&ModelVolume],
    part_cfgs: &[SliceSettings],
    global_cfgs: &[SliceSettings],
    part_paint_fils: &[PartPaintFilaments],
    cache: &HashMap<usize, Vec<Vec<Polygon>>>,
    zi: usize,
    slice_z: f32,
    settings: &SliceSettings,
) -> (Vec<Vec<Polygon>>, Vec<SliceSettings>) {
    if global_cfgs.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let any_paint = part_paint_fils
        .iter()
        .any(|p| !p.distinct_painted.is_empty());
    let (mut slots, mut cfgs, part_slices) = if !part_cfgs.is_empty() {
        let (s, c, ps) =
            split_model_part_regions(part_vols, negatives, part_cfgs, cache, zi, settings);
        (s, c, Some(ps))
    } else if any_paint {
        let neg = union_cached(cache, negatives, zi);
        let ps: Vec<(usize, Vec<Polygon>)> = part_vols
            .iter()
            .map(|vol| {
                let mut sliced = union_polygons(&cached_mesh(cache, &vol.mesh, zi));
                if !neg.is_empty() {
                    sliced = difference_polygons(&sliced, &neg);
                }
                (0usize, sliced)
            })
            .collect();
        (vec![contours.to_vec()], vec![settings.clone()], Some(ps))
    } else {
        (vec![contours.to_vec()], vec![settings.clone()], None)
    };
    apply_modifiers(&mut slots, &mut cfgs, modifiers, cache, zi, settings);
    while cfgs.len() < global_cfgs.len() {
        cfgs.push(global_cfgs[cfgs.len()].clone());
        slots.push(Vec::new());
    }
    if let Some(ps) = part_slices {
        apply_paint_color_segmentation(&mut slots, &cfgs, &ps, part_paint_fils, slice_z, settings);
    }
    (slots, cfgs)
}

/// Segment each painted part's cross-section directly from its cut triangle
/// segments (`slice_colored_segments`), matching Bambu Studio's MMU painting
/// behavior: uniform painted bands transfer 100% of their polygon to the painted
/// filament (no stray `T0` base leftover), while multi-color mixed cross-sections
/// assign the dominant boundary filament to the core and inward-stroked strips to
/// secondary painted filaments.
fn apply_paint_color_segmentation(
    slots: &mut [Vec<Polygon>],
    cfgs: &[SliceSettings],
    part_slices: &[(usize, Vec<Polygon>)],
    part_paint_fils: &[PartPaintFilaments],
    slice_z: f32,
    settings: &SliceSettings,
) {
    let shell_w = (f64::from(settings.wall_loops.max(1)) * settings.line_width_mm).max(0.6);
    for (pi, (base_slot_idx, owner_polys)) in part_slices.iter().enumerate() {
        if owner_polys.is_empty() {
            continue;
        }
        let Some(paint) = part_paint_fils.get(pi) else {
            continue;
        };
        if paint.facets.is_empty() {
            continue;
        }
        let segs = slice_plane::slice_colored_facets(&paint.facets, slice_z);
        if segs.is_empty() {
            continue;
        }
        // Group owner_polys into connected outer+hole islands so disconnected
        // features at the same Z each receive their own exact painted filament(s).
        let islands = group_polygon_islands(owner_polys);
        let mut by_target_slot: BTreeMap<usize, Vec<Polygon>> = BTreeMap::new();
        let mut reassigned_from_base: Vec<Polygon> = Vec::new();
        for island in islands {
            let Some((min_p, max_p)) = infill::bbox(&island) else {
                continue;
            };
            let pad = elysian_geom::scale(0.25);
            let mut seg_by_fil: BTreeMap<i32, Vec<(Point, Point)>> = BTreeMap::new();
            let mut len_by_fil: BTreeMap<i32, f64> = BTreeMap::new();
            for &(a, b, fil) in &segs {
                let mx = (a.x + b.x) / 2;
                let my = (a.y + b.y) / 2;
                if mx < min_p.x - pad
                    || mx > max_p.x + pad
                    || my < min_p.y - pad
                    || my > max_p.y + pad
                {
                    continue;
                }
                let mid = Point::new(mx, my);
                if !point_near_or_in_polygons(mid, &island, 0.25) {
                    continue;
                }
                let len = a.distance_mm(b);
                if len < 1e-6 {
                    continue;
                }
                seg_by_fil.entry(fil).or_default().push((a, b));
                *len_by_fil.entry(fil).or_insert(0.0) += len;
            }
            if len_by_fil.is_empty() {
                continue;
            }
            let dom_fil = len_by_fil
                .iter()
                .max_by(|(fa, la), (fb, lb)| la.total_cmp(lb).then_with(|| fb.cmp(fa)))
                .map(|(&f, _)| f)
                .unwrap_or(paint.base_filament);
            let mut core = island.clone();
            let mut any_change = dom_fil != paint.base_filament;
            let min_strip_len = settings.line_width_mm.max(0.4) * 0.5;
            for (&fil, fil_segs) in &seg_by_fil {
                if fil == dom_fil {
                    continue;
                }
                if len_by_fil.get(&fil).copied().unwrap_or(0.0) < min_strip_len {
                    continue;
                }
                let strokes: Vec<Polygon> = fil_segs
                    .iter()
                    .filter_map(|&(a, b)| stroke_segment_quad(a, b, shell_w))
                    .collect();
                if strokes.is_empty() {
                    continue;
                }
                let strip = intersect_polygons(&union_polygons(&strokes), &core);
                if strip.is_empty() {
                    continue;
                }
                if let Some(target_idx) = find_filament_slot(cfgs, settings, fil) {
                    core = difference_polygons(&core, &strip);
                    by_target_slot.entry(target_idx).or_default().extend(strip);
                    any_change = true;
                }
            }
            if any_change {
                reassigned_from_base.extend(island);
                if !core.is_empty() {
                    let dom_idx =
                        find_filament_slot(cfgs, settings, dom_fil).unwrap_or(*base_slot_idx);
                    by_target_slot.entry(dom_idx).or_default().extend(core);
                }
            }
        }
        if reassigned_from_base.is_empty() {
            continue;
        }
        let sub = union_polygons(&reassigned_from_base);
        if !slots[*base_slot_idx].is_empty() {
            slots[*base_slot_idx] = difference_polygons(&slots[*base_slot_idx], &sub);
        }
        for (target_idx, polys) in by_target_slot {
            let mut acc = std::mem::take(&mut slots[target_idx]);
            acc.extend(polys);
            slots[target_idx] = union_polygons(&acc);
        }
    }
}

fn find_filament_slot(
    cfgs: &[SliceSettings],
    settings: &SliceSettings,
    filament: i32,
) -> Option<usize> {
    let target = paint_region_cfg(settings, filament);
    cfgs.iter().position(|c| c == &target).or_else(|| {
        let f = filament.max(1);
        cfgs.iter().position(|c| {
            c.wall_filament.max(1) == f
                && c.sparse_infill_filament.max(1) == f
                && c.solid_infill_filament.max(1) == f
        })
    })
}

fn signed_area_i128(poly: &[Point]) -> i128 {
    let n = poly.len();
    if n < 3 {
        return 0;
    }
    let mut acc: i128 = 0;
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        acc += i128::from(a.x) * i128::from(b.y) - i128::from(b.x) * i128::from(a.y);
    }
    acc
}

fn group_polygon_islands(polys: &[Polygon]) -> Vec<Vec<Polygon>> {
    let mut outers: Vec<Vec<Polygon>> = Vec::new();
    let mut holes: Vec<Polygon> = Vec::new();
    for p in polys {
        if p.len() < 3 {
            continue;
        }
        if signed_area_i128(p) >= 0 {
            outers.push(vec![p.clone()]);
        } else {
            holes.push(p.clone());
        }
    }
    if outers.is_empty() {
        return if polys.is_empty() {
            Vec::new()
        } else {
            vec![polys.to_vec()]
        };
    }
    for hole in holes {
        let probe = hole[0];
        if let Some(parent) = outers
            .iter_mut()
            .find(|group| point_in_polygons(probe, &group[..1]))
        {
            parent.push(hole);
        } else {
            outers[0].push(hole);
        }
    }
    outers
}

fn point_near_or_in_polygons(p: Point, polys: &[Polygon], tol_mm: f64) -> bool {
    if point_in_polygons(p, polys) {
        return true;
    }
    let (px, py) = p.to_mm();
    let tol2 = tol_mm * tol_mm;
    for poly in polys {
        let n = poly.len();
        if n < 2 {
            continue;
        }
        for i in 0..n {
            let (ax, ay) = poly[i].to_mm();
            let (bx, by) = poly[(i + 1) % n].to_mm();
            let dx = bx - ax;
            let dy = by - ay;
            let len2 = dx * dx + dy * dy;
            let t = if len2 > 1e-12 {
                (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let cx = ax + dx * t - px;
            let cy = ay + dy * t - py;
            if cx * cx + cy * cy <= tol2 {
                return true;
            }
        }
    }
    false
}

fn stroke_segment_quad(a: Point, b: Point, half_width_mm: f64) -> Option<Polygon> {
    let (ax, ay) = a.to_mm();
    let (bx, by) = b.to_mm();
    let dx = bx - ax;
    let dy = by - ay;
    let len = dx.hypot(dy);
    if len < 1e-6 {
        return None;
    }
    let nx = -dy / len * half_width_mm;
    let ny = dx / len * half_width_mm;
    let ex = dx / len * (half_width_mm * 0.25);
    let ey = dy / len * (half_width_mm * 0.25);
    Some(vec![
        Point::from_mm(ax - ex + nx, ay - ey + ny),
        Point::from_mm(bx + ex + nx, by + ey + ny),
        Point::from_mm(bx + ex - nx, by + ey - ny),
        Point::from_mm(ax - ex - nx, ay - ey - ny),
    ])
}

type PartRegionSplit = (
    Vec<Vec<Polygon>>,
    Vec<SliceSettings>,
    Vec<(usize, Vec<Polygon>)>,
);

fn split_model_part_regions(
    part_vols: &[&ModelVolume],
    negatives: &[&TriangleMesh],
    part_cfgs: &[SliceSettings],
    cache: &HashMap<usize, Vec<Vec<Polygon>>>,
    zi: usize,
    settings: &SliceSettings,
) -> PartRegionSplit {
    let neg = union_cached(cache, negatives, zi);
    let mut part_slices: Vec<(usize, Vec<Polygon>)> = part_vols
        .iter()
        .map(|vol| {
            let cfg = part_region_settings(vol, settings);
            let idx = part_cfgs.iter().position(|c| c == &cfg).unwrap_or(0);
            let mut sliced = union_polygons(&cached_mesh(cache, &vol.mesh, zi));
            if !neg.is_empty() {
                sliced = difference_polygons(&sliced, &neg);
            }
            (idx, sliced)
        })
        .collect();
    for i in 1..part_slices.len() {
        let later = part_slices[i].1.clone();
        if later.is_empty() {
            continue;
        }
        for earlier in part_slices.iter_mut().take(i) {
            if earlier.1.is_empty() {
                continue;
            }
            earlier.1 = difference_polygons(&earlier.1, &later);
        }
    }
    let mut slots = vec![Vec::new(); part_cfgs.len()];
    for (idx, polys) in &part_slices {
        if polys.is_empty() {
            continue;
        }
        let mut acc = std::mem::take(&mut slots[*idx]);
        acc.extend(polys.iter().cloned());
        slots[*idx] = union_polygons(&acc);
    }
    (slots, part_cfgs.to_vec(), part_slices)
}

fn apply_modifiers(
    slots: &mut Vec<Vec<Polygon>>,
    cfgs: &mut Vec<SliceSettings>,
    modifiers: &[&ModelVolume],
    cache: &HashMap<usize, Vec<Vec<Polygon>>>,
    zi: usize,
    settings: &SliceSettings,
) {
    for vol in modifiers {
        cfgs.push(vol.region_settings(settings));
        let sliced = cached_mesh(cache, &vol.mesh, zi);
        if sliced.is_empty() {
            slots.push(Vec::new());
            continue;
        }
        let m = union_polygons(&sliced);
        let mut stolen = Vec::new();
        for slot in slots.iter_mut() {
            if slot.is_empty() {
                continue;
            }
            let hit = intersect_polygons(slot, &m);
            if hit.is_empty() {
                continue;
            }
            *slot = difference_polygons(slot, &m);
            stolen.extend(hit);
        }
        slots.push(union_polygons(&stolen));
    }
}

/// Project painted triangles onto the slice plane by Z range (C++ `slice_mesh_slabs`
/// on painted facets — unsplit faces only need the original triangle).
fn paint_polygons(
    volumes: &[ModelVolume],
    spec: LayerSpec,
    field: impl Fn(&ModelVolume) -> &[TrianglePaint],
    want: impl Fn(TrianglePaint) -> bool,
) -> Vec<Polygon> {
    union_polygons(&paint_raw(volumes, spec, field, want))
}

fn paint_centroid(
    volumes: &[ModelVolume],
    spec: LayerSpec,
    field: impl Fn(&ModelVolume) -> &[TrianglePaint],
    want: impl Fn(TrianglePaint) -> bool,
) -> Option<Point> {
    let mut acc = Vec::new();
    for poly in paint_raw(volumes, spec, field, want) {
        acc.extend(poly);
    }
    polygon_centroid(&acc)
}

fn paint_raw(
    volumes: &[ModelVolume],
    spec: LayerSpec,
    field: impl Fn(&ModelVolume) -> &[TrianglePaint],
    want: impl Fn(TrianglePaint) -> bool,
) -> Vec<Polygon> {
    let mut acc = Vec::new();
    const EPS: f32 = 1e-3;
    let z = spec.slice_z_mm as f32;
    let height = spec.height_mm as f32;
    for vol in volumes {
        if !vol.volume_type.is_model_part() {
            continue;
        }
        let paints = field(vol);
        if paints.is_empty() {
            continue;
        }
        for (i, idx) in vol.mesh.indices.iter().enumerate() {
            if !want(paints.get(i).copied().unwrap_or_default()) {
                continue;
            }
            let [a, b, c] = vol.mesh.triangle(*idx);
            let zmin = a.z.min(b.z).min(c.z);
            let zmax = a.z.max(b.z).max(c.z);
            // Horizontal faces rarely hit mid-slab `slice_z`. Project them onto
            // the slab above (C++ `slice_mesh_slabs` on painted facets).
            if z + EPS < zmin || z > zmax + height + EPS {
                continue;
            }
            acc.push(vec![
                point_from_xy_mm(f64::from(a.x), f64::from(a.y)),
                point_from_xy_mm(f64::from(b.x), f64::from(b.y)),
                point_from_xy_mm(f64::from(c.x), f64::from(c.y)),
            ]);
        }
    }
    acc
}

fn polygon_centroid(poly: &[Point]) -> Option<Point> {
    if poly.is_empty() {
        return None;
    }
    let n = i64::try_from(poly.len()).ok()?;
    Some(Point::new(
        poly.iter().map(|p| p.x).sum::<i64>() / n,
        poly.iter().map(|p| p.y).sum::<i64>() / n,
    ))
}

/// Pair GPU/CPU contour samples with the [`LayerSpec`] plan (same order as `slice_z`).
pub fn zip_plan_contours(
    plan: &[LayerSpec],
    contours: Vec<(f64, Vec<Polygon>)>,
) -> Vec<(LayerSpec, Vec<Polygon>)> {
    plan.iter()
        .copied()
        .zip(contours.into_iter().map(|(_, polys)| polys))
        .collect()
}

/// Toolpath generation from already-computed layer contours (CPU Clipper).
/// Contours may come from the CPU plane slicer or Vulkan compute readback.
pub fn slice_from_contours(
    layers: Vec<(LayerSpec, Vec<Polygon>)>,
    settings: &SliceSettings,
    mesh: Option<&TriangleMesh>,
) -> SliceResult {
    slice_from_contours_with_assist(layers, settings, mesh, None)
}

pub fn slice_from_contours_with_assist(
    layers: Vec<(LayerSpec, Vec<Polygon>)>,
    settings: &SliceSettings,
    mesh: Option<&TriangleMesh>,
    assist: Option<&GpuAssist>,
) -> SliceResult {
    let mut grouped = settings.clone();
    apply_filament_group(&mut grouped, &[], &[]);
    let settings = &grouped;
    let layers = layers
        .into_iter()
        .map(|(spec, contours)| PreparedContours {
            spec,
            contours,
            enforcers: Vec::new(),
            blockers: Vec::new(),
            regions: Vec::new(),
            region_settings: Vec::new(),
            seam_paint: None,
            fuzzy_paint: false,
        })
        .collect();
    slice_prepared(layers, settings, mesh, assist)
}

fn slice_prepared(
    layers: Vec<PreparedContours>,
    settings: &SliceSettings,
    mesh: Option<&TriangleMesh>,
    assist: Option<&GpuAssist>,
) -> SliceResult {
    slice_prepared_cancellable(layers, settings, mesh, assist, None, &|_| {})
        .expect("uncancellable slice cannot be cancelled")
}

fn build_layer_from_paths(i: usize, prep: &PreparedContours, paths: LayerToolpaths) -> Layer {
    Layer {
        z_mm: prep.spec.slice_z_mm,
        index: i,
        height_mm: prep.spec.height_mm,
        print_z_mm: prep.spec.print_z_mm,
        contours: prep.contours.clone(),
        outer_walls: paths.outer_walls,
        inner_walls: paths.inner_walls,
        gap_infill: paths.gap_infill,
        infill_region: paths.infill_region,
        infill: Vec::new(),
        combined_infill: Vec::new(),
        combined_infill_height_mm: 0.0,
        solid_infill: Vec::new(),
        floating_vertical_shell: Vec::new(),
        floating_areas: Vec::new(),
        top_surface: Vec::new(),
        bottom_surface: Vec::new(),
        bridge: Vec::new(),
        support: Vec::new(),
        support_interface: Vec::new(),
        support_region: Vec::new(),
        skirt: Vec::new(),
        brim: Vec::new(),
        ironing: Vec::new(),
        support_ironing: Vec::new(),
        prime_tower: Vec::new(),
        top_region: Vec::new(),
        support_enforcer: prep.enforcers.clone(),
        support_blocker: prep.blockers.clone(),
        region_infill: paths.region_infill,
        region_settings: paths.region_settings,
        region_outer_walls: paths.region_outer_walls,
        region_inner_walls: paths.region_inner_walls,
        region_gap_infill: paths.region_gap_infill,
        region_fills: Vec::new(),
        lift_overhangs: Vec::new(),
    }
}

fn layer_perimeters_for(
    prepared: &[PreparedContours],
    i: usize,
    settings: &SliceSettings,
    hint: Option<Point>,
) -> LayerToolpaths {
    let spec = prepared[i].spec;
    if prepared[i].regions.len() > 1 {
        layer_region_perimeters(prepared, i, hint)
    } else {
        let upper = prepared.get(i + 1).map(|layer| layer.contours.as_slice());
        let lower = (i > 0).then(|| prepared[i - 1].contours.as_slice());
        let peri = perimeters::generate(&prepared[i].contours, settings, hint, upper, i, lower);
        let mut outer_walls = peri.outer;
        let mut inner_walls = peri.inner;
        apply_layer_fuzzy(
            &mut outer_walls,
            &mut inner_walls,
            settings,
            prepared[i].fuzzy_paint,
            spec.index,
            spec.slice_z_mm,
        );
        LayerToolpaths {
            outer_walls,
            inner_walls,
            gap_infill: peri.gap_infill,
            infill_region: peri.infill_region,
            region_infill: Vec::new(),
            region_settings: Vec::new(),
            region_outer_walls: Vec::new(),
            region_inner_walls: Vec::new(),
            region_gap_infill: Vec::new(),
            seam_hint: peri.seam_hint,
        }
    }
}

fn slice_prepared_cancellable<P>(
    layers: Vec<PreparedContours>,
    settings: &SliceSettings,
    mesh: Option<&TriangleMesh>,
    assist: Option<&GpuAssist>,
    cancel: Option<&AtomicBool>,
    on_progress: &P,
) -> Result<SliceResult, SlicerError>
where
    P: Fn(SliceProgress) + Send + Sync,
{
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(SlicerError::Cancelled);
    }
    let prepared: Result<Vec<_>, SlicerError> = layers
        .into_par_iter()
        .map(|mut layer| {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(SlicerError::Cancelled);
            }
            if layer.regions.len() > 1 {
                layer.regions = layer
                    .regions
                    .into_iter()
                    .map(|r| prepare_layer_contours(layer.spec, r, settings).1)
                    .collect();
                let mut acc = Vec::new();
                for r in &layer.regions {
                    acc.extend(r.iter().cloned());
                }
                layer.contours = union_polygons(&acc);
            } else {
                let (spec, contours) = prepare_layer_contours(layer.spec, layer.contours, settings);
                layer.spec = spec;
                layer.contours = contours;
            }
            Ok(layer)
        })
        .collect();
    let prepared: Vec<_> = prepared?
        .into_iter()
        .filter(|layer| !layer.contours.is_empty())
        .collect();

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(SlicerError::Cancelled);
    }
    let total = prepared.len();
    on_progress(SliceProgress {
        stage: SliceStage::Perimeters,
        current: 0,
        total,
        fraction: 0.25,
    });

    // Non-chaining seam modes (`Rear` / `Random`, or when every layer has a painted
    // seam target) have no cross-layer `seam_hint` dependency and can run in parallel.
    let can_parallel_perimeters =
        matches!(settings.seam, SeamPosition::Rear | SeamPosition::Random)
            || (!prepared.is_empty() && prepared.iter().all(|l| l.seam_paint.is_some()));

    let step_peri = (total / 20).max(1);
    let mut out: Vec<Layer> = if can_parallel_perimeters {
        let done = AtomicUsize::new(0);
        let built: Result<Vec<Layer>, SlicerError> = (0..prepared.len())
            .into_par_iter()
            .map(|i| {
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(SlicerError::Cancelled);
                }
                let paths = layer_perimeters_for(&prepared, i, settings, prepared[i].seam_paint);
                let layer = build_layer_from_paths(i, &prepared[i], paths);
                let finished = done.fetch_add(1, Ordering::Relaxed) + 1;
                if finished.is_multiple_of(step_peri) || finished == total {
                    let frac = 0.25 + 0.30 * (finished as f32 / total.max(1) as f32);
                    on_progress(SliceProgress {
                        stage: SliceStage::Perimeters,
                        current: finished,
                        total,
                        fraction: frac.clamp(0.25, 0.55),
                    });
                }
                Ok(layer)
            })
            .collect();
        built?
    } else {
        let mut seq = Vec::with_capacity(prepared.len());
        let mut seam_hint = None;
        for i in 0..prepared.len() {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(SlicerError::Cancelled);
            }
            let hint = prepared[i].seam_paint.or(seam_hint);
            let paths = layer_perimeters_for(&prepared, i, settings, hint);
            seam_hint = paths.seam_hint;
            seq.push(build_layer_from_paths(i, &prepared[i], paths));
            let finished = i + 1;
            if finished % step_peri == 0 || finished == total {
                let frac = 0.25 + 0.30 * (finished as f32 / total.max(1) as f32);
                on_progress(SliceProgress {
                    stage: SliceStage::Perimeters,
                    current: finished,
                    total,
                    fraction: frac.clamp(0.25, 0.55),
                });
            }
        }
        seq
    };

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(SlicerError::Cancelled);
    }
    on_progress(SliceProgress {
        stage: SliceStage::Infill,
        current: total,
        total,
        fraction: 0.55,
    });

    prepare_infill::apply(&mut out, settings, mesh);
    ironing::apply(&mut out, settings);

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(SlicerError::Cancelled);
    }
    on_progress(SliceProgress {
        stage: SliceStage::Supports,
        current: total,
        total,
        fraction: 0.80,
    });

    support::apply(&mut out, settings, assist);
    raft::apply(&mut out, settings);
    lift::detect_overhangs_for_lift(&mut out, settings.line_width_mm);
    if !out.is_empty() {
        let rafted = settings.raft_layers > 0;
        let total_height_mm = out.last().map(|l| l.print_z_mm).unwrap_or(0.0);
        let (brim, effective_brim_width) = if rafted {
            (Vec::new(), 0.0)
        } else {
            skirt_brim::brim_for_object(&out[0].contours, total_height_mm, settings)
        };
        let n_skirt = settings.skirt_layer_count(out.len());
        let mut skirt_settings = settings.clone();
        if rafted || effective_brim_width <= 1e-6 {
            skirt_settings.brim_width_mm = 0.0;
        } else {
            skirt_settings.brim_width_mm = effective_brim_width;
        }
        let footprint = support::layers_footprint(&out[..n_skirt]);
        let skirt = skirt_brim::skirt(&footprint, &skirt_settings);
        out[0].brim = skirt_brim::trim_brim_for_draft_shield(brim, &skirt, &skirt_settings);
        for layer in out.iter_mut().take(n_skirt) {
            layer.skirt = skirt.clone();
        }
    }
    wipe_tower::apply(&mut out, settings);
    support::interleave_independent_support_layers(&mut out, settings);

    on_progress(SliceProgress {
        stage: SliceStage::Complete,
        current: total,
        total,
        fraction: 1.0,
    });
    Ok(SliceResult { layers: out })
}

struct LayerToolpaths {
    outer_walls: Vec<Polyline>,
    inner_walls: Vec<Polyline>,
    gap_infill: Vec<Polyline>,
    infill_region: Vec<Polygon>,
    region_infill: Vec<Vec<Polygon>>,
    region_settings: Vec<SliceSettings>,
    region_outer_walls: Vec<Vec<Polyline>>,
    region_inner_walls: Vec<Vec<Polyline>>,
    region_gap_infill: Vec<Vec<Polyline>>,
    seam_hint: Option<Point>,
}

fn layer_region_perimeters(
    prepared: &[PreparedContours],
    i: usize,
    mut seam_hint: Option<Point>,
) -> LayerToolpaths {
    let spec = prepared[i].spec;
    let n = prepared[i].regions.len();
    let mut outer_walls = Vec::new();
    let mut inner_walls = Vec::new();
    let mut gap_infill = Vec::new();
    let mut infill_acc = Vec::new();
    let mut region_infill = Vec::with_capacity(n);
    let mut region_outer_walls = Vec::with_capacity(n);
    let mut region_inner_walls = Vec::with_capacity(n);
    let mut region_gap_infill = Vec::with_capacity(n);
    for r in 0..n {
        let polys = &prepared[i].regions[r];
        let cfg = &prepared[i].region_settings[r];
        if polys.is_empty() {
            region_infill.push(Vec::new());
            region_outer_walls.push(Vec::new());
            region_inner_walls.push(Vec::new());
            region_gap_infill.push(Vec::new());
            continue;
        }
        let upper = prepared
            .get(i + 1)
            .and_then(|layer| layer.regions.get(r))
            .map(Vec::as_slice)
            .filter(|u| !u.is_empty());
        let lower = (i > 0).then(|| prepared[i - 1].contours.as_slice());
        let peri = perimeters::generate(polys, cfg, seam_hint, upper, i, lower);
        seam_hint = peri.seam_hint;
        let mut outer = peri.outer;
        let mut inner = peri.inner;
        apply_layer_fuzzy(
            &mut outer,
            &mut inner,
            cfg,
            prepared[i].fuzzy_paint,
            spec.index,
            spec.slice_z_mm,
        );
        outer_walls.extend(outer.iter().cloned());
        inner_walls.extend(inner.iter().cloned());
        gap_infill.extend(peri.gap_infill.iter().cloned());
        infill_acc.extend(peri.infill_region.iter().cloned());
        region_infill.push(peri.infill_region);
        region_outer_walls.push(outer);
        region_inner_walls.push(inner);
        region_gap_infill.push(peri.gap_infill);
    }
    LayerToolpaths {
        outer_walls,
        inner_walls,
        gap_infill,
        infill_region: union_polygons(&infill_acc),
        region_infill,
        region_settings: prepared[i].region_settings.clone(),
        region_outer_walls,
        region_inner_walls,
        region_gap_infill,
        seam_hint,
    }
}

fn apply_layer_fuzzy(
    outer: &mut [Polyline],
    inner: &mut [Polyline],
    settings: &SliceSettings,
    painted: bool,
    layer_idx: usize,
    z_mm: f64,
) {
    if painted && !settings.fuzzy_skin.is_enabled() {
        let mut painted_settings = settings.clone();
        painted_settings.fuzzy_skin = FuzzySkinType::External;
        fuzzy::apply_walls(outer, inner, &painted_settings, layer_idx, z_mm);
    } else {
        fuzzy::apply_walls(outer, inner, settings, layer_idx, z_mm);
    }
}

fn prepare_layer_contours(
    spec: LayerSpec,
    mut contours: Vec<Polygon>,
    settings: &SliceSettings,
) -> (LayerSpec, Vec<Polygon>) {
    contours = union_polygons(&contours);
    contours = compensate_xy(
        &contours,
        settings.xy_contour_compensation_mm,
        settings.xy_hole_compensation_mm,
    );
    if settings.enable_circle_compensation {
        contours = compensate_circles(&contours, 0.05 * settings.nozzle_diameter_mm);
    }
    if spec.index == 0 && settings.elephant_foot_mm > 1e-9 {
        let w = settings.line_width_for(FlowRole::ExternalPerimeter, true);
        let h = settings.first_layer_height_mm.max(0.05);
        let spacing = (w - h * (1.0 - std::f64::consts::FRAC_PI_4)).max(w * 0.5);
        let min_contour_width_mm = w + spacing;
        let shrunk = elephant_foot::compensate_polygons(
            &contours,
            min_contour_width_mm,
            settings.elephant_foot_mm,
        );
        if !shrunk.is_empty() {
            contours = union_polygons(&shrunk);
        }
    }
    (spec, contours)
}

/// Bambu `_shrink_contour_holes`: offset outer rings by `contour_mm`. Positive
/// `hole_mm` enlarges holes. C++ Clipper1 uses `offset(hole, -delta)` on CW
/// holes; Clipper2 inflate expands a path with a positive delta, so the hole
/// polygon is grown by `+hole_mm` before the difference.
///
/// Clipper NonZero rings are CCW outers / CW holes. Centroid-in-polygon is
/// wrong for a centered hole: the outer centroid sits inside the hole ring.
fn compensate_xy(polygons: &[Polygon], contour_mm: f64, hole_mm: f64) -> Vec<Polygon> {
    if contour_mm.abs() < 1e-9 && hole_mm.abs() < 1e-9 {
        return polygons.to_vec();
    }
    let mut outers = Vec::new();
    let mut holes = Vec::new();
    for poly in polygons {
        if signed_contour_area_mm2(poly) < 0.0 {
            holes.push(poly.clone());
        } else {
            outers.push(poly.clone());
        }
    }
    let mut acc = if contour_mm.abs() < 1e-9 {
        outers
    } else {
        offset_polygons(&outers, contour_mm)
    };
    if acc.is_empty() {
        return polygons.to_vec();
    }
    if !holes.is_empty() {
        let hole_offs = if hole_mm.abs() < 1e-9 {
            holes
        } else {
            offset_polygons(&holes, hole_mm)
        };
        acc = difference_polygons(&acc, &hole_offs);
    }
    union_polygons(&acc)
}

fn compensate_circles(polygons: &[Polygon], extra_mm: f64) -> Vec<Polygon> {
    if extra_mm.abs() < 1e-9 {
        return polygons.to_vec();
    }
    let mut holes = Vec::new();
    let mut outers = Vec::new();
    for poly in polygons {
        if signed_contour_area_mm2(poly) < 0.0 && ring_is_circular(poly) {
            holes.push(poly.clone());
        } else {
            outers.push(poly.clone());
        }
    }
    if holes.is_empty() {
        return polygons.to_vec();
    }
    let grown = offset_polygons(&holes, extra_mm);
    difference_polygons(&outers, &grown)
}

fn ring_is_circular(poly: &Polygon) -> bool {
    if poly.len() < 8 {
        return false;
    }
    let n = poly.len() as f64;
    let cx = poly.iter().map(|p| p.to_mm().0).sum::<f64>() / n;
    let cy = poly.iter().map(|p| p.to_mm().1).sum::<f64>() / n;
    let radii: Vec<f64> = poly
        .iter()
        .map(|p| {
            let (x, y) = p.to_mm();
            ((x - cx).powi(2) + (y - cy).powi(2)).sqrt()
        })
        .collect();
    let mean = radii.iter().sum::<f64>() / radii.len() as f64;
    if mean < 0.4 {
        return false;
    }
    radii.iter().all(|r| (r - mean).abs() <= 0.08 * mean)
}

pub(crate) fn contour_area_mm2(poly: &Polygon) -> f64 {
    signed_contour_area_mm2(poly).abs()
}

fn signed_contour_area_mm2(poly: &Polygon) -> f64 {
    if poly.len() < 3 {
        return 0.0;
    }
    let mut acc = 0.0;
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        let (ax, ay) = a.to_mm();
        let (bx, by) = b.to_mm();
        acc += ax * by - bx * ay;
    }
    acc * 0.5
}

#[cfg(test)]
mod tests {
    use super::*;
    use elysian_config::{
        BrimType, DraftShield, EnsureVerticalShellThickness, FuzzySkinType, InfillPattern,
        SeamPosition, SliceSettings, SupportBasePattern, SupportInterfacePattern, SupportType,
        SurfacePattern, TopOneWallType, WallGenerator,
    };
    use elysian_geom::TriangleMesh;

    #[test]
    fn cube_layer_count() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings::default();
        let result = slice_mesh(&mesh, &settings).unwrap();
        assert!(
            (90..=105).contains(&result.layers.len()),
            "layers={}",
            result.layers.len()
        );
        let mid = &result.layers[result.layers.len() / 2];
        assert!(mid.perimeters().next().is_some());
        assert!(!mid.infill.is_empty());
        assert_eq!(mid.outer_walls.len(), 1);
        assert!(!mid.inner_walls.is_empty());
    }

    #[test]
    fn arachne_thin_wall_keeps_centerline() {
        let mesh = TriangleMesh::aabb_box(glam::Vec3::ZERO, glam::Vec3::new(0.7, 20.0, 10.0));
        let classic = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            wall_loops: 2,
            wall_generator: WallGenerator::Classic,
            ..SliceSettings::default()
        };
        let mut arachne = classic.clone();
        arachne.wall_generator = WallGenerator::Arachne;
        let a = slice_mesh(&mesh, &classic).unwrap();
        let b = slice_mesh(&mesh, &arachne).unwrap();
        let mid_a = &a.layers[a.layers.len() / 2];
        let mid_b = &b.layers[b.layers.len() / 2];
        assert_eq!(mid_a.outer_walls.len(), 1);
        assert!(mid_a.inner_walls.is_empty());
        assert!(
            !mid_a.gap_infill.is_empty(),
            "classic leftover should be gap fill"
        );
        assert!(mid_b.gap_infill.is_empty());
        assert_eq!(mid_b.outer_walls.len(), 1);
        assert!(
            !mid_b.inner_walls.is_empty(),
            "arachne should keep a leftover centerline on a 0.7 mm wall"
        );
        let classic_len = polyline_len_mm(&mid_a.outer_walls) + polyline_len_mm(&mid_a.inner_walls);
        let arachne_len = polyline_len_mm(&mid_b.outer_walls) + polyline_len_mm(&mid_b.inner_walls);
        assert!(
            arachne_len > classic_len * 1.4,
            "thin wall arachne={arachne_len} classic={classic_len}"
        );
        let cube = TriangleMesh::cube(20.0);
        let thick_a = slice_mesh(&cube, &classic).unwrap();
        let thick_b = slice_mesh(&cube, &arachne).unwrap();
        let t_a = &thick_a.layers[thick_a.layers.len() / 2];
        let t_b = &thick_b.layers[thick_b.layers.len() / 2];
        assert_eq!(t_a.outer_walls.len(), t_b.outer_walls.len());
        assert_eq!(t_a.inner_walls.len(), t_b.inner_walls.len());
    }

    #[test]
    fn detect_thin_wall_extracts_narrow_island() {
        let mesh = TriangleMesh::aabb_box(glam::Vec3::ZERO, glam::Vec3::new(0.7, 20.0, 10.0));
        let off = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            wall_loops: 2,
            wall_generator: WallGenerator::Classic,
            ..SliceSettings::default()
        };
        let mut on = off.clone();
        on.detect_thin_wall = true;
        let a = slice_mesh(&mesh, &off).unwrap();
        let b = slice_mesh(&mesh, &on).unwrap();
        let mid_a = &a.layers[a.layers.len() / 2];
        let mid_b = &b.layers[b.layers.len() / 2];
        assert_eq!(mid_a.outer_walls.len(), 1);
        assert!(
            !mid_b.outer_walls.is_empty(),
            "C++ detect_thin_wall emits external-perimeter centerlines"
        );
        assert!(
            mid_b.inner_walls.is_empty(),
            "offset2 drops a 0.7 mm island that cannot hold two line widths"
        );
        let cube = TriangleMesh::cube(20.0);
        let thick_a = slice_mesh(&cube, &off).unwrap();
        let thick_b = slice_mesh(&cube, &on).unwrap();
        let t_a = &thick_a.layers[thick_a.layers.len() / 2];
        let t_b = &thick_b.layers[thick_b.layers.len() / 2];
        assert_eq!(t_a.outer_walls.len(), t_b.outer_walls.len());
        assert_eq!(t_a.inner_walls.len(), t_b.inner_walls.len());
    }

    #[test]
    fn two_walls_more_than_one() {
        let mesh = TriangleMesh::cube(20.0);
        let one = SliceSettings {
            wall_loops: 1,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let mut two = one.clone();
        two.wall_loops = 2;
        let a = slice_mesh(&mesh, &one).unwrap();
        let b = slice_mesh(&mesh, &two).unwrap();
        let mid_a = &a.layers[a.layers.len() / 2];
        let mid_b = &b.layers[b.layers.len() / 2];
        assert!(mid_a.inner_walls.is_empty());
        assert!(!mid_b.inner_walls.is_empty());
    }

    #[test]
    fn alternate_extra_wall_thickens_odd_layers() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            wall_loops: 2,
            alternate_extra_wall: true,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let even = &result.layers[2];
        let odd = &result.layers[3];
        assert_eq!(even.inner_walls.len(), 1);
        assert_eq!(odd.inner_walls.len(), 2);
        assert_eq!(result.layers[0].inner_walls.len(), 1);
    }

    #[test]
    fn one_wall_topmost_drops_last_layer_inner_walls() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            top_one_wall: TopOneWallType::Topmost,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let n = result.layers.len();
        let last = &result.layers[n - 1];
        let mid = &result.layers[n / 2];
        assert!(!last.outer_walls.is_empty());
        assert!(last.inner_walls.is_empty());
        assert!(!mid.inner_walls.is_empty());
        assert!(!last.top_surface.is_empty());
    }

    #[test]
    fn only_one_wall_first_layer_drops_first_inner_walls() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            wall_loops: 2,
            top_one_wall: TopOneWallType::None,
            only_one_wall_first_layer: true,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let first = &result.layers[0];
        let mid = &result.layers[result.layers.len() / 2];
        assert!(!first.outer_walls.is_empty());
        assert!(
            first.inner_walls.is_empty(),
            "C++ only_one_wall_first_layer drops inner walls on layer 0"
        );
        assert!(!mid.inner_walls.is_empty());
    }

    #[test]
    fn one_wall_all_top_opens_terrace() {
        let mut mesh = TriangleMesh::aabb_box(glam::Vec3::ZERO, glam::Vec3::new(20.0, 20.0, 10.0));
        mesh.append(&TriangleMesh::aabb_box(
            glam::Vec3::new(5.0, 5.0, 10.0),
            glam::Vec3::new(15.0, 15.0, 20.0),
        ));
        let settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            wall_loops: 2,
            ..SliceSettings::default()
        };
        let mut none = settings.clone();
        none.top_one_wall = TopOneWallType::None;
        let mut all_top = settings.clone();
        all_top.top_one_wall = TopOneWallType::AllTop;
        let a = slice_mesh(&mesh, &none).unwrap();
        let b = slice_mesh(&mesh, &all_top).unwrap();
        let terrace = a
            .layers
            .iter()
            .position(|l| (l.print_z_mm - 10.0).abs() < 0.15)
            .expect("layer at the 10 mm step");
        assert!(
            !a.layers[terrace].inner_walls.is_empty(),
            "full walls on the terrace without the option"
        );
        let none_inner = polyline_len_mm(&a.layers[terrace].inner_walls);
        let all_inner = polyline_len_mm(&b.layers[terrace].inner_walls);
        assert!(
            all_inner < none_inner * 0.7,
            "AllTop should skip terrace inner walls: {all_inner} vs {none_inner}"
        );
        let last = b.layers.last().unwrap();
        assert!(last.inner_walls.is_empty());
        assert!(!last.outer_walls.is_empty());
    }

    #[test]
    fn fuzzy_skin_jitters_outer_walls_not_first_layer() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let plain = slice_mesh(&mesh, &settings).unwrap();
        settings.fuzzy_skin = FuzzySkinType::External;
        let fuzzy = slice_mesh(&mesh, &settings).unwrap();
        let mid = plain.layers.len() / 2;
        let plain_n: usize = plain.layers[mid].outer_walls.iter().map(|p| p.len()).sum();
        let fuzzy_n: usize = fuzzy.layers[mid].outer_walls.iter().map(|p| p.len()).sum();
        assert!(
            fuzzy_n > plain_n * 5,
            "mid outer wall should gain jitter points: {fuzzy_n} vs {plain_n}"
        );
        let first_plain: usize = plain.layers[0].outer_walls.iter().map(|p| p.len()).sum();
        let first_fuzzy: usize = fuzzy.layers[0].outer_walls.iter().map(|p| p.len()).sum();
        assert_eq!(
            first_plain, first_fuzzy,
            "first layer stays unfuzzed unless fuzzy_skin_first_layer"
        );
        let inner_plain: usize = plain.layers[mid].inner_walls.iter().map(|p| p.len()).sum();
        let inner_fuzzy: usize = fuzzy.layers[mid].inner_walls.iter().map(|p| p.len()).sum();
        assert_eq!(
            inner_plain, inner_fuzzy,
            "External leaves inner walls alone"
        );
        let again = slice_mesh(&mesh, &settings).unwrap();
        assert_eq!(
            fuzzy.layers[mid].outer_walls, again.layers[mid].outer_walls,
            "seeded noise is stable"
        );
    }

    #[test]
    fn fuzzy_all_walls_jitters_inner_loops() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let plain = slice_mesh(&mesh, &settings).unwrap();
        settings.fuzzy_skin = FuzzySkinType::AllWalls;
        let fuzzy = slice_mesh(&mesh, &settings).unwrap();
        let mid = plain.layers.len() / 2;
        let inner_plain: usize = plain.layers[mid].inner_walls.iter().map(|p| p.len()).sum();
        let inner_fuzzy: usize = fuzzy.layers[mid].inner_walls.iter().map(|p| p.len()).sum();
        assert!(
            inner_fuzzy > inner_plain * 3,
            "AllWalls should jitter inner walls: {inner_fuzzy} vs {inner_plain}"
        );
    }

    #[test]
    fn rear_seam_on_outer_wall() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            seam: SeamPosition::Rear,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let mid = &result.layers[result.layers.len() / 2];
        let start_y = mid.outer_walls[0][0].to_mm().1;
        let max_y = mid.outer_walls[0]
            .iter()
            .map(|p| p.to_mm().1)
            .fold(f64::MIN, f64::max);
        assert!(
            (start_y - max_y).abs() < 0.05,
            "start_y={start_y} max_y={max_y}"
        );
    }

    #[test]
    fn seam_away_from_overhangs_keeps_rear_on_supported_cube() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            seam: SeamPosition::Rear,
            seam_placement_away_from_overhangs: true,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let mid = &result.layers[result.layers.len() / 2];
        let start_y = mid.outer_walls[0][0].to_mm().1;
        let max_y = mid.outer_walls[0]
            .iter()
            .map(|p| p.to_mm().1)
            .fold(f64::MIN, f64::max);
        assert!(
            (start_y - max_y).abs() < 0.05,
            "supported cube should keep rear: start_y={start_y} max_y={max_y}"
        );
    }

    #[test]
    fn seam_away_from_overhangs_leaves_rear_off_a_y_tab() {
        let mut mesh = TriangleMesh::cube(20.0);
        mesh.append(&TriangleMesh::aabb_box(
            glam::Vec3::new(6.0, 20.0, 8.0),
            glam::Vec3::new(14.0, 24.0, 12.0),
        ));
        let mut settings = SliceSettings {
            seam: SeamPosition::Rear,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let on_overhang = slice_mesh(&mesh, &settings).unwrap();
        settings.seam_placement_away_from_overhangs = true;
        let away = slice_mesh(&mesh, &settings).unwrap();
        let tab_y = |layers: &[Layer]| {
            layers
                .iter()
                .find(|layer| {
                    layer
                        .outer_walls
                        .iter()
                        .flatten()
                        .any(|p| p.to_mm().1 > 20.5)
                })
                .expect("tab layers")
                .outer_walls[0][0]
                .to_mm()
                .1
        };
        let hang_y = tab_y(&on_overhang.layers);
        let away_y = tab_y(&away.layers);
        assert!(
            hang_y > 20.5,
            "rear without the flag should sit on the tab, got {hang_y}"
        );
        assert!(
            away_y <= 20.5,
            "C++ seam_placement_away_from_overhangs should keep rear on the cube, got {away_y}"
        );
    }

    #[test]
    fn cube_gets_skirt_not_support() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings::default();
        let result = slice_mesh(&mesh, &settings).unwrap();
        let first = &result.layers[0];
        assert_eq!(first.skirt.len(), settings.skirt_loops as usize);
        assert!(first.brim.is_empty());
        assert!(result.layers.iter().all(|l| l.support.is_empty()));
        assert!(result.layers[1..].iter().all(|l| l.skirt.is_empty()));
    }

    #[test]
    fn skirt_height_copies_loops_onto_early_layers() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            skirt_height: 3,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let n = settings.skirt_loops as usize;
        assert_eq!(result.layers[0].skirt.len(), n);
        assert_eq!(result.layers[1].skirt.len(), n);
        assert_eq!(result.layers[2].skirt.len(), n);
        assert!(result.layers[3].skirt.is_empty());
    }

    #[test]
    fn skirt_height_zero_disables_skirt() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            skirt_loops: 2,
            skirt_height: 0,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        assert!(result.layers.iter().all(|l| l.skirt.is_empty()));
    }

    #[test]
    fn draft_shield_enabled_copies_skirt_onto_every_layer() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            draft_shield: DraftShield::Enabled,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let n = settings.skirt_loops as usize;
        assert!(result.layers.len() > 10);
        assert!(result.layers.iter().all(|l| l.skirt.len() == n));
    }

    #[test]
    fn ooze_prevention_copies_skirt_onto_every_layer_with_two_filaments() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            ooze_prevention: true,
            filament_count: 2,
            skirt_height: 1,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let n = settings.skirt_loops as usize;
        assert!(result.layers.len() > 10);
        assert!(result.layers.iter().all(|l| l.skirt.len() == n));
        settings.filament_count = 1;
        let single = slice_mesh(&mesh, &settings).unwrap();
        assert_eq!(single.layers[0].skirt.len(), n);
        assert!(single.layers[1..].iter().all(|l| l.skirt.is_empty()));
    }

    #[test]
    fn ooze_prevention_without_skirt_loops_emits_nothing() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            ooze_prevention: true,
            filament_count: 2,
            skirt_loops: 0,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        assert!(result.layers.iter().all(|l| l.skirt.is_empty()));
    }

    #[test]
    fn draft_shield_limited_height_zero_keeps_first_layer() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            skirt_height: 0,
            draft_shield: DraftShield::Limited,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        assert_eq!(result.layers[0].skirt.len(), settings.skirt_loops as usize);
        assert!(result.layers[1..].iter().all(|l| l.skirt.is_empty()));
    }

    #[test]
    fn brim_loops_scale_with_width() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            skirt_loops: 0,
            brim_type: BrimType::OuterOnly,
            ..SliceSettings::default()
        };
        settings.brim_width_mm = settings.line_width_mm * 3.0;
        let result = slice_mesh(&mesh, &settings).unwrap();
        assert_eq!(result.layers[0].brim.len(), 3);
        settings.brim_object_gap_mm = 0.4;
        let gapped = slice_mesh(&mesh, &settings).unwrap();
        assert_eq!(gapped.layers[0].brim.len(), 3);
        settings.brim_type = BrimType::NoBrim;
        let skipped = slice_mesh(&mesh, &settings).unwrap();
        assert!(
            skipped.layers[0].brim.is_empty(),
            "C++ brim_type no_brim skips loops even when brim_width > 0"
        );
    }

    #[test]
    fn draft_shield_trims_brim_that_would_cross_skirt() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            line_width_mm: 0.5,
            initial_layer_line_width_mm: 0.0,
            brim_type: BrimType::OuterOnly,
            brim_width_mm: 5.0,
            skirt_loops: 1,
            skirt_distance_mm: 2.0,
            draft_shield: DraftShield::Enabled,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        assert!(!result.layers[0].brim.is_empty());
        assert_eq!(result.layers[0].skirt.len(), 1);
        settings.draft_shield = DraftShield::Disabled;
        settings.skirt_loops = 0;
        let unshielded = slice_mesh(&mesh, &settings).unwrap();
        let shielded_len: usize = result.layers[0].brim.iter().map(|p| p.len()).sum();
        let full_len: usize = unshielded.layers[0].brim.iter().map(|p| p.len()).sum();
        assert!(
            shielded_len < full_len,
            "draft-shield brim should lose the rings under the skirt: shielded={shielded_len} full={full_len}"
        );
    }

    #[test]
    fn cube_has_no_lift_overhangs() {
        let mesh = TriangleMesh::cube(20.0);
        let result = slice_mesh(&mesh, &SliceSettings::default()).unwrap();
        assert!(result.layers[0].lift_overhangs.is_empty());
        assert!(
            result.layers.iter().all(|l| l.lift_overhangs.is_empty()),
            "vertical cube walls should not register as lift overhangs"
        );
    }

    #[test]
    fn overhang_table_has_lift_overhangs() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let settings = SliceSettings {
            enable_support: false,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let winged: Vec<&Layer> = result
            .layers
            .iter()
            .filter(|l| !l.lift_overhangs.is_empty())
            .collect();
        assert_eq!(
            winged.len(),
            1,
            "only the pillar→slab transition should mark loverhangs, got {}",
            winged.len()
        );
        let z = winged[0].print_z_mm;
        assert!(
            (7.5..=9.0).contains(&z),
            "overhang layer should sit at the slab, print_z={z}"
        );
        let area: f64 = winged[0].lift_overhangs.iter().map(contour_area_mm2).sum();
        assert!(
            area > 100.0,
            "expected a wing-sized overhang region, area={area}"
        );
    }

    #[test]
    fn table_overhang_gets_classic_support() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let settings = SliceSettings {
            enable_support: true,
            support_type: SupportType::Classic,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let support_layers = result
            .layers
            .iter()
            .filter(|l| !l.support.is_empty() || !l.support_interface.is_empty())
            .count();
        assert!(
            support_layers >= 10,
            "expected support under the slab, got {support_layers} layers"
        );
        let cube = slice_mesh(&TriangleMesh::cube(20.0), &settings).unwrap();
        assert!(cube
            .layers
            .iter()
            .all(|l| l.support.is_empty() && l.support_interface.is_empty()));
    }

    #[test]
    fn build_plate_only_skips_overhangs_above_the_model() {
        let mesh = TriangleMesh::pedestal_cap(20.0, 6.0, 16.0, 4.0, 8.0, 4.0);
        let mut settings = SliceSettings {
            enable_support: true,
            support_type: SupportType::Classic,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let on_model = support_fill_layers(&slice_mesh(&mesh, &settings).unwrap());
        settings.support_on_build_plate_only = true;
        let plate_only = support_fill_layers(&slice_mesh(&mesh, &settings).unwrap());
        assert!(
            on_model >= 8,
            "cap overhangs should rest on the model without the flag, got {on_model}"
        );
        assert!(
            plate_only < on_model / 2,
            "C++ buildplate_covered should drop cap overhangs above the base: on_model={on_model} plate_only={plate_only}"
        );
    }

    #[test]
    fn support_interface_bottom_layers_cover_in_model_floor() {
        let mesh = TriangleMesh::pedestal_cap(20.0, 6.0, 16.0, 4.0, 8.0, 4.0);
        let mut settings = support_beam_settings();
        let none = slice_mesh(&mesh, &settings).unwrap();
        settings.support_interface_bottom_layers = 2;
        let floors = slice_mesh(&mesh, &settings).unwrap();
        let interface_layers = |sliced: &SliceResult| {
            sliced
                .layers
                .iter()
                .filter(|l| !l.support_interface.is_empty())
                .count()
        };
        let a = interface_layers(&none);
        let b = interface_layers(&floors);
        assert!(
            b > a,
            "C++ support_interface_bottom_layers should hatch in-model floors: none={a} floors={b}"
        );
        settings.support_type = SupportType::Tree;
        settings.support_interface_bottom_layers = 0;
        let tree_none = slice_mesh(&mesh, &settings).unwrap();
        settings.support_interface_bottom_layers = 2;
        let tree_floors = slice_mesh(&mesh, &settings).unwrap();
        assert_eq!(
            interface_layers(&tree_none),
            interface_layers(&tree_floors),
            "C++ tree hardcodes bottom interface layers to 0"
        );
    }

    #[test]
    fn support_bottom_interface_spacing_densifies_floor() {
        let mesh = TriangleMesh::pedestal_cap(20.0, 6.0, 16.0, 4.0, 8.0, 4.0);
        let mut settings = support_beam_settings();
        settings.support_interface_bottom_layers = 2;
        settings.support_bottom_interface_spacing_mm = 0.0;
        let solid = slice_mesh(&mesh, &settings).unwrap();
        settings.support_bottom_interface_spacing_mm = 2.0;
        let coarse = slice_mesh(&mesh, &settings).unwrap();
        let interface_len = |sliced: &SliceResult| {
            sliced
                .layers
                .iter()
                .map(|l| l.support_interface.len())
                .sum::<usize>()
        };
        let a = interface_len(&solid);
        let b = interface_len(&coarse);
        assert!(
            a > b,
            "C++ support_bottom_interface_spacing 0 should densify floors vs 2 mm: solid={a} coarse={b}"
        );
    }

    fn highest_support_print_z(result: &SliceResult) -> Option<f64> {
        result
            .layers
            .iter()
            .filter(|l| !l.support.is_empty() || !l.support_interface.is_empty())
            .map(|l| l.print_z_mm)
            .max_by(|a, b| a.total_cmp(b))
    }

    #[test]
    fn support_top_z_distance_leaves_air_gap() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        for ty in [SupportType::Classic, SupportType::Tree] {
            let mut zero = support_beam_settings();
            zero.support_type = ty;
            zero.support_top_z_distance_mm = 0.0;
            zero.support_bottom_z_distance_mm = 0.0;
            let mut gap = zero.clone();
            gap.support_top_z_distance_mm = 0.2;
            let mut wide = zero.clone();
            wide.support_top_z_distance_mm = 0.6;
            let z0 = highest_support_print_z(&slice_mesh(&mesh, &zero).unwrap());
            let z1 = highest_support_print_z(&slice_mesh(&mesh, &gap).unwrap());
            let z2 = highest_support_print_z(&slice_mesh(&mesh, &wide).unwrap());
            assert!(
                z0.is_some() && z1.is_some() && z2.is_some(),
                "{ty:?}: expected support under the slab"
            );
            let z0 = z0.unwrap();
            let z1 = z1.unwrap();
            let z2 = z2.unwrap();
            assert!(
                z1 < z0 - 0.05,
                "{ty:?}: C++ support_top_z_distance 0.2 should drop the contact below soluble: soluble={z0} gap={z1}"
            );
            assert!(
                z2 < z1 - 0.15,
                "{ty:?}: a 0.6 mm top gap should sit below the 0.2 mm contact: gap={z1} wide={z2}"
            );
        }
    }

    #[test]
    fn support_bottom_z_distance_leaves_air_gap_on_model() {
        let mesh = TriangleMesh::pedestal_cap(20.0, 6.0, 16.0, 4.0, 8.0, 4.0);
        let mut tight = support_beam_settings();
        tight.support_top_z_distance_mm = 0.0;
        tight.support_bottom_z_distance_mm = 0.0;
        tight.support_on_build_plate_only = false;
        let mut gapped = tight.clone();
        gapped.support_bottom_z_distance_mm = 0.6;
        let a = support_fill_layers(&slice_mesh(&mesh, &tight).unwrap());
        let b = support_fill_layers(&slice_mesh(&mesh, &gapped).unwrap());
        assert!(
            a >= 8,
            "cap support should rest on the pedestal without a bottom gap, got {a}"
        );
        assert!(
            b < a,
            "C++ support_bottom_z_distance should skip in-model landing layers: tight={a} gapped={b}"
        );
    }

    #[test]
    fn build_plate_only_still_supports_table_overhang() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let settings = SliceSettings {
            enable_support: true,
            support_type: SupportType::Classic,
            support_on_build_plate_only: true,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let n = support_fill_layers(&slice_mesh(&mesh, &settings).unwrap());
        assert!(
            n >= 10,
            "slab wings sit outside the pillar silhouette, got {n}"
        );
    }

    #[test]
    fn table_overhang_gets_tree_support() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let tree = SliceSettings {
            enable_support: true,
            support_type: SupportType::Tree,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let mut classic = tree.clone();
        classic.support_type = SupportType::Classic;
        let a = slice_mesh(&mesh, &tree).unwrap();
        let b = slice_mesh(&mesh, &classic).unwrap();
        let tree_layers = a
            .layers
            .iter()
            .filter(|l| !l.support.is_empty() || !l.support_interface.is_empty())
            .count();
        assert!(
            tree_layers >= 10,
            "expected tree trunks under the slab, got {tree_layers} layers"
        );
        assert!(!a.layers[0].support.is_empty() || !a.layers[0].support_interface.is_empty());
        let region_area = |layers: &[Layer]| {
            layers
                .iter()
                .map(|l| l.support_region.iter().map(contour_area_mm2).sum::<f64>())
                .sum::<f64>()
        };
        let tree_area = region_area(&a.layers);
        let classic_area = region_area(&b.layers);
        assert!(
            tree_area < classic_area * 0.5,
            "tree footprint {tree_area} should be smaller than classic columns {classic_area}"
        );
        let cube = slice_mesh(&TriangleMesh::cube(20.0), &tree).unwrap();
        assert!(cube
            .layers
            .iter()
            .all(|l| l.support.is_empty() && l.support_interface.is_empty()));
    }

    fn support_beam_settings() -> SliceSettings {
        SliceSettings {
            enable_support: true,
            support_type: SupportType::Classic,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        }
    }

    #[test]
    fn max_bridge_length_skips_short_beam() {
        let mesh = TriangleMesh::bridge_beam(8.0, 8.0, 6.0, 2.0);
        for ty in [SupportType::Classic, SupportType::Tree] {
            let mut keep = support_beam_settings();
            keep.support_type = ty;
            keep.max_bridge_length_mm = 0.0;
            let mut skip = keep.clone();
            skip.max_bridge_length_mm = 10.0;
            let kept = support_fill_layers(&slice_mesh(&mesh, &keep).unwrap());
            let skipped = support_fill_layers(&slice_mesh(&mesh, &skip).unwrap());
            assert!(
                kept >= 8,
                "{ty:?}: BBL max_bridge_length 0 should support the 6 mm span, got {kept}"
            );
            assert!(
                skipped < kept / 2,
                "{ty:?}: C++ max_bridge_length 10 should drop the short bridge: kept={kept} skipped={skipped}"
            );
        }
    }

    #[test]
    fn max_bridge_length_keeps_table_cantilever() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut settings = support_beam_settings();
        settings.max_bridge_length_mm = 10.0;
        let n = support_fill_layers(&slice_mesh(&mesh, &settings).unwrap());
        assert!(
            n >= 10,
            "table wings are one-sided cantilevers, got {n} support layers"
        );
    }

    #[test]
    fn bridge_no_support_skips_long_beam() {
        let mesh = TriangleMesh::bridge_beam(8.0, 8.0, 20.0, 2.0);
        let mut keep = support_beam_settings();
        keep.max_bridge_length_mm = 10.0;
        let mut skip = keep.clone();
        skip.bridge_no_support = true;
        let kept = support_fill_layers(&slice_mesh(&mesh, &keep).unwrap());
        let skipped = support_fill_layers(&slice_mesh(&mesh, &skip).unwrap());
        assert!(
            kept >= 8,
            "20 mm span is longer than max_bridge_length 10, got {kept}"
        );
        assert!(
            skipped < kept / 2,
            "C++ bridge_no_support drops every two-sided bridge: kept={kept} skipped={skipped}"
        );
    }

    #[test]
    fn small_overhang_filter_drops_thin_tab() {
        let mesh = TriangleMesh::cube_with_tab(20.0, 0.6, 8.0, 8.0, 2.0);
        let mut keep = support_beam_settings();
        keep.support_remove_small_overhang = false;
        keep.support_xy_distance_mm = 0.0;
        let mut skip = keep.clone();
        skip.support_remove_small_overhang = true;
        let kept = support_fill_layers(&slice_mesh(&mesh, &keep).unwrap());
        let skipped = support_fill_layers(&slice_mesh(&mesh, &skip).unwrap());
        assert!(
            kept >= 1,
            "a 0.6 mm tab should still be supportable with the filter off, got {kept}"
        );
        assert!(
            skipped < kept,
            "C++ support_remove_small_overhang should drop the thin tab: kept={kept} skipped={skipped}"
        );
    }

    #[test]
    fn small_overhang_filter_keeps_table_cantilever() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut settings = support_beam_settings();
        settings.support_remove_small_overhang = true;
        let n = support_fill_layers(&slice_mesh(&mesh, &settings).unwrap());
        assert!(
            n >= 10,
            "C++ keeps cantilevers farther than 3 mm, got {n} support layers"
        );
    }

    fn interface_has_ring(paths: &[Polyline]) -> bool {
        paths.iter().any(|path| {
            if path.len() < 4 {
                return false;
            }
            let mut min_x = f64::MAX;
            let mut max_x = f64::MIN;
            let mut min_y = f64::MAX;
            let mut max_y = f64::MIN;
            for p in path {
                let (x, y) = p.to_mm();
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
            max_x - min_x > 1.0 && max_y - min_y > 1.0
        })
    }

    #[test]
    fn support_interface_loop_pattern_covers_contact() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        for ty in [SupportType::Classic, SupportType::Tree] {
            let mut hatch = support_beam_settings();
            hatch.support_type = ty;
            hatch.support_interface_loop_pattern = false;
            let mut loops = hatch.clone();
            loops.support_interface_loop_pattern = true;
            let a = slice_mesh(&mesh, &hatch).unwrap();
            let b = slice_mesh(&mesh, &loops).unwrap();
            let hatch_if: Vec<_> = a
                .layers
                .iter()
                .flat_map(|l| l.support_interface.iter())
                .cloned()
                .collect();
            let loop_if: Vec<_> = b
                .layers
                .iter()
                .flat_map(|l| l.support_interface.iter())
                .cloned()
                .collect();
            assert!(
                !hatch_if.is_empty() && !loop_if.is_empty(),
                "{ty:?}: expected interface under the slab"
            );
            assert!(
                !interface_has_ring(&hatch_if),
                "{ty:?}: BBL default hatch should stay scanlines"
            );
            assert!(
                interface_has_ring(&loop_if),
                "{ty:?}: C++ support_interface_loop_pattern should cover contact with loops"
            );
        }
    }

    #[test]
    fn support_interface_pattern_concentric_and_grid() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        for ty in [SupportType::Classic, SupportType::Tree] {
            let mut auto = support_beam_settings();
            auto.support_type = ty;
            let mut concentric = auto.clone();
            concentric.support_interface_pattern = SupportInterfacePattern::Concentric;
            let mut grid = auto.clone();
            grid.support_interface_pattern = SupportInterfacePattern::Grid;
            let a = slice_mesh(&mesh, &auto).unwrap();
            let c = slice_mesh(&mesh, &concentric).unwrap();
            let g = slice_mesh(&mesh, &grid).unwrap();
            let auto_if: Vec<_> = a
                .layers
                .iter()
                .flat_map(|l| l.support_interface.iter())
                .cloned()
                .collect();
            let conc_if: Vec<_> = c
                .layers
                .iter()
                .flat_map(|l| l.support_interface.iter())
                .cloned()
                .collect();
            let grid_if: Vec<_> = g
                .layers
                .iter()
                .flat_map(|l| l.support_interface.iter())
                .cloned()
                .collect();
            assert!(
                !auto_if.is_empty() && !conc_if.is_empty() && !grid_if.is_empty(),
                "{ty:?}: expected interface under the slab"
            );
            assert!(
                !interface_has_ring(&auto_if),
                "{ty:?}: BBL auto interface should stay scanlines"
            );
            assert!(
                interface_has_ring(&conc_if),
                "{ty:?}: C++ concentric interface should cover contact with loops"
            );
            let grid_n = grid_if.len();
            let auto_n = auto_if.len();
            assert!(
                grid_n > auto_n,
                "{ty:?}: grid should add the cross hatch: grid={grid_n} auto={auto_n}"
            );
        }
    }

    #[test]
    fn support_base_honeycomb_spans_columns() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut hatch = support_beam_settings();
        hatch.support_base_pattern = SupportBasePattern::Default;
        let mut hex = hatch.clone();
        hex.support_base_pattern = SupportBasePattern::Honeycomb;
        let a = slice_mesh(&mesh, &hatch).unwrap();
        let b = slice_mesh(&mesh, &hex).unwrap();
        let hatch_paths: Vec<_> = a
            .layers
            .iter()
            .flat_map(|l| l.support.iter())
            .cloned()
            .collect();
        let hex_paths: Vec<_> = b
            .layers
            .iter()
            .flat_map(|l| l.support.iter())
            .cloned()
            .collect();
        assert!(
            !hatch_paths.is_empty() && !hex_paths.is_empty(),
            "expected classic columns under the slab"
        );
        assert!(
            !interface_has_ring(&hatch_paths),
            "BBL default support_base_pattern should stay scanlines"
        );
        assert!(
            interface_has_ring(&hex_paths),
            "C++ honeycomb support should zigzag in X and Y"
        );
    }

    #[test]
    fn support_base_hollow_skips_column_fill() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut filled = support_beam_settings();
        filled.support_base_pattern = SupportBasePattern::Default;
        let mut hollow = filled.clone();
        hollow.support_base_pattern = SupportBasePattern::None;
        let a = slice_mesh(&mesh, &filled).unwrap();
        let b = slice_mesh(&mesh, &hollow).unwrap();
        let base_n = |layers: &[Layer]| layers.iter().filter(|l| !l.support.is_empty()).count();
        let if_n = |layers: &[Layer]| {
            layers
                .iter()
                .filter(|l| !l.support_interface.is_empty())
                .count()
        };
        assert!(
            base_n(&a.layers) >= 8,
            "default classic columns should fill the pillar, got {}",
            base_n(&a.layers)
        );
        assert_eq!(
            base_n(&b.layers),
            0,
            "C++ hollow support_base_pattern should skip base fill"
        );
        assert!(
            if_n(&b.layers) >= 1,
            "hollow still prints the interface under the slab, got {}",
            if_n(&b.layers)
        );
    }

    #[test]
    fn tree_support_base_honeycomb_fills_trunks() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut hollow = support_beam_settings();
        hollow.support_type = SupportType::Tree;
        hollow.support_base_pattern = SupportBasePattern::Default;
        let mut hex = hollow.clone();
        hex.support_base_pattern = SupportBasePattern::Honeycomb;
        let trunk = |result: &SliceResult| -> Vec<Polyline> {
            result
                .layers
                .iter()
                .skip(1)
                .flat_map(|l| l.support.iter())
                .cloned()
                .collect()
        };
        let a = trunk(&slice_mesh(&mesh, &hollow).unwrap());
        let b = trunk(&slice_mesh(&mesh, &hex).unwrap());
        assert!(
            !a.is_empty() && !b.is_empty(),
            "expected tree trunks under the slab"
        );
        assert!(
            b.len() > a.len(),
            "C++ honeycomb tree trunks should fill inside the disks: default={} hex={}",
            a.len(),
            b.len()
        );
    }

    #[test]
    fn tree_support_wall_count_sheath_and_infill_only() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut auto = support_beam_settings();
        auto.support_type = SupportType::Tree;
        auto.tree_support_wall_count = -1;
        let mut two = auto.clone();
        two.tree_support_wall_count = 2;
        let mut infill_only = auto.clone();
        infill_only.tree_support_wall_count = 0;
        infill_only.support_base_pattern_spacing_mm = 0.4;
        let trunk_n = |settings: &SliceSettings| {
            slice_mesh(&mesh, settings)
                .unwrap()
                .layers
                .iter()
                .skip(1)
                .map(|l| l.support.len())
                .sum::<usize>()
        };
        let auto_n = trunk_n(&auto);
        let two_n = trunk_n(&two);
        let zero_n = trunk_n(&infill_only);
        assert!(auto_n > 0, "auto tree should keep disk outlines");
        assert!(
            two_n > auto_n,
            "C++ tree_support_wall_count 2 should add an inner sheath: auto={auto_n} two={two_n}"
        );
        assert!(
            zero_n > 0,
            "wall_count 0 should still fill thick enough trunks, got {zero_n}"
        );
    }

    #[test]
    fn support_base_pattern_spacing_densifies_hatch() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut settings = support_beam_settings();
        let default_n = slice_mesh(&mesh, &settings)
            .unwrap()
            .layers
            .iter()
            .map(|l| l.support.len())
            .sum::<usize>();
        settings.support_base_pattern_spacing_mm = 2.5;
        let same_n = slice_mesh(&mesh, &settings)
            .unwrap()
            .layers
            .iter()
            .map(|l| l.support.len())
            .sum::<usize>();
        assert_eq!(
            default_n, same_n,
            "BBL 2.5 mm spacing should keep density hatch"
        );
        settings.support_base_pattern_spacing_mm = 5.0;
        let coarse = slice_mesh(&mesh, &settings)
            .unwrap()
            .layers
            .iter()
            .map(|l| l.support.len())
            .sum::<usize>();
        settings.support_base_pattern_spacing_mm = 0.8;
        let fine = slice_mesh(&mesh, &settings)
            .unwrap()
            .layers
            .iter()
            .map(|l| l.support.len())
            .sum::<usize>();
        assert!(
            fine > coarse,
            "tighter support_base_pattern_spacing should add hatch: coarse={coarse} fine={fine}"
        );
    }

    #[test]
    fn support_angle_rotates_column_hatch() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut settings = support_beam_settings();
        let a = slice_mesh(&mesh, &settings).unwrap();
        settings.support_angle_deg = 45.0;
        let b = slice_mesh(&mesh, &settings).unwrap();
        let paths = |layers: &[Layer]| -> Vec<Polyline> {
            layers
                .iter()
                .flat_map(|l| l.support.iter().chain(l.support_interface.iter()))
                .cloned()
                .collect()
        };
        let pa = paths(&a.layers);
        let pb = paths(&b.layers);
        assert!(!pa.is_empty() && !pb.is_empty(), "expected classic columns");
        assert_ne!(
            pa, pb,
            "C++ support_angle 45 should rotate hatch off the default 0°"
        );
    }

    #[test]
    fn support_interface_spacing_densifies_contact() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut settings = support_beam_settings();
        let default_n = slice_mesh(&mesh, &settings)
            .unwrap()
            .layers
            .iter()
            .map(|l| l.support_interface.len())
            .sum::<usize>();
        settings.support_interface_spacing_mm = 0.5;
        let same_n = slice_mesh(&mesh, &settings)
            .unwrap()
            .layers
            .iter()
            .map(|l| l.support_interface.len())
            .sum::<usize>();
        assert_eq!(
            default_n, same_n,
            "BBL 0.5 mm interface spacing should keep width×1.1 hatch"
        );
        settings.support_interface_spacing_mm = 2.0;
        let coarse = slice_mesh(&mesh, &settings)
            .unwrap()
            .layers
            .iter()
            .map(|l| l.support_interface.len())
            .sum::<usize>();
        settings.support_interface_spacing_mm = 0.0;
        let solid = slice_mesh(&mesh, &settings)
            .unwrap()
            .layers
            .iter()
            .map(|l| l.support_interface.len())
            .sum::<usize>();
        assert!(
            solid > coarse,
            "solid interface (spacing 0) should add hatch vs 2 mm: coarse={coarse} solid={solid}"
        );
    }

    #[test]
    fn support_ironing_covers_solid_interface() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut settings = support_beam_settings();
        let off = slice_mesh(&mesh, &settings).unwrap();
        assert!(
            off.layers.iter().all(|l| l.support_ironing.is_empty()),
            "BBL enable_support_ironing 0 should skip ironing"
        );
        settings.enable_support_ironing = true;
        settings.support_interface_spacing_mm = 0.0;
        let on = slice_mesh(&mesh, &settings).unwrap();
        assert!(
            on.layers.iter().any(|l| !l.support_ironing.is_empty()),
            "C++ support ironing should recross a solid interface"
        );
    }

    #[test]
    fn support_ironing_direction_rotates_hatch() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut settings = support_beam_settings();
        settings.enable_support_ironing = true;
        settings.support_interface_spacing_mm = 0.0;
        settings.support_angle_deg = 45.0;
        settings.support_ironing_direction_deg = 0.0;
        let along_zero = slice_mesh(&mesh, &settings).unwrap();
        settings.support_ironing_direction_deg = 45.0;
        let along_45 = slice_mesh(&mesh, &settings).unwrap();
        let hatch = |sliced: &SliceResult| {
            sliced
                .layers
                .iter()
                .find(|l| !l.support_ironing.is_empty())
                .map(|l| l.support_ironing.clone())
        };
        let a = hatch(&along_zero).expect("support ironing at 0");
        let b = hatch(&along_45).expect("support ironing at 45");
        assert!(!a.is_empty());
        assert_ne!(
            a, b,
            "C++ support_ironing_direction should rotate hatch, not support_angle"
        );
    }

    fn support_region_area_mm2(layers: &[Layer]) -> f64 {
        layers
            .iter()
            .map(|l| l.support_region.iter().map(contour_area_mm2).sum::<f64>())
            .sum()
    }

    #[test]
    fn support_expansion_grows_and_shrinks_columns() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut settings = support_beam_settings();
        let nominal = support_region_area_mm2(&slice_mesh(&mesh, &settings).unwrap().layers);
        settings.support_expansion_mm = 3.0;
        let grown = support_region_area_mm2(&slice_mesh(&mesh, &settings).unwrap().layers);
        settings.support_expansion_mm = -1.0;
        let shrunk = support_region_area_mm2(&slice_mesh(&mesh, &settings).unwrap().layers);
        assert!(
            grown > nominal * 1.1,
            "C++ support_expansion 3 mm should widen columns: nominal={nominal} grown={grown}"
        );
        assert!(
            shrunk < nominal * 0.95,
            "negative support_expansion should shrink columns: nominal={nominal} shrunk={shrunk}"
        );
        assert!(
            shrunk > 0.0,
            "a 1 mm shrink should still leave table-wing columns"
        );
    }

    #[test]
    fn support_first_layer_gap_shrinks_layer_zero() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut settings = support_beam_settings();
        settings.support_object_first_layer_gap_mm = 0.2;
        let tight = slice_mesh(&mesh, &settings).unwrap();
        settings.support_object_first_layer_gap_mm = 3.0;
        let wide = slice_mesh(&mesh, &settings).unwrap();
        let net0 = |layers: &[Layer]| {
            layers[0]
                .support_region
                .iter()
                .map(signed_contour_area_mm2)
                .sum::<f64>()
                .abs()
        };
        let a = net0(&tight.layers);
        let b = net0(&wide.layers);
        assert!(a > 0.0, "layer 0 should still have support at 0.2 mm gap");
        assert!(
            b < a * 0.9,
            "C++ support_object_first_layer_gap should trim layer-0 columns: tight={a} wide={b}"
        );
        let mid = tight.layers.len() / 2;
        let net_mid = |layers: &[Layer]| {
            layers[mid]
                .support_region
                .iter()
                .map(signed_contour_area_mm2)
                .sum::<f64>()
                .abs()
        };
        assert!(
            (net_mid(&tight.layers) - net_mid(&wide.layers)).abs() < 1.0,
            "upper layers still use support_object_xy_distance"
        );
    }

    #[test]
    fn tree_branch_distance_sparsifies_trunks() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut settings = support_beam_settings();
        settings.support_type = SupportType::Tree;
        settings.tree_branch_distance_mm = 1.0;
        let dense = slice_mesh(&mesh, &settings).unwrap();
        settings.tree_branch_distance_mm = 8.0;
        let sparse = slice_mesh(&mesh, &settings).unwrap();
        let dense_area = support_region_area_mm2(&dense.layers);
        let sparse_area = support_region_area_mm2(&sparse.layers);
        assert!(
            dense_area > sparse_area * 1.15,
            "C++ tree_support_branch_distance should space contact samples: dense={dense_area} sparse={sparse_area}"
        );
        assert!(
            sparse_area > 0.0,
            "an 8 mm spacing should still reach the 8 mm table wing"
        );
    }

    #[test]
    fn tree_branch_diameter_angle_thickens_toward_plate() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut settings = support_beam_settings();
        settings.support_type = SupportType::Tree;
        settings.tree_branch_diameter_angle_deg = 0.0;
        let uniform = slice_mesh(&mesh, &settings).unwrap();
        settings.tree_branch_diameter_angle_deg = 15.0;
        let tapered = slice_mesh(&mesh, &settings).unwrap();
        let pad_area = |sliced: &SliceResult| {
            sliced.layers[0]
                .support_region
                .iter()
                .map(contour_area_mm2)
                .sum::<f64>()
        };
        let a = pad_area(&uniform);
        let b = pad_area(&tapered);
        assert!(
            b > a * 1.5,
            "C++ tree_support_branch_diameter_angle should thicken plate pads: uniform={a} tapered={b}"
        );
    }

    #[test]
    fn tree_branch_angle_leans_inward() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut settings = support_beam_settings();
        settings.support_type = SupportType::Tree;
        settings.tree_branch_angle_deg = 10.0;
        let steep = slice_mesh(&mesh, &settings).unwrap();
        settings.tree_branch_angle_deg = 50.0;
        let lean = slice_mesh(&mesh, &settings).unwrap();
        let width = |sliced: &SliceResult| {
            let xs: Vec<f64> = sliced.layers[0]
                .support_region
                .iter()
                .flatten()
                .map(|p| p.to_mm().0)
                .collect();
            let min_x = xs.iter().copied().fold(f64::INFINITY, f64::min);
            let max_x = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            max_x - min_x
        };
        let a = width(&steep);
        let b = width(&lean);
        assert!(
            a > b + 1.0,
            "C++ tree_support_branch_angle should let trunks lean toward the centroid: steep={a} lean={b}"
        );
    }

    #[test]
    fn support_critical_regions_only_drops_shallow_tree_lip() {
        let mesh = TriangleMesh::overhang_table(19.0, 8.0, 24.0, 4.0);
        let mut tree = support_beam_settings();
        tree.support_type = SupportType::Tree;
        tree.support_xy_distance_mm = 0.0;
        let all = support_fill_layers(&slice_mesh(&mesh, &tree).unwrap());
        tree.support_critical_regions_only = true;
        let crit = support_fill_layers(&slice_mesh(&mesh, &tree).unwrap());
        assert!(
            all >= 8,
            "a 2.5 mm lip should still be supported without the flag, got {all}"
        );
        assert!(
            crit < all / 2,
            "C++ support_critical_regions_only should drop the non-cantilever lip: all={all} crit={crit}"
        );
        tree.support_type = SupportType::Classic;
        let classic = support_fill_layers(&slice_mesh(&mesh, &tree).unwrap());
        assert!(
            classic >= 8,
            "classic SupportMaterial ignores the flag, got {classic}"
        );
    }

    #[test]
    fn support_critical_regions_only_keeps_tree_cantilever() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut tree = support_beam_settings();
        tree.support_type = SupportType::Tree;
        tree.support_critical_regions_only = true;
        let n = support_fill_layers(&slice_mesh(&mesh, &tree).unwrap());
        assert!(
            n >= 10,
            "C++ keeps tree cantilevers farther than 3 mm, got {n}"
        );
    }

    #[test]
    fn cube_top_and_bottom_shells() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings::default();
        let result = slice_mesh(&mesh, &settings).unwrap();
        let n = result.layers.len();
        let bottom_n = settings.bottom_shell_layers as usize;
        let top_n = settings.top_shell_layers as usize;
        assert!(!result.layers[0].bottom_surface.is_empty());
        assert!(result.layers[0].infill.is_empty());
        assert!(!result.layers[n - 1].top_surface.is_empty());
        for layer in result.layers.iter().take(bottom_n).skip(1) {
            assert!(
                !layer.solid_infill.is_empty() || !layer.bottom_surface.is_empty(),
                "expected solid bottom shell on layer {}",
                layer.index
            );
        }
        for layer in result.layers.iter().skip(n - top_n).take(top_n - 1) {
            assert!(
                !layer.solid_infill.is_empty() || !layer.top_surface.is_empty(),
                "expected solid top shell on layer {}",
                layer.index
            );
        }
        let mid = &result.layers[n / 2];
        assert!(mid.top_surface.is_empty());
        assert!(mid.bottom_surface.is_empty());
        assert!(mid.solid_infill.is_empty());
        assert!(!mid.infill.is_empty());
    }

    #[test]
    fn internal_solid_infill_pattern_concentric_differs() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            detect_narrow_internal_solid_infill: false,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let rect = slice_mesh(&mesh, &settings).unwrap();
        settings.internal_solid_infill_pattern = SurfacePattern::Concentric;
        let conc = slice_mesh(&mesh, &settings).unwrap();
        let shell = |layers: &[Layer]| {
            layers
                .iter()
                .find(|layer| !layer.solid_infill.is_empty())
                .expect("internal solid shell")
                .solid_infill
                .clone()
        };
        let a = shell(&rect.layers);
        let b = shell(&conc.layers);
        assert!(!a.is_empty());
        assert!(!b.is_empty());
        assert_ne!(
            a, b,
            "C++ internal_solid_infill_pattern should change wide solid hatch"
        );
    }

    #[test]
    fn sub_top_surface_pattern_changes_shell_under_top() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            detect_narrow_internal_solid_infill: false,
            internal_solid_infill_pattern: SurfacePattern::Rectilinear,
            ..SliceSettings::default()
        };
        let monotonic = slice_mesh(&mesh, &settings).unwrap();
        settings.sub_top_surface_pattern = SurfacePattern::Concentric;
        let concentric = slice_mesh(&mesh, &settings).unwrap();
        let under_top = |sliced: &SliceResult| {
            let top_i = sliced
                .layers
                .iter()
                .rposition(|l| !l.top_surface.is_empty())
                .expect("top surface");
            assert!(top_i > 0, "sub-top needs a layer under the visible top");
            sliced.layers[top_i - 1].solid_infill.clone()
        };
        let a = under_top(&monotonic);
        let b = under_top(&concentric);
        assert!(!a.is_empty());
        assert!(!b.is_empty());
        assert_ne!(
            a, b,
            "C++ sub_top_surface_pattern should hatch the solid under a visible top"
        );
        let first = |sliced: &SliceResult| {
            sliced
                .layers
                .iter()
                .find(|l| !l.solid_infill.is_empty())
                .expect("internal solid")
                .solid_infill
                .clone()
        };
        assert_eq!(
            first(&monotonic),
            first(&concentric),
            "bottom-side internal solid should keep internal_solid_infill_pattern"
        );
    }

    #[test]
    fn initial_layer_infill_line_width_spaces_first_bottom() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            initial_layer_line_width_mm: 0.5,
            initial_layer_infill_line_width_mm: 0.0,
            detect_narrow_internal_solid_infill: false,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let follow = slice_mesh(&mesh, &settings).unwrap();
        settings.initial_layer_infill_line_width_mm = 0.9;
        let wide = slice_mesh(&mesh, &settings).unwrap();
        let n_follow = follow.layers[0].bottom_surface.len();
        let n_wide = wide.layers[0].bottom_surface.len();
        assert!(
            n_follow > 4,
            "first bottom should have scanlines, got {n_follow}"
        );
        assert!(
            n_wide < n_follow,
            "C++ initial_layer_infill_line_width should space first-layer fill: follow={n_follow} wide={n_wide}"
        );
        assert_eq!(
            follow.layers[0].outer_walls.len(),
            wide.layers[0].outer_walls.len(),
            "walls keep initial_layer_line_width"
        );
    }

    #[test]
    fn small_sparse_islands_become_solid() {
        let mesh = TriangleMesh::cube(4.0);
        let mut settings = SliceSettings {
            wall_loops: 1,
            top_shell_layers: 1,
            bottom_shell_layers: 1,
            infill_pattern: InfillPattern::Rectilinear,
            infill_density: 0.15,
            detect_narrow_internal_solid_infill: false,
            ensure_vertical_shell_thickness: EnsureVerticalShellThickness::Disabled,
            minimum_sparse_infill_area_mm2: 15.0,
            ..SliceSettings::default()
        };
        let solid = slice_mesh(&mesh, &settings).unwrap();
        let n = solid.layers.len();
        assert!(n > 6, "layers={n}");
        let mid_solid = &solid.layers[n / 2];
        assert!(
            mid_solid.infill.is_empty(),
            "4 mm cube sparse is under 15 mm²"
        );
        assert!(!mid_solid.solid_infill.is_empty());

        settings.minimum_sparse_infill_area_mm2 = 0.0;
        let sparse = slice_mesh(&mesh, &settings).unwrap();
        let mid_sparse = &sparse.layers[sparse.layers.len() / 2];
        assert!(!mid_sparse.infill.is_empty());
        assert!(mid_sparse.solid_infill.is_empty());
    }

    #[test]
    fn cube_rectilinear_uses_infill_direction() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            infill_direction_deg: 45.0,
            ..SliceSettings::default()
        };
        let diagonal = slice_mesh(&mesh, &settings).unwrap();
        settings.infill_direction_deg = 0.0;
        let along_x = slice_mesh(&mesh, &settings).unwrap();
        let dir = |paths: &[elysian_geom::Polyline]| {
            let mut ax = 0.0;
            let mut ay = 0.0;
            let mut total_len = 0.0;
            for path in paths {
                for w in path.windows(2) {
                    let (x0, y0) = w[0].to_mm();
                    let (x1, y1) = w[1].to_mm();
                    let dx = x1 - x0;
                    let dy = y1 - y0;
                    let len = (dx * dx + dy * dy).sqrt();
                    if len < 1e-6 {
                        continue;
                    }
                    ax += dx.abs();
                    ay += dy.abs();
                    total_len += len;
                }
            }
            (ax / total_len, ay / total_len)
        };
        let mid_d = &diagonal.layers[diagonal.layers.len() / 2];
        let mid_x = &along_x.layers[along_x.layers.len() / 2];
        let (x45, y45) = dir(&mid_d.infill);
        let (x0, y0) = dir(&mid_x.infill);
        assert!(
            (x45 - y45).abs() < 0.25,
            "default 45° sparse should be diagonal, got ({x45}, {y45})"
        );
        assert!(
            x0 > 0.9 && y0 < 0.15,
            "0° sparse should run along X, got ({x0}, {y0})"
        );
    }

    #[test]
    fn symmetric_infill_y_axis_mirrors_asymmetric_sparse() {
        let mut mesh = TriangleMesh::cube(20.0);
        mesh.append(&TriangleMesh::aabb_box(
            glam::Vec3::new(20.0, 0.0, 0.0),
            glam::Vec3::new(28.0, 8.0, 20.0),
        ));
        let mut settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            infill_density: 0.3,
            infill_direction_deg: 45.0,
            top_shell_layers: 1,
            bottom_shell_layers: 1,
            ..SliceSettings::default()
        };
        let off = slice_mesh(&mesh, &settings).unwrap();
        settings.symmetric_infill_y_axis = true;
        let on = slice_mesh(&mesh, &settings).unwrap();
        let mid_off = &off.layers[off.layers.len() / 2];
        let mid_on = &on.layers[on.layers.len() / 2];
        assert!(!mid_off.infill.is_empty());
        assert!(!mid_on.infill.is_empty());
        assert_ne!(
            mid_off.infill, mid_on.infill,
            "C++ symmetric_infill_y_axis should fill the mirrored island"
        );
    }

    #[test]
    fn cube_gyroid_uses_infill_direction() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            infill_pattern: InfillPattern::Gyroid,
            infill_direction_deg: 45.0,
            ..SliceSettings::default()
        };
        let at_45 = slice_mesh(&mesh, &settings).unwrap();
        settings.infill_direction_deg = 0.0;
        let at_0 = slice_mesh(&mesh, &settings).unwrap();
        let mid_45 = &at_45.layers[at_45.layers.len() / 2];
        let mid_0 = &at_0.layers[at_0.layers.len() / 2];
        assert!(!mid_45.infill.is_empty());
        assert!(!mid_0.infill.is_empty());
        assert_ne!(
            mid_45.infill, mid_0.infill,
            "gyroid at 0° should rotate off the default 45° waves"
        );
    }

    #[test]
    fn cube_infill_wall_overlap_lengthens_sparse() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            detect_narrow_internal_solid_infill: false,
            infill_wall_overlap: 0.0,
            ..SliceSettings::default()
        };
        let none = slice_mesh(&mesh, &settings).unwrap();
        settings.infill_wall_overlap = 0.15;
        let overlap = slice_mesh(&mesh, &settings).unwrap();
        let path_len = |paths: &[elysian_geom::Polyline]| {
            paths
                .iter()
                .map(|path| path.windows(2).map(|w| w[0].distance_mm(w[1])).sum::<f64>())
                .sum::<f64>()
        };
        let mid_none = &none.layers[none.layers.len() / 2];
        let mid_over = &overlap.layers[overlap.layers.len() / 2];
        assert!(mid_none.solid_infill.is_empty());
        assert!(mid_over.solid_infill.is_empty());
        assert!(!mid_none.infill.is_empty());
        assert!(!mid_over.infill.is_empty());
        let area_none: f64 = mid_none.infill_region.iter().map(contour_area_mm2).sum();
        let area_over: f64 = mid_over.infill_region.iter().map(contour_area_mm2).sum();
        assert!(
            area_over > area_none + 2.0,
            "15% wall overlap should grow the sparse region: none={area_none} overlap={area_over}"
        );
        let len_none = path_len(&mid_none.infill);
        let len_over = path_len(&mid_over.infill);
        assert!(
            len_over > len_none,
            "grown region should lengthen sparse paths: none={len_none} overlap={len_over}"
        );
    }

    fn solid_path_len_mm(layers: &[Layer]) -> f64 {
        layers
            .iter()
            .flat_map(|layer| layer.solid_infill.iter())
            .map(|path| path.windows(2).map(|w| w[0].distance_mm(w[1])).sum::<f64>())
            .sum()
    }

    #[test]
    fn shell_thickness_extends_top_layers() {
        let mesh = TriangleMesh::cube(8.0);
        let settings = SliceSettings {
            top_shell_layers: 1,
            bottom_shell_layers: 1,
            top_shell_thickness_mm: 0.6,
            bottom_shell_thickness_mm: 0.0,
            ensure_vertical_shell_thickness: EnsureVerticalShellThickness::Disabled,
            infill_pattern: InfillPattern::Rectilinear,
            detect_narrow_internal_solid_infill: false,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let n = result.layers.len();
        assert!(n > 8, "layers={}", n);
        assert!(!result.layers[n - 1].top_surface.is_empty());
        for layer in result.layers[n - 3..n - 1].iter() {
            assert!(
                !layer.solid_infill.is_empty() || !layer.top_surface.is_empty(),
                "0.6 mm top thickness should solidify layer {} (print_z={})",
                layer.index,
                layer.print_z_mm
            );
        }
        let mid = &result.layers[n / 2];
        assert!(mid.solid_infill.is_empty());
        assert!(!mid.infill.is_empty());
    }

    #[test]
    fn frustum_vertical_shell_adds_solid() {
        let mesh = TriangleMesh::frustum(20.0, 6.0, 8.0);
        let disabled = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            wall_loops: 1,
            infill_density: 0.15,
            top_shell_layers: 3,
            bottom_shell_layers: 3,
            top_shell_thickness_mm: 0.0,
            bottom_shell_thickness_mm: 0.0,
            detect_narrow_internal_solid_infill: false,
            ensure_vertical_shell_thickness: EnsureVerticalShellThickness::Disabled,
            ..SliceSettings::default()
        };
        let mut enabled = disabled.clone();
        enabled.ensure_vertical_shell_thickness = EnsureVerticalShellThickness::Enabled;
        let off = slice_mesh(&mesh, &disabled).unwrap();
        let on = slice_mesh(&mesh, &enabled).unwrap();
        let n = on.layers.len();
        assert_eq!(off.layers.len(), n);
        assert!(n > 10, "layers={n}");
        let lo = n / 4;
        let hi = (3 * n) / 4;
        let off_len = solid_path_len_mm(&off.layers[lo..hi]);
        let on_len = solid_path_len_mm(&on.layers[lo..hi]);
        assert!(
            on_len > off_len * 1.2 + 5.0,
            "enabled vertical shell should add slope solid ({on_len} vs disabled {off_len})"
        );
        assert!(
            on.layers[lo..hi]
                .iter()
                .any(|layer| !layer.solid_infill.is_empty()),
            "enabled frustum mid layers should carry internal solid"
        );
    }

    #[test]
    fn bbl_0_20_cube_has_brim_not_skirt() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings::bbl_0_20();
        let result = slice_mesh(&mesh, &settings).unwrap();
        assert!(result.layers[0].skirt.is_empty());
        // C++ AutoBrim omits brim on a stable 20x20x20 mm PLA cube, while emitting
        // brim on tall/narrow parts or when OuterOnly is explicitly selected.
        assert!(
            result.layers[0].brim.is_empty(),
            "stable 20mm PLA cube should omit AutoBrim like C++ Bambu Studio"
        );
        assert!((90..=105).contains(&result.layers.len()));

        let pillar = TriangleMesh::aabb_box(
            glam::Vec3::new(0.0, 0.0, 0.0),
            glam::Vec3::new(6.0, 6.0, 60.0),
        );
        let tall = slice_mesh(&pillar, &settings).unwrap();
        assert!(
            !tall.layers[0].brim.is_empty(),
            "tall 6x6x60mm pillar should get AutoBrim"
        );
    }

    #[test]
    fn table_overhang_is_bridged() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let settings = SliceSettings {
            enable_support: false,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let bridges = result
            .layers
            .iter()
            .filter(|l| !l.bridge.is_empty())
            .count();
        assert!(
            bridges >= 1,
            "expected bridge fill on the slab overhang, got {bridges}"
        );
    }

    #[test]
    fn bridge_angle_rotates_table_hatch() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let mut settings = SliceSettings {
            enable_support: false,
            infill_pattern: InfillPattern::Rectilinear,
            bottom_surface_pattern: SurfacePattern::Rectilinear,
            infill_direction_deg: 0.0,
            ..SliceSettings::default()
        };
        let auto = slice_mesh(&mesh, &settings).unwrap();
        settings.bridge_angle_deg = 45.0;
        let forced = slice_mesh(&mesh, &settings).unwrap();
        assert_eq!(
            auto.layers[0].bottom_surface, forced.layers[0].bottom_surface,
            "C++ custom bridge angle does not apply on layer 0"
        );
        let hatch = |sliced: &SliceResult| {
            sliced
                .layers
                .iter()
                .find(|l| !l.bridge.is_empty())
                .map(|l| l.bridge.clone())
        };
        let a = hatch(&auto).expect("bridge at infill_direction");
        let b = hatch(&forced).expect("bridge at bridge_angle 90");
        assert!(!a.is_empty());
        assert_ne!(
            a, b,
            "C++ bridge_angle > 0 should override infill_direction on bridged bottoms"
        );
    }

    #[test]
    fn ironing_direction_rotates_top_hatch() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            ironing_type: elysian_config::IroningType::TopSurfaces,
            infill_direction_deg: 0.0,
            ironing_direction_deg: 0.0,
            ..SliceSettings::default()
        };
        let along_zero = slice_mesh(&mesh, &settings).unwrap();
        settings.ironing_direction_deg = 45.0;
        let along_45 = slice_mesh(&mesh, &settings).unwrap();
        let n = along_zero.layers.len();
        assert!(!along_zero.layers[n - 1].ironing.is_empty());
        assert_ne!(
            along_zero.layers[n - 1].ironing,
            along_45.layers[n - 1].ironing,
            "C++ ironing_direction + infill_direction should rotate rectilinear ironing"
        );
    }

    #[test]
    fn cube_top_surfaces_get_ironing() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            ironing_type: elysian_config::IroningType::TopSurfaces,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let n = result.layers.len();
        assert!(
            !result.layers[n - 1].ironing.is_empty(),
            "expected ironing on the topmost layer"
        );
        let ironed = result
            .layers
            .iter()
            .filter(|l| !l.ironing.is_empty())
            .count();
        // C++ `top` irons `stTop` only (exposed tops), not every top-shell layer.
        assert_eq!(ironed, 1);
        let mid = &result.layers[n / 2];
        assert!(mid.ironing.is_empty());
        assert!(mid.top_region.is_empty());
    }

    #[test]
    fn all_solid_irons_shells_without_sparse() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            ironing_type: elysian_config::IroningType::AllSolid,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let ironed = result
            .layers
            .iter()
            .filter(|l| !l.ironing.is_empty())
            .count();
        assert!(
            ironed > 1,
            "AllSolid should iron more than the exposed top, got {ironed}"
        );
        let mid = result.layers.len() / 2;
        assert!(
            result.layers[mid].ironing.is_empty(),
            "sparse gyroid middle should not be ironed"
        );
    }

    #[test]
    fn topmost_only_irons_last_layer() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            ironing_type: elysian_config::IroningType::TopmostOnly,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let n = result.layers.len();
        assert!(!result.layers[n - 1].ironing.is_empty());
        assert!(result.layers[..n - 1].iter().all(|l| l.ironing.is_empty()));
    }

    #[test]
    fn default_settings_skip_ironing() {
        let mesh = TriangleMesh::cube(20.0);
        let result = slice_mesh(&mesh, &SliceSettings::default()).unwrap();
        assert!(result.layers.iter().all(|l| l.ironing.is_empty()));
    }

    #[test]
    fn first_layer_uses_print_z_and_height() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            first_layer_height_mm: 0.28,
            layer_height_mm: 0.2,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let first = &result.layers[0];
        assert!((first.height_mm - 0.28).abs() < 1e-6);
        assert!((first.print_z_mm - 0.28).abs() < 1e-6);
        assert!((first.z_mm - 0.14).abs() < 1e-6);
        let second = &result.layers[1];
        assert!((second.height_mm - 0.2).abs() < 1e-6);
        assert!((second.print_z_mm - 0.48).abs() < 1e-6);
    }

    #[test]
    fn elephant_foot_shrinks_first_layer_only() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let plain = slice_mesh(&mesh, &settings).unwrap();
        settings.elephant_foot_mm = 0.15;
        let compensated = slice_mesh(&mesh, &settings).unwrap();
        let a0 = plain.layers[0]
            .contours
            .iter()
            .map(contour_area_mm2)
            .sum::<f64>();
        let b0 = compensated.layers[0]
            .contours
            .iter()
            .map(contour_area_mm2)
            .sum::<f64>();
        assert!(
            b0 < a0 - 1.0,
            "first layer should shrink under elephant foot: {b0} vs {a0}"
        );
        let a1 = plain.layers[1]
            .contours
            .iter()
            .map(contour_area_mm2)
            .sum::<f64>();
        let b1 = compensated.layers[1]
            .contours
            .iter()
            .map(contour_area_mm2)
            .sum::<f64>();
        assert!((a1 - b1).abs() < 1.0, "upper layers stay uncompensated");
    }

    #[test]
    fn raft_prepends_layers_and_raises_object() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let plain = slice_mesh(&mesh, &settings).unwrap();
        settings.raft_layers = 2;
        let rafted = slice_mesh(&mesh, &settings).unwrap();
        assert_eq!(rafted.layers.len(), plain.layers.len() + 2);

        let raft0 = &rafted.layers[0];
        let raft1 = &rafted.layers[1];
        assert!(raft0.outer_walls.is_empty());
        assert!(raft1.outer_walls.is_empty());
        assert!(!raft0.support.is_empty());
        assert!(!raft1.support_interface.is_empty());
        assert!((raft0.print_z_mm - 0.2).abs() < 1e-6);
        assert!((raft1.print_z_mm - 0.5).abs() < 1e-6);
        assert!(!raft0.skirt.is_empty());
        assert!(raft0.brim.is_empty());

        let object0 = &rafted.layers[2];
        assert!(!object0.outer_walls.is_empty());
        assert!((object0.print_z_mm - 0.8).abs() < 1e-6);
        assert_eq!(object0.index, 2);

        let raft_area: f64 = raft0.contours.iter().map(contour_area_mm2).sum();
        let object_area: f64 = object0.contours.iter().map(contour_area_mm2).sum();
        assert!(
            raft_area > object_area + 10.0,
            "raft flange should expand past the object: {raft_area} vs {object_area}"
        );
        let last = rafted.layers.last().unwrap();
        let plain_last = plain.layers.last().unwrap();
        assert!((last.print_z_mm - (plain_last.print_z_mm + 0.6)).abs() < 1e-6);
    }

    #[test]
    fn honeycomb_fills_sparse_region() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            infill_pattern: InfillPattern::Honeycomb,
            infill_density: 0.05,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let mid = &result.layers[result.layers.len() / 2];
        assert!(
            !mid.infill.is_empty(),
            "5% honeycomb should still reach the interior of a 20 mm cube"
        );
    }

    #[test]
    fn honeycomb3d_fills_sparse_region() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            infill_pattern: InfillPattern::Honeycomb3D,
            infill_density: 0.15,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let mid = &result.layers[result.layers.len() / 2];
        assert!(!mid.infill.is_empty());
    }

    fn thin_rib_on_cube() -> TriangleMesh {
        let mut mesh = TriangleMesh::aabb_box(glam::Vec3::ZERO, glam::Vec3::new(20.0, 20.0, 8.0));
        mesh.append(&TriangleMesh::aabb_box(
            glam::Vec3::new(8.0, 0.0, 8.0),
            glam::Vec3::new(12.0, 20.0, 20.0),
        ));
        mesh
    }

    fn thin_rib_settings() -> SliceSettings {
        SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            wall_loops: 1,
            infill_density: 0.15,
            top_shell_layers: 3,
            bottom_shell_layers: 3,
            detect_narrow_internal_solid_infill: true,
            ..SliceSettings::default()
        }
    }

    #[test]
    fn cube_has_no_floating_vertical_shell() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = thin_rib_settings();
        let result = slice_mesh(&mesh, &settings).unwrap();
        assert!(result
            .layers
            .iter()
            .all(|l| l.floating_vertical_shell.is_empty()));
    }

    #[test]
    fn narrow_solid_over_sparse_is_floating_vertical_shell() {
        let mesh = thin_rib_on_cube();
        let settings = thin_rib_settings();
        let result = slice_mesh(&mesh, &settings).unwrap();
        let n = result
            .layers
            .iter()
            .filter(|l| !l.floating_vertical_shell.is_empty())
            .count();
        assert!(
            n > 0,
            "4 mm rib extra top shells over sparse should be floating vertical shell"
        );
        assert!(
            result
                .layers
                .iter()
                .any(|l| !l.floating_vertical_shell.is_empty() && !l.floating_areas.is_empty()),
            "floating shells need lower-layer sparse for per-segment slowdown"
        );
        let mut off = settings;
        off.detect_narrow_internal_solid_infill = false;
        let plain = slice_mesh(&mesh, &off).unwrap();
        assert!(plain
            .layers
            .iter()
            .all(|l| l.floating_vertical_shell.is_empty()));
        assert!(plain.layers.iter().any(|l| !l.solid_infill.is_empty()));
    }

    fn polyline_len_mm(paths: &[Polyline]) -> f64 {
        paths
            .iter()
            .flat_map(|pl| pl.windows(2))
            .map(|w| w[0].distance_mm(w[1]))
            .sum()
    }

    #[test]
    fn lightning_supports_top_shells() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            infill_pattern: InfillPattern::Lightning,
            infill_density: 0.15,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let sparse_layers: Vec<_> = result
            .layers
            .iter()
            .filter(|l| !l.infill.is_empty())
            .collect();
        assert!(
            sparse_layers.len() >= 3,
            "lightning trees should run through internal layers, got {}",
            sparse_layers.len()
        );
        let top_internal = sparse_layers.last().unwrap();
        assert!(
            !top_internal.infill.is_empty(),
            "trees should support the underside of the top shells"
        );
    }

    #[test]
    fn lightning_uses_less_filament_than_grid() {
        let mesh = TriangleMesh::cube(20.0);
        let lightning = SliceSettings {
            infill_pattern: InfillPattern::Lightning,
            infill_density: 0.15,
            ..SliceSettings::default()
        };
        let mut grid = lightning.clone();
        grid.infill_pattern = InfillPattern::Grid;
        let a = slice_mesh(&mesh, &lightning).unwrap();
        let b = slice_mesh(&mesh, &grid).unwrap();
        let mid = a.layers.len() / 2;
        let lightning_len = polyline_len_mm(&a.layers[mid].infill);
        let grid_len = polyline_len_mm(&b.layers[mid].infill);
        assert!(
            lightning_len > 1.0,
            "middle layer still has supporting trees ({lightning_len})"
        );
        assert!(
            lightning_len < grid_len * 0.75,
            "lightning {lightning_len} should be sparser than grid {grid_len}"
        );
    }

    #[test]
    fn infill_combination_voids_lower_layer_of_pair() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            infill_density: 0.15,
            ..SliceSettings::default()
        };
        let open = slice_mesh(&mesh, &settings).unwrap();
        settings.infill_combination = true;
        let combined = slice_mesh(&mesh, &settings).unwrap();
        let n = combined.layers.len();
        assert_eq!(open.layers.len(), n);
        // 0.2 mm layers + 0.4 mm nozzle: C++ groups of 2 on even indices ≥ 2.
        let idx = ((n / 2) & !1).clamp(4, n.saturating_sub(6));
        let open_void = polyline_len_mm(&open.layers[idx - 1].infill);
        let open_top = polyline_len_mm(&open.layers[idx].infill);
        let void_len = polyline_len_mm(&combined.layers[idx - 1].infill)
            + polyline_len_mm(&combined.layers[idx - 1].combined_infill);
        let leftover_len = polyline_len_mm(&combined.layers[idx].infill);
        let top_len = polyline_len_mm(&combined.layers[idx].combined_infill);
        assert!(
            open_void > 10.0 && open_top > 10.0,
            "mid-cube sparse should exist: void={open_void} top={open_top}"
        );
        assert!(
            (open_void - open_top).abs() / open_top < 0.25,
            "uncombined consecutive sparse should match: {open_void} vs {open_top}"
        );
        assert!(
            void_len < open_void * 0.25,
            "void layer of a pair should drop sparse: combined={void_len} open={open_void}"
        );
        assert!(
            leftover_len < open_top * 0.25,
            "combined top leftover ring should be small: leftover={leftover_len} open={open_top}"
        );
        assert!(
            top_len > open_top * 0.5,
            "combined top should keep the intersection hatch: combined={top_len} open={open_top}"
        );
        assert!(
            top_len > void_len * 4.0,
            "combined top should have far more sparse than its voided partner: top={top_len} void={void_len}"
        );
        let thick_h = combined.layers[idx].combined_infill_height_mm;
        assert!(
            (thick_h - 2.0 * settings.layer_height_mm).abs() < 1e-6,
            "C++ Surface.thickness should be two layer heights, got {thick_h}"
        );
    }

    #[test]
    fn adaptive_cubic_fills_sparse_region() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            infill_pattern: InfillPattern::AdaptiveCubic,
            infill_density: 0.15,
            ..SliceSettings::default()
        };
        let result = slice_mesh(&mesh, &settings).unwrap();
        let mid = &result.layers[result.layers.len() / 2];
        assert!(!mid.infill.is_empty());
    }

    #[test]
    fn support_cubic_sparser_than_adaptive() {
        let mesh = TriangleMesh::cube(20.0);
        let adaptive = SliceSettings {
            infill_pattern: InfillPattern::AdaptiveCubic,
            infill_density: 0.15,
            ..SliceSettings::default()
        };
        let mut support = adaptive.clone();
        support.infill_pattern = InfillPattern::SupportCubic;
        let a = slice_mesh(&mesh, &adaptive).unwrap();
        let b = slice_mesh(&mesh, &support).unwrap();
        let mid = a.layers.len() / 2;
        let adaptive_len = polyline_len_mm(&a.layers[mid].infill);
        let support_len = polyline_len_mm(&b.layers[mid].infill);
        assert!(
            adaptive_len > 1.0,
            "adaptive cubic should fill the cube ({adaptive_len})"
        );
        assert!(
            support_len < adaptive_len,
            "support cubic {support_len} should be sparser than adaptive {adaptive_len}"
        );
    }

    fn scanline_dx_signs(paths: &[Polyline]) -> Vec<i32> {
        paths
            .iter()
            .filter(|pl| pl.len() >= 2)
            .map(|pl| {
                let dx = pl[pl.len() - 1].x - pl[0].x;
                dx.signum() as i32
            })
            .filter(|s| *s != 0)
            .collect()
    }

    #[test]
    fn monotonic_top_scanlines_share_direction() {
        let mesh = TriangleMesh::cube(20.0);
        let zigzag = SliceSettings {
            top_surface_pattern: SurfacePattern::Rectilinear,
            ..SliceSettings::default()
        };
        let mut monotonic = zigzag.clone();
        monotonic.top_surface_pattern = SurfacePattern::MonotonicLine;
        let a = slice_mesh(&mesh, &zigzag).unwrap();
        let b = slice_mesh(&mesh, &monotonic).unwrap();
        let top_z = a.layers.last().unwrap();
        let top_m = b.layers.last().unwrap();
        let zig = scanline_dx_signs(&top_z.top_surface);
        let mono = scanline_dx_signs(&top_m.top_surface);
        assert!(
            zig.iter().any(|s| *s < 0) && zig.iter().any(|s| *s > 0),
            "zig-zag top should reverse every other line: {zig:?}"
        );
        assert!(
            !mono.is_empty() && mono.iter().all(|s| *s == mono[0]),
            "monotonic top should keep one direction: {mono:?}"
        );
    }

    #[test]
    fn monotonic_travel_into_wall_extends_line_ends() {
        let mesh = TriangleMesh::cube(20.0);
        let none = SliceSettings {
            top_surface_pattern: SurfacePattern::MonotonicLine,
            monotonic_travel_into_wall: 0.0,
            ..SliceSettings::default()
        };
        let mut into_wall = none.clone();
        into_wall.monotonic_travel_into_wall = 0.45;
        let a = slice_mesh(&mesh, &none).unwrap();
        let b = slice_mesh(&mesh, &into_wall).unwrap();
        let top_a = &a.layers.last().unwrap().top_surface;
        let top_b = &b.layers.last().unwrap().top_surface;
        assert!(
            top_b.len() > top_a.len(),
            "45% wall travel should insert wipes between scanlines: 0%={} 45%={}",
            top_a.len(),
            top_b.len()
        );
        let la = polyline_len_mm(top_a);
        let lb = polyline_len_mm(top_b);
        assert!(
            lb > la,
            "wall wipes should add extruded length: 0%={la} 45%={lb}"
        );
        let scan_signs = |paths: &[Polyline]| -> Vec<i32> {
            paths
                .iter()
                .filter(|pl| pl.len() == 2)
                .map(|pl| {
                    let dx = pl[pl.len() - 1].x - pl[0].x;
                    dx.signum() as i32
                })
                .filter(|s| *s != 0)
                .collect()
        };
        let mono = scan_signs(top_b);
        assert!(
            !mono.is_empty() && mono.iter().all(|s| *s == mono[0]),
            "scanlines stay one direction; wipes are 4-point: {mono:?}"
        );
    }

    #[test]
    fn top_surface_density_spaces_scanlines() {
        let mesh = TriangleMesh::cube(20.0);
        let full = SliceSettings {
            top_surface_pattern: SurfacePattern::Rectilinear,
            top_surface_density: 1.0,
            ..SliceSettings::default()
        };
        let mut half = full.clone();
        half.top_surface_density = 0.5;
        let a = slice_mesh(&mesh, &full).unwrap();
        let b = slice_mesh(&mesh, &half).unwrap();
        let la = polyline_len_mm(&a.layers.last().unwrap().top_surface);
        let lb = polyline_len_mm(&b.layers.last().unwrap().top_surface);
        assert!(la > 0.0 && lb > 0.0, "full={la} half={lb}");
        assert!(
            (lb / la - 0.5).abs() < 0.2,
            "50% top density should be about half the plastic: full={la} half={lb}"
        );
        let mut empty = full;
        empty.top_surface_density = 0.0;
        let c = slice_mesh(&mesh, &empty).unwrap();
        assert!(
            c.layers.last().unwrap().top_surface.is_empty(),
            "0% top density skips skin fill"
        );
    }

    #[test]
    fn bottom_surface_density_skips_first_layer_not_bridges() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let settings = SliceSettings {
            enable_support: false,
            infill_pattern: InfillPattern::Rectilinear,
            bottom_surface_pattern: SurfacePattern::Rectilinear,
            bottom_surface_density: 0.0,
            ..SliceSettings::default()
        };
        let sliced = slice_mesh(&mesh, &settings).unwrap();
        assert!(
            sliced.layers[0].bottom_surface.is_empty(),
            "0% bottom density skips first-layer skin"
        );
        assert!(
            sliced.layers.iter().any(|l| !l.bridge.is_empty()),
            "bridges stay 100% even when bottom density is 0"
        );
    }

    #[test]
    fn xy_contour_compensation_grows_all_layers() {
        let mesh = TriangleMesh::cube(20.0);
        let plain = SliceSettings::default();
        let mut grown = plain.clone();
        grown.xy_contour_compensation_mm = 0.4;
        grown.elephant_foot_mm = 0.0;
        let a = slice_mesh(&mesh, &plain).unwrap();
        let b = slice_mesh(&mesh, &grown).unwrap();
        let area = |layers: &[Layer], i: usize| {
            layers[i].contours.iter().map(contour_area_mm2).sum::<f64>()
        };
        assert!(
            area(&b.layers, 0) > area(&a.layers, 0) + 5.0,
            "first layer should grow"
        );
        let mid = a.layers.len() / 2;
        assert!(
            area(&b.layers, mid) > area(&a.layers, mid) + 5.0,
            "inner layers should grow"
        );
    }

    #[test]
    fn xy_hole_compensation_enlarges_holes() {
        let settings = SliceSettings::default();
        let solid = TriangleMesh::cube(20.0);
        let mut cutter = TriangleMesh::cube(10.0);
        cutter.translate(glam::Vec3::new(5.0, 5.0, 5.0));
        let mut hole = elysian_model::ModelVolume::model_part("cut", cutter, 2);
        hole.volume_type = elysian_model::VolumeType::Negative;
        let volumes = vec![
            elysian_model::ModelVolume::model_part("body", solid, 1),
            hole,
        ];
        let plain = slice_volumes(&volumes, &settings).unwrap();
        let mut grown = settings;
        grown.xy_hole_compensation_mm = 0.4;
        let bigger = slice_volumes(&volumes, &grown).unwrap();
        let net_area = |layer: &Layer| {
            layer
                .contours
                .iter()
                .map(signed_contour_area_mm2)
                .sum::<f64>()
                .abs()
        };
        let mid = plain.layers.len() / 2;
        let a = net_area(&plain.layers[mid]);
        let b = net_area(&bigger.layers[mid]);
        assert!(
            b < a - 5.0,
            "positive hole compensation should enlarge holes and shrink net area: plain={a} grown={b}"
        );
    }

    #[test]
    fn n_threads_match_single_thread() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            ironing_type: elysian_config::IroningType::TopSurfaces,
            ..SliceSettings::default()
        };
        let one = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| slice_mesh(&mesh, &settings).unwrap());
        let many = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap()
            .install(|| slice_mesh(&mesh, &settings).unwrap());
        assert_eq!(one.layers.len(), many.layers.len());
        for (a, b) in one.layers.iter().zip(&many.layers) {
            assert_eq!(a.print_z_mm, b.print_z_mm);
            assert_eq!(a.contours, b.contours);
            assert_eq!(a.outer_walls, b.outer_walls);
            assert_eq!(a.inner_walls, b.inner_walls);
            assert_eq!(a.gap_infill, b.gap_infill);
            assert_eq!(a.infill, b.infill);
            assert_eq!(a.solid_infill, b.solid_infill);
            assert_eq!(a.floating_vertical_shell, b.floating_vertical_shell);
            assert_eq!(a.floating_areas, b.floating_areas);
            assert_eq!(a.top_surface, b.top_surface);
            assert_eq!(a.ironing, b.ironing);
            assert_eq!(a.support_ironing, b.support_ironing);
            assert_eq!(a.prime_tower, b.prime_tower);
            assert_eq!(a.region_outer_walls, b.region_outer_walls);
            assert_eq!(a.region_inner_walls, b.region_inner_walls);
            assert_eq!(a.region_fills, b.region_fills);
            assert_eq!(a.lift_overhangs, b.lift_overhangs);
        }
    }

    #[test]
    fn negative_volume_cuts_a_hole() {
        let settings = SliceSettings::default();
        let solid = TriangleMesh::cube(20.0);
        let mut cutter = TriangleMesh::cube(10.0);
        cutter.translate(glam::Vec3::new(5.0, 5.0, 5.0));
        let mut hole = elysian_model::ModelVolume::model_part("cut", cutter, 2);
        hole.volume_type = elysian_model::VolumeType::Negative;
        let volumes = vec![
            elysian_model::ModelVolume::model_part("body", solid.clone(), 1),
            hole,
        ];
        let solid_slice = slice_mesh(&solid, &settings).unwrap();
        let cut = slice_volumes(&volumes, &settings).unwrap();
        let mid_solid = &solid_slice.layers[solid_slice.layers.len() / 2];
        let mid_cut = &cut.layers[cut.layers.len() / 2];
        let net_area = |layer: &Layer| {
            layer
                .contours
                .iter()
                .map(signed_contour_area_mm2)
                .sum::<f64>()
                .abs()
        };
        let a = net_area(mid_solid);
        let b = net_area(mid_cut);
        assert!(
            b < a - 50.0,
            "negative volume should shrink net contour area: solid={a} cut={b}"
        );
        assert!(
            mid_cut.contours.len() > mid_solid.contours.len(),
            "expected a hole ring, solid={} cut={}",
            mid_solid.contours.len(),
            mid_cut.contours.len()
        );
    }

    fn support_fill_layers(result: &SliceResult) -> usize {
        result
            .layers
            .iter()
            .filter(|l| !l.support.is_empty() || !l.support_interface.is_empty())
            .count()
    }

    #[test]
    fn object_enable_support_off_skips_table() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let settings = SliceSettings {
            enable_support: true,
            support_type: SupportType::Classic,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let mut part = elysian_model::ModelVolume::model_part("table", mesh, 1);
        part.config.insert("enable_support".into(), "0".into());
        let sliced = slice_volumes(&[part], &settings).unwrap();
        assert_eq!(
            support_fill_layers(&sliced),
            0,
            "C++ object enable_support 0 should skip support"
        );
    }

    #[test]
    fn single_filament_skips_prime_tower() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            enable_prime_tower: true,
            filament_count: 1,
            ..SliceSettings::default()
        };
        let sliced = slice_mesh(&mesh, &settings).unwrap();
        assert!(
            sliced.layers.iter().all(|l| l.prime_tower.is_empty()),
            "C++ Print::has_wipe_tower is false with one filament"
        );
    }

    #[test]
    fn single_filament_plate_in_multifilament_project_skips_prime_tower() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            enable_prime_tower: true,
            filament_count: 3,
            ..SliceSettings::default()
        };
        let sliced = slice_mesh(&mesh, &settings).unwrap();
        assert!(
            sliced.layers.iter().all(|l| l.prime_tower.is_empty()),
            "plate using only 1 filament must skip prime tower even when project has filament_count=3"
        );
    }

    #[test]
    fn multi_filament_fills_prime_tower() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            enable_prime_tower: true,
            filament_count: 2,
            wall_filament: 1,
            sparse_infill_filament: 2,
            ..SliceSettings::default()
        };
        let sliced = slice_mesh(&mesh, &settings).unwrap();
        assert!(
            sliced.layers.iter().any(|l| !l.prime_tower.is_empty()),
            "C++ wipe tower fills the prime-tower square when has_wipe_tower and >=2 filaments used"
        );
        let layer0 = &sliced.layers[0];
        assert!(
            layer0.prime_tower.len() > sliced.layers[1].prime_tower.len(),
            "first layer should add brim rings around the tower"
        );
    }

    #[test]
    fn wipe_tower_no_sparse_skips_layers_without_toolchange() {
        let mesh = TriangleMesh::cube(20.0);
        // Bottom 3 layers are solid (filament 1 only -> no toolchange on layers 1..=2);
        // sparse infill on layer 3+ switches to filament 2 so the plate genuinely needs a tower.
        let mut settings = SliceSettings {
            enable_prime_tower: true,
            filament_count: 2,
            wall_filament: 1,
            solid_infill_filament: 1,
            sparse_infill_filament: 2,
            bottom_shell_layers: 3,
            wipe_tower_no_sparse_layers: true,
            ..SliceSettings::default()
        };
        let sliced = slice_mesh(&mesh, &settings).unwrap();
        assert!(
            !sliced.layers[0].prime_tower.is_empty(),
            "layer 0 still prints the tower brim"
        );
        assert!(
            sliced.layers[1].prime_tower.is_empty(),
            "C++ wipe_tower_no_sparse_layers skips non-toolchange layer 1"
        );
        assert!(
            !sliced.layers[4].prime_tower.is_empty(),
            "toolchange layer still primes on tower"
        );
        settings.timelapse_type = 1;
        let smooth = slice_mesh(&mesh, &settings).unwrap();
        assert!(
            !smooth.layers[1].prime_tower.is_empty(),
            "smooth timelapse keeps sparse tower layers"
        );
    }

    #[test]
    fn support_blocker_clears_table_overhang() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let settings = SliceSettings {
            enable_support: true,
            support_type: SupportType::Classic,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let open = slice_mesh(&mesh, &settings).unwrap();
        let open_n = support_fill_layers(&open);
        assert!(open_n >= 10, "expected auto support, got {open_n}");
        let mut blocker = elysian_model::ModelVolume::model_part(
            "block",
            TriangleMesh::aabb_box(
                glam::Vec3::new(-1.0, -1.0, 7.5),
                glam::Vec3::new(25.0, 25.0, 13.0),
            ),
            2,
        );
        blocker.volume_type = elysian_model::VolumeType::SupportBlocker;
        let blocked = slice_volumes(
            &[
                elysian_model::ModelVolume::model_part("table", mesh, 1),
                blocker,
            ],
            &settings,
        )
        .unwrap();
        let blocked_n = support_fill_layers(&blocked);
        assert!(
            blocked_n < open_n / 2,
            "blocker should drop support: open={open_n} blocked={blocked_n}"
        );
    }

    #[test]
    fn support_enforcer_forces_steep_overhang() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let settings = SliceSettings {
            enable_support: true,
            support_type: SupportType::Classic,
            support_threshold_angle_deg: 89.0,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let auto = slice_mesh(&mesh, &settings).unwrap();
        assert_eq!(
            support_fill_layers(&auto),
            0,
            "89° threshold should skip the table slab"
        );
        let mut enforcer = elysian_model::ModelVolume::model_part(
            "enforce",
            TriangleMesh::aabb_box(glam::Vec3::ZERO, glam::Vec3::new(24.0, 24.0, 12.0)),
            2,
        );
        enforcer.volume_type = elysian_model::VolumeType::SupportEnforcer;
        let forced = slice_volumes(
            &[
                elysian_model::ModelVolume::model_part("table", mesh, 1),
                enforcer,
            ],
            &settings,
        )
        .unwrap();
        let n = support_fill_layers(&forced);
        assert!(
            n >= 10,
            "enforcer should restore support under the slab, got {n}"
        );
    }

    fn paint_at_z(
        mesh: &TriangleMesh,
        z: f32,
        paint: elysian_model::TrianglePaint,
    ) -> Vec<elysian_model::TrianglePaint> {
        mesh.indices
            .iter()
            .map(|&idx| {
                let [a, b, c] = mesh.triangle(idx);
                if (a.z - z).abs() < 1e-3 && (b.z - z).abs() < 1e-3 && (c.z - z).abs() < 1e-3 {
                    paint
                } else {
                    elysian_model::TrianglePaint::None
                }
            })
            .collect()
    }

    #[test]
    fn painted_support_enforcer_forces_steep_overhang() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let settings = SliceSettings {
            enable_support: true,
            support_type: SupportType::Classic,
            support_threshold_angle_deg: 89.0,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let mut part = elysian_model::ModelVolume::model_part("table", mesh.clone(), 1);
        part.triangle_support = paint_at_z(&mesh, 8.0, elysian_model::TrianglePaint::Enforcer);
        assert!(part.has_support_paint());
        let forced = slice_volumes(&[part], &settings).unwrap();
        let n = support_fill_layers(&forced);
        assert!(n >= 10, "painted underside should restore support, got {n}");
    }

    #[test]
    fn painted_support_blocker_clears_table_overhang() {
        let mesh = TriangleMesh::overhang_table(8.0, 8.0, 24.0, 4.0);
        let settings = SliceSettings {
            enable_support: true,
            support_type: SupportType::Classic,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let open_n = support_fill_layers(&slice_mesh(&mesh, &settings).unwrap());
        let mut part = elysian_model::ModelVolume::model_part("table", mesh.clone(), 1);
        part.triangle_support = paint_at_z(&mesh, 8.0, elysian_model::TrianglePaint::Blocker);
        let blocked = slice_volumes(&[part], &settings).unwrap();
        let blocked_n = support_fill_layers(&blocked);
        assert!(
            blocked_n < open_n / 2,
            "painted blocker should drop support: open={open_n} blocked={blocked_n}"
        );
    }

    #[test]
    fn parameter_modifier_densifies_infill() {
        let body = TriangleMesh::cube(20.0);
        let mut inset = TriangleMesh::cube(10.0);
        inset.translate(glam::Vec3::new(5.0, 5.0, 5.0));
        let settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            infill_density: 0.15,
            wall_loops: 2,
            ..SliceSettings::default()
        };
        let open = slice_mesh(&body, &settings).unwrap();
        let mut modifier = elysian_model::ModelVolume::model_part("dense", inset, 2);
        modifier.volume_type = elysian_model::VolumeType::Modifier;
        modifier
            .config
            .insert("sparse_infill_density".into(), "100%".into());
        let denser = slice_volumes(
            &[
                elysian_model::ModelVolume::model_part("body", body, 1),
                modifier,
            ],
            &settings,
        )
        .unwrap();
        let mid_open = &open.layers[open.layers.len() / 2];
        let mid_mod = &denser.layers[denser.layers.len() / 2];
        let fill = |layer: &Layer| {
            polyline_len_mm(&layer.infill)
                + polyline_len_mm(&layer.combined_infill)
                + polyline_len_mm(&layer.solid_infill)
                + polyline_len_mm(&layer.floating_vertical_shell)
        };
        let a = fill(mid_open);
        let b = fill(mid_mod);
        assert!(
            b > a * 1.5,
            "100% modifier should add infill: open={a} dense={b}"
        );
        assert_eq!(mid_mod.region_infill.len(), 2);
    }

    #[test]
    fn parameter_modifier_adds_inner_walls() {
        let body = TriangleMesh::cube(20.0);
        let mut inset = TriangleMesh::cube(10.0);
        inset.translate(glam::Vec3::new(5.0, 5.0, 5.0));
        let settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            wall_loops: 2,
            ..SliceSettings::default()
        };
        let open = slice_mesh(&body, &settings).unwrap();
        let mut modifier = elysian_model::ModelVolume::model_part("shells", inset, 2);
        modifier.volume_type = elysian_model::VolumeType::Modifier;
        modifier.config.insert("wall_loops".into(), "6".into());
        let thick = slice_volumes(
            &[
                elysian_model::ModelVolume::model_part("body", body, 1),
                modifier,
            ],
            &settings,
        )
        .unwrap();
        let a = polyline_len_mm(&open.layers[open.layers.len() / 2].inner_walls);
        let b = polyline_len_mm(&thick.layers[thick.layers.len() / 2].inner_walls);
        assert!(b > a * 1.5, "extra walls in modifier: open={a} thick={b}");
    }

    #[test]
    fn different_extruders_keep_separate_regions() {
        let left = TriangleMesh::cube(20.0);
        let mut right = TriangleMesh::cube(20.0);
        right.translate(glam::Vec3::new(25.0, 0.0, 0.0));
        let mut a = elysian_model::ModelVolume::model_part("left", left, 1);
        a.config.insert("extruder".into(), "1".into());
        let mut b = elysian_model::ModelVolume::model_part("right", right, 2);
        b.config.insert("extruder".into(), "2".into());
        let settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let sliced = slice_volumes(&[a, b], &settings).unwrap();
        let mid = &sliced.layers[sliced.layers.len() / 2];
        assert_eq!(mid.region_infill.len(), 2);
        assert_eq!(mid.region_outer_walls.len(), 2);
        assert!(
            !mid.region_infill[0].is_empty() && !mid.region_infill[1].is_empty(),
            "both filaments should occupy the mid layer"
        );
        assert!(
            !mid.region_outer_walls[0].is_empty() && !mid.region_outer_walls[1].is_empty(),
            "both filaments should keep their own outer walls"
        );
        assert_eq!(mid.region_fills.len(), 2);
        assert!(
            mid.region_fills[0].has_sparse() || mid.region_fills[0].has_solid(),
            "region 0 should keep its own fill paths"
        );
        assert!(
            mid.region_fills[1].has_sparse() || mid.region_fills[1].has_solid(),
            "region 1 should keep its own fill paths"
        );
    }

    #[test]
    fn interface_shells_add_contact_skins() {
        let lower = TriangleMesh::cube(20.0);
        let mut upper = TriangleMesh::cube(20.0);
        upper.translate(glam::Vec3::new(0.0, 0.0, 10.0));
        let mut a = elysian_model::ModelVolume::model_part("lower", lower, 1);
        a.config.insert("extruder".into(), "1".into());
        let mut b = elysian_model::ModelVolume::model_part("upper", upper, 2);
        b.config.insert("extruder".into(), "2".into());
        let mut settings = SliceSettings {
            infill_pattern: InfillPattern::Rectilinear,
            interface_shells: false,
            ..SliceSettings::default()
        };
        let off = slice_volumes(&[a.clone(), b.clone()], &settings).unwrap();
        settings.interface_shells = true;
        let on = slice_volumes(&[a, b], &settings).unwrap();
        let skin = |layers: &[Layer]| {
            layers
                .iter()
                .map(|l| {
                    polyline_len_mm(&l.solid_infill)
                        + polyline_len_mm(&l.top_surface)
                        + polyline_len_mm(&l.bottom_surface)
                })
                .sum::<f64>()
        };
        let a_len = skin(&off.layers);
        let b_len = skin(&on.layers);
        assert!(
            b_len > a_len * 1.05,
            "C++ interface_shells should add skins at the material joint: off={a_len} on={b_len}"
        );
    }

    #[test]
    fn letter_volume_keeps_floating_vertical_shell() {
        let body = TriangleMesh::aabb_box(glam::Vec3::ZERO, glam::Vec3::new(20.0, 20.0, 8.0));
        let rib = TriangleMesh::aabb_box(
            glam::Vec3::new(8.0, 0.0, 8.0),
            glam::Vec3::new(12.0, 20.0, 20.0),
        );
        let mut base = elysian_model::ModelVolume::model_part("body", body, 1);
        base.config.insert("extruder".into(), "1".into());
        let mut letter = elysian_model::ModelVolume::model_part("letter", rib, 2);
        letter.config.insert("extruder".into(), "2".into());
        let settings = thin_rib_settings();
        let sliced = slice_volumes(&[base, letter], &settings).unwrap();
        assert!(
            sliced
                .layers
                .iter()
                .any(|l| !l.floating_vertical_shell.is_empty()),
            "thin letter extra shells over sparse should stay floating"
        );
        let mid = &sliced.layers[sliced.layers.len() / 2];
        assert!(mid.region_infill.len() >= 2);
    }

    fn paint_on_y(
        mesh: &TriangleMesh,
        y: f32,
        paint: elysian_model::TrianglePaint,
    ) -> Vec<elysian_model::TrianglePaint> {
        mesh.indices
            .iter()
            .map(|&idx| {
                let [a, b, c] = mesh.triangle(idx);
                if (a.y - y).abs() < 1e-3 && (b.y - y).abs() < 1e-3 && (c.y - y).abs() < 1e-3 {
                    paint
                } else {
                    elysian_model::TrianglePaint::None
                }
            })
            .collect()
    }

    #[test]
    fn painted_seam_moves_start_off_rear() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            seam: SeamPosition::Aligned,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let open = slice_mesh(&mesh, &settings).unwrap();
        let mut part = elysian_model::ModelVolume::model_part("cube", mesh.clone(), 1);
        part.triangle_seam = paint_on_y(&mesh, 0.0, elysian_model::TrianglePaint::Enforcer);
        let painted = slice_volumes(&[part], &settings).unwrap();
        let mid_open = &open.layers[open.layers.len() / 2];
        let mid_paint = &painted.layers[painted.layers.len() / 2];
        let open_y = mid_open.outer_walls[0][0].to_mm().1;
        let paint_y = mid_paint.outer_walls[0][0].to_mm().1;
        assert!(
            open_y > 15.0,
            "aligned default should sit on +Y, got {open_y}"
        );
        assert!(
            paint_y < 5.0,
            "painted seam should sit on Y=0, got {paint_y}"
        );
    }

    #[test]
    fn painted_fuzzy_skin_jitters_without_global_fuzzy() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            fuzzy_skin: FuzzySkinType::None,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let open = slice_mesh(&mesh, &settings).unwrap();
        let mut part = elysian_model::ModelVolume::model_part("cube", mesh.clone(), 1);
        part.triangle_fuzzy_skin = paint_on_y(&mesh, 0.0, elysian_model::TrianglePaint::Enforcer);
        let painted = slice_volumes(&[part], &settings).unwrap();
        let mid_open = &open.layers[open.layers.len() / 2];
        let mid_paint = &painted.layers[painted.layers.len() / 2];
        let open_n = mid_open.outer_walls.iter().map(|w| w.len()).sum::<usize>();
        let paint_n = mid_paint.outer_walls.iter().map(|w| w.len()).sum::<usize>();
        assert!(
            paint_n > open_n * 4,
            "painted fuzzy should densify walls: open={open_n} painted={paint_n}"
        );
    }

    fn conflict_fixture(points: &[(f64, f64)], role: u8) -> SliceResult {
        let path = points.iter().map(|&(x, y)| Point::from_mm(x, y)).collect();
        let mut layer = Layer {
            z_mm: 0.1,
            index: 0,
            height_mm: 0.2,
            print_z_mm: 0.2,
            contours: vec![],
            outer_walls: vec![],
            inner_walls: vec![],
            gap_infill: vec![],
            infill_region: vec![],
            infill: vec![],
            combined_infill: vec![],
            combined_infill_height_mm: 0.0,
            solid_infill: vec![],
            floating_vertical_shell: vec![],
            floating_areas: vec![],
            top_surface: vec![],
            bottom_surface: vec![],
            bridge: vec![],
            support: vec![],
            support_interface: vec![],
            support_region: vec![],
            skirt: vec![],
            brim: vec![],
            ironing: vec![],
            support_ironing: vec![],
            prime_tower: vec![],
            top_region: vec![],
            support_enforcer: vec![],
            support_blocker: vec![],
            region_infill: vec![],
            region_settings: vec![],
            region_outer_walls: vec![],
            region_inner_walls: vec![],
            region_gap_infill: vec![],
            region_fills: vec![],
            lift_overhangs: vec![],
        };
        match role {
            0 => layer.outer_walls.push(path),
            1 => layer.support.push(path),
            2 => layer.support_interface.push(path),
            3 => layer.support_ironing.push(path),
            _ => unreachable!(),
        }
        SliceResult {
            layers: vec![layer],
        }
    }

    #[test]
    fn path_conflict_index_matches_brute_force() {
        let brute = |a: &Layer, b: &Layer| {
            conflict_paths(a).any(|(pa, ra)| {
                conflict_paths(b).any(|(pb, rb)| {
                    pa.windows(2).any(|sa| {
                        pb.windows(2)
                            .any(|sb| conflict_segments(sa[0], sa[1], sb[0], sb[1], ra && rb))
                    })
                })
            })
        };
        let cases = [
            ([(0., 0.), (10., 0.)], [(5., -5.), (5., 5.)]),
            ([(0., 0.), (10., 0.)], [(5., 0.0004), (15., 0.0004)]),
            ([(0., 0.), (10., 0.)], [(5., 0.0006), (15., 0.0006)]),
            // Near-vertical overlap can pass despite widely separated Y bounds.
            ([(0., 0.), (0.0001, 1.)], [(0.00005, 10.), (0.00015, 11.)]),
            ([(0., 0.), (0., 1.)], [(0., 10.), (0., 11.)]),
            ([(0., 0.), (0., 0.)], [(0., -1.), (0., 1.)]),
            ([(-5., -1.), (5., 1.)], [(0., -5.), (0., 5.)]),
            ([(0., 0.), (10., 0.)], [(0.01, -5.), (0.01, 5.)]),
        ];
        for (pa, pb) in cases {
            for reverse in [false, true] {
                for roles in [(0, 0), (1, 2), (1, 3)] {
                    let mut a = conflict_fixture(&pa, roles.0);
                    let mut b = conflict_fixture(&pb, roles.1);
                    if reverse {
                        std::mem::swap(&mut a, &mut b);
                    }
                    // Force internal tree nodes, with unrelated segments on both sides.
                    for i in 0..32 {
                        let x = (i as f64 - 16.) * 100.;
                        b.layers[0]
                            .outer_walls
                            .push(vec![Point::from_mm(x, 200.), Point::from_mm(x + 1., 201.)]);
                    }
                    assert_eq!(
                        conflict_layer_segments(&a.layers[0], &b.layers[0]).0,
                        brute(&a.layers[0], &b.layers[0]),
                        "{pa:?}, {pb:?}, {reverse}, {roles:?}"
                    );
                }
            }
        }
        let mut seed = 7_u64;
        let mut coordinate = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 32) as i32 as f64 / 100_000_000.
        };
        for _ in 0..100 {
            let mut a = conflict_fixture(&[], 0);
            let mut b = conflict_fixture(&[], 0);
            for layer in [&mut a.layers[0], &mut b.layers[0]] {
                for _ in 0..24 {
                    layer.outer_walls.push(vec![
                        Point::from_mm(coordinate(), coordinate()),
                        Point::from_mm(coordinate(), coordinate()),
                    ]);
                }
            }
            assert_eq!(
                conflict_layer_segments(&a.layers[0], &b.layers[0]).0,
                brute(&a.layers[0], &b.layers[0])
            );
        }
    }

    #[test]
    fn path_conflict_dense_nested_paths_bound_candidate_work() {
        let ring = |radius: f64| {
            let points: Vec<_> = (0..=10_000)
                .map(|i| {
                    let angle = std::f64::consts::TAU * i as f64 / 10_000.;
                    (radius * angle.cos(), radius * angle.sin())
                })
                .collect();
            conflict_fixture(&points, 0)
        };
        let outer = ring(100.);
        let inner = ring(50.);
        let (conflict, work) = conflict_layer_segments(&outer.layers[0], &inner.layers[0]);
        assert!(!conflict);
        println!("dense nested paths: {work} node visits and segment checks");
        assert!(work < 1_000_000, "candidate work was {work}");
        assert!(check_print_path_conflicts(&[outer, inner]).is_ok());
    }

    #[test]
    fn path_conflict_disjoint_nested_rings_clear() {
        let outer = conflict_fixture(&[(0., 0.), (10., 0.), (10., 10.), (0., 10.), (0., 0.)], 0);
        let inner = conflict_fixture(&[(2., 2.), (8., 2.), (8., 8.), (2., 8.), (2., 2.)], 0);
        assert!(check_print_path_conflicts(&[outer, inner]).is_ok());
    }

    #[test]
    fn path_conflict_separated_paths_with_overlapping_bounds_clear() {
        let a = conflict_fixture(&[(0., 0.), (10., 10.)], 0);
        let b = conflict_fixture(&[(0., 1.), (9., 10.)], 0);
        assert!(check_print_path_conflicts(&[a, b]).is_ok());
    }

    #[test]
    fn path_conflict_crossing_requires_endpoint_clearance() {
        for (x, conflict) in [
            (0., false),
            (0.009, false),
            (0.01, false),
            (0.011, true),
            (5., true),
        ] {
            let a = conflict_fixture(&[(0., 0.), (10., 0.)], 0);
            let b = conflict_fixture(&[(x, -5.), (x, 5.)], 0);
            assert_eq!(
                check_print_path_conflicts(&[a, b]).is_err(),
                conflict,
                "x={x}"
            );
        }
    }

    #[test]
    fn path_conflict_collinear_overlap_uses_strict_threshold() {
        for (length, conflict) in [
            (0., false),
            (0.009, false),
            (0.01, false),
            (0.011, true),
            (5., true),
        ] {
            let a = conflict_fixture(&[(0., 0.), (10., 0.)], 0);
            let b = conflict_fixture(&[(10. - length, 0.), (20., 0.)], 0);
            assert_eq!(
                check_print_path_conflicts(&[a, b]).is_err(),
                conflict,
                "length={length}"
            );
        }
        // Reference Line::overlap divides the X overlap by the X direction;
        // vertical collinear segments produce NaN and are not conflicts.
        assert!(check_print_path_conflicts(&[
            conflict_fixture(&[(0., 0.), (0., 10.)], 0),
            conflict_fixture(&[(0., 5.), (0., 20.)], 0),
        ])
        .is_ok());
    }

    #[test]
    fn path_conflict_support_crossings_use_reference_roles_and_threshold() {
        for (r1, r2, distance, conflict) in [
            (1, 1, 5., false),
            (1, 2, 100., false),
            (2, 2, 101., true),
            (0, 1, 5., true),
            (2, 0, 5., true),
            (1, 3, 5., true),
        ] {
            let a = conflict_fixture(&[(-distance, 0.), (distance, 0.)], r1);
            let b = conflict_fixture(&[(0., -distance), (0., distance)], r2);
            assert_eq!(
                check_print_path_conflicts(&[a, b]).is_err(),
                conflict,
                "roles={r1},{r2}, distance={distance}"
            );
        }
        assert!(check_print_path_conflicts(&[
            conflict_fixture(&[(0., 0.), (10., 0.)], 1),
            conflict_fixture(&[(5., 0.), (20., 0.)], 2),
        ])
        .is_err());
    }

    #[test]
    fn path_conflict_different_layers_and_same_object_clear() {
        let a = conflict_fixture(&[(-5., 0.), (5., 0.)], 0);
        let mut b = conflict_fixture(&[(0., -5.), (0., 5.)], 0);
        b.layers[0].print_z_mm = 0.4;
        assert!(check_print_path_conflicts(&[a.clone(), b]).is_ok());
        let mut same = a;
        same.layers[0]
            .outer_walls
            .push(vec![Point::from_mm(0., -5.), Point::from_mm(0., 5.)]);
        assert!(check_print_path_conflicts(&[same]).is_ok());
    }

    #[test]
    fn overlapping_cubes_conflict() {
        let a = TriangleMesh::cube(20.0);
        let mut b = TriangleMesh::cube(20.0);
        assert!(objects_conflict(&a, &b));
        assert!(check_print_object_conflicts(std::slice::from_ref(&a)).is_ok());
        assert!(check_print_object_conflicts(&[a.clone(), b.clone()]).is_err());
        b.translate(glam::Vec3::new(40.0, 0.0, 0.0));
        assert!(!objects_conflict(&a, &b));
        check_print_object_conflicts(&[a, b]).unwrap();
    }

    #[test]
    fn stacked_cubes_mesh_aabb_conflict_paths_may_clear() {
        let a = TriangleMesh::cube(20.0);
        let mut b = TriangleMesh::cube(20.0);
        b.translate(glam::Vec3::new(0.0, 0.0, 25.0));
        assert!(!objects_conflict(&a, &b));
        let settings = SliceSettings::default();
        let sa = slice_mesh(&a, &settings).unwrap();
        let sb = slice_mesh(&b, &settings).unwrap();
        check_print_path_conflicts(&[sa, sb]).unwrap();
    }

    #[test]
    fn independent_support_coalesces_when_max_height_allows() {
        let mesh = TriangleMesh::cube(20.0);
        let mut settings = SliceSettings {
            enable_support: true,
            support_type: elysian_config::SupportType::Classic,
            independent_support_layer_height: true,
            max_layer_height_mm: 0.4,
            enable_prime_tower: false,
            ..SliceSettings::default()
        };
        let sliced = slice_mesh(&mesh, &settings).unwrap();
        let support_layers = sliced
            .layers
            .iter()
            .filter(|l| !l.support.is_empty() || !l.support_interface.is_empty())
            .count();
        settings.independent_support_layer_height = false;
        let every = slice_mesh(&mesh, &settings).unwrap();
        let every_n = every
            .layers
            .iter()
            .filter(|l| !l.support.is_empty() || !l.support_interface.is_empty())
            .count();
        assert!(
            support_layers <= every_n,
            "independent support should not add layers: independent={support_layers} every={every_n}"
        );
    }

    #[test]
    fn paint_color_adds_region_settings() {
        let mesh = TriangleMesh::cube(20.0);
        let settings = SliceSettings {
            filament_count: 2,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let mut part = elysian_model::ModelVolume::model_part("cube", mesh.clone(), 1);
        part.triangle_color = mesh.indices.iter().map(|_| String::from("8")).collect();
        let sliced = slice_volumes(&[part], &settings).unwrap();
        let mid = &sliced.layers[sliced.layers.len() / 2];
        assert!(
            mid.region_settings.len() >= 2,
            "paint_color should split an AMS region, got {}",
            mid.region_settings.len()
        );
    }

    #[test]
    fn adaptive_layer_height_refines_sloped_geometry() {
        let settings = SliceSettings {
            min_layer_height_mm: 0.08,
            max_layer_height_mm: 0.28,
            layer_height_mm: 0.20,
            ..SliceSettings::default()
        };

        // Build a 20mm tall wedge (vertical walls on bottom, gentle 30-deg slope on top).
        let cube = TriangleMesh::cube(20.0);
        let cube_profile = LayerHeightProfile::adaptive_for_mesh(&cube, &settings, 0.2, 1.0);
        let cube_plan = layer_plan_with_profile(&cube, &settings, &cube_profile).unwrap();

        let mut wedge = TriangleMesh::cube(20.0);
        for v in &mut wedge.vertices {
            if v.z > 10.0 && v.x > 10.0 {
                v.z = 14.0;
            }
        }
        let wedge_profile = LayerHeightProfile::adaptive_for_mesh(&wedge, &settings, 0.2, 1.0);
        let wedge_plan = layer_plan_with_profile(&wedge, &settings, &wedge_profile).unwrap();

        let min_wedge_h = wedge_plan
            .iter()
            .skip(1)
            .map(|l| l.height_mm)
            .fold(f64::INFINITY, f64::min);
        let max_cube_h = cube_plan
            .iter()
            .skip(1)
            .map(|l| l.height_mm)
            .fold(0.0_f64, f64::max);
        assert!(
            min_wedge_h < max_cube_h - 0.05,
            "sloped wedge should refine below vertical cube height: wedge={min_wedge_h} cube={max_cube_h}"
        );
        let sliced = slice_mesh_with_profile(&wedge, &settings, &wedge_profile).unwrap();
        assert!(!sliced.layers.is_empty());
    }

    #[test]
    fn slice_objects_and_plates_parallel_report_progress_and_cancel() {
        let settings = SliceSettings::default();
        let make_vol = |dx: f32| {
            let mut m = TriangleMesh::cube(8.0);
            for v in &mut m.vertices {
                v.x += dx;
            }
            vec![elysian_model::ModelVolume::model_part("c", m, 1)]
        };
        let objects = vec![make_vol(0.0), make_vol(30.0), make_vol(60.0)];
        let cancel = AtomicBool::new(false);
        let max_frac = std::sync::Mutex::new(0.0_f32);
        let results = slice_objects_parallel(&objects, &settings, &cancel, |p| {
            let mut g = max_frac.lock().unwrap();
            if p.fraction > *g {
                *g = p.fraction;
            }
        })
        .unwrap();
        assert_eq!(results.len(), 3);
        assert!((*max_frac.lock().unwrap() - 1.0).abs() < 1e-6);

        let plate_results = slice_plates_parallel(&objects, &settings, &cancel, |_| {}).unwrap();
        assert_eq!(plate_results.len(), 3);

        // Pre-cancelled token returns SlicerError::Cancelled immediately.
        let cancelled = AtomicBool::new(true);
        let err = slice_objects_parallel(&objects, &settings, &cancelled, |_| {}).unwrap_err();
        assert!(matches!(err, SlicerError::Cancelled));
    }

    #[test]
    fn parallel_rear_seam_perimeters_match_single_thread() {
        let settings = SliceSettings {
            seam: SeamPosition::Rear,
            ..SliceSettings::default()
        };
        let mesh = TriangleMesh::cube(12.0);
        let one = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| slice_mesh(&mesh, &settings).unwrap());
        let many = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap()
            .install(|| slice_mesh(&mesh, &settings).unwrap());
        assert_eq!(one.layers.len(), many.layers.len());
        for (a, b) in one.layers.iter().zip(&many.layers) {
            assert_eq!(a.outer_walls, b.outer_walls);
            assert_eq!(a.inner_walls, b.inner_walls);
            assert_eq!(a.infill, b.infill);
        }
    }

    #[test]
    fn bambu_paint_color_codec_and_subtraction_prevent_double_extrusion() {
        assert_eq!(decode_bambu_paint_color(""), None);
        assert_eq!(decode_bambu_paint_color("0"), None);
        assert_eq!(decode_bambu_paint_color("4"), Some(1));
        assert_eq!(decode_bambu_paint_color("8"), Some(2));
        assert_eq!(decode_bambu_paint_color("0C"), Some(3));
        assert_eq!(decode_bambu_paint_color("1C"), Some(4));
        assert_eq!(decode_bambu_paint_color("5C"), Some(8));
        assert_eq!(decode_bambu_paint_color("DC"), Some(16));
        for f in 1..=20 {
            let enc = encode_bambu_paint_color(f);
            assert_eq!(
                decode_bambu_paint_color(&enc),
                Some(f),
                "roundtrip f={f} enc={enc}"
            );
        }
        // Subdivided 2-child triangle: root split_sides=1 (0x1), two leaves "8" (fil 2) and "4" (fil 1)
        // -> "481" or "881" (dominant fil 2).
        assert_eq!(decode_bambu_paint_color("881"), Some(2));

        // Painted cube must subtract painted area from base slot 0 (no double extrusion).
        let mesh = TriangleMesh::cube(16.0);
        let settings = SliceSettings {
            filament_count: 4,
            infill_pattern: InfillPattern::Rectilinear,
            ..SliceSettings::default()
        };
        let mut part = elysian_model::ModelVolume::model_part("cube", mesh.clone(), 1);
        part.triangle_color = mesh.indices.iter().map(|_| String::from("0C")).collect();
        let sliced = slice_volumes(&[part], &settings).unwrap();
        let mid = &sliced.layers[sliced.layers.len() / 2];
        assert_eq!(mid.region_settings.len(), 2);
        assert_eq!(mid.region_settings[1].wall_filament, 3, "0C -> filament 3");
        assert!(
            mid.region_outer_walls[0].is_empty(),
            "base slot 0 must be subtracted so painted region does not double-extrude"
        );
        assert!(!mid.region_outer_walls[1].is_empty());
    }

    #[test]
    fn single_volume_per_object_region_overrides_apply() {
        let mesh = TriangleMesh::cube(16.0);
        let mut base = SliceSettings::bbl_0_20();
        base.wall_loops = 3;
        base.infill_density = 0.15;
        base.filament_count = 4;

        let plain = elysian_model::ModelVolume::model_part("cube", mesh.clone(), 1);
        let mut overridden = elysian_model::ModelVolume::model_part("cube", mesh, 1);
        overridden.config.insert("wall_loops".into(), "2".into());
        overridden
            .config
            .insert("sparse_infill_density".into(), "100%".into());
        overridden.config.insert("extruder".into(), "2".into());

        let r_plain = slice_volumes(&[plain], &base).unwrap();
        let r_over = slice_volumes(&[overridden], &base).unwrap();
        let mid_plain = &r_plain.layers[r_plain.layers.len() / 2];
        let mid_over = &r_over.layers[r_over.layers.len() / 2];

        assert_eq!(mid_plain.inner_walls.len(), 2, "3 walls -> 2 inner walls");
        assert_eq!(mid_over.inner_walls.len(), 1, "2 walls -> 1 inner wall");
        let len_plain =
            polyline_len_mm(&mid_plain.infill) + polyline_len_mm(&mid_plain.solid_infill);
        let len_over = polyline_len_mm(&mid_over.infill) + polyline_len_mm(&mid_over.solid_infill);
        assert!(
            len_over > len_plain * 2.5,
            "100% infill override should drastically exceed 15%: over={len_over:.1} plain={len_plain:.1}"
        );
        assert_eq!(mid_over.region_settings.len(), 1);
        assert_eq!(mid_over.region_settings[0].wall_filament, 2);
    }

    fn layer_contours(res: &SliceResult) -> Vec<Vec<Polygon>> {
        res.layers.iter().map(|l| l.contours.clone()).collect()
    }

    #[test]
    fn single_part_volume_slice_uses_plane_source() {
        let vols = vec![elysian_model::ModelVolume::model_part(
            "c",
            TriangleMesh::cube(10.0),
            1,
        )];
        let settings = SliceSettings::default();
        let mut calls = 0;
        let res = slice_volumes_with_planes(
            &vols,
            &settings,
            None,
            None,
            |_| {},
            |mesh, zs| {
                calls += 1;
                cpu_plane_contours(mesh, zs, None)
            },
        )
        .unwrap();
        assert_eq!(
            calls, 1,
            "single-part shortcut must not bypass the plane source"
        );
        let cpu = slice_volumes(&vols, &settings).unwrap();
        assert_eq!(layer_contours(&res), layer_contours(&cpu));
    }

    #[test]
    fn plane_source_wrong_layer_count_is_an_error() {
        let settings = SliceSettings::default();
        let short = |_: &TriangleMesh, zs: &[f64]| Ok(vec![Vec::new(); zs.len() - 1]);
        let single = vec![elysian_model::ModelVolume::model_part(
            "c",
            TriangleMesh::cube(10.0),
            1,
        )];
        let err =
            slice_volumes_with_planes(&single, &settings, None, None, |_| {}, short).unwrap_err();
        assert!(
            matches!(err, SlicerError::ContourLayerCount { .. }),
            "{err}"
        );

        let mut negative =
            elysian_model::ModelVolume::model_part("hole", TriangleMesh::cube(4.0), 2);
        negative.volume_type = elysian_model::VolumeType::Negative;
        let multi = vec![single[0].clone(), negative];
        let err =
            slice_volumes_with_planes(&multi, &settings, None, None, |_| {}, short).unwrap_err();
        assert!(
            matches!(err, SlicerError::ContourLayerCount { .. }),
            "volume path must not silently recompute bad output: {err}"
        );

        let err = slice_mesh_with_planes(
            &TriangleMesh::cube(10.0),
            &settings,
            None,
            None,
            |_| {},
            short,
        )
        .unwrap_err();
        assert!(
            matches!(err, SlicerError::ContourLayerCount { .. }),
            "{err}"
        );
    }

    #[test]
    fn plane_source_error_fails_volume_slice() {
        let settings = SliceSettings::default();
        let mut negative =
            elysian_model::ModelVolume::model_part("hole", TriangleMesh::cube(4.0), 2);
        negative.volume_type = elysian_model::VolumeType::Negative;
        let vols = vec![
            elysian_model::ModelVolume::model_part("c", TriangleMesh::cube(10.0), 1),
            negative,
        ];
        let mut calls = 0;
        let err = slice_volumes_with_planes(
            &vols,
            &settings,
            None,
            None,
            |_| {},
            |mesh, zs| {
                calls += 1;
                if calls == 2 {
                    Err(SlicerError::ContourBackend("negative failed".into()))
                } else {
                    cpu_plane_contours(mesh, zs, None)
                }
            },
        )
        .unwrap_err();
        assert!(matches!(err, SlicerError::ContourBackend(_)), "{err}");
    }

    #[test]
    fn plane_source_sees_shrink_and_adaptive_planes() {
        let settings = SliceSettings {
            filament_shrink_percent: 98.0,
            ..SliceSettings::default()
        };
        let mesh = TriangleMesh::cube(10.0);
        let profile = LayerHeightProfile::adaptive_for_mesh(&mesh, &settings, 0.5, 5.0);
        let mut seen = (0usize, 0.0f32);
        let res = slice_mesh_with_planes(
            &mesh,
            &settings,
            Some(&profile),
            None,
            |_| {},
            |m, zs| {
                seen = (zs.len(), m.vertices.iter().map(|v| v.x).fold(0.0, f32::max));
                cpu_plane_contours(m, zs, None)
            },
        )
        .unwrap();
        let cpu = slice_mesh_with_profile(&mesh, &settings, &profile).unwrap();
        assert_eq!(seen.0, cpu.layers.len());
        assert!(
            seen.1 > 10.0,
            "plane source must get the shrink-compensated mesh"
        );
        assert_eq!(layer_contours(&res), layer_contours(&cpu));
    }

    #[test]
    fn cpu_plane_contours_honors_cancel() {
        let cancel = AtomicBool::new(true);
        let err =
            cpu_plane_contours(&TriangleMesh::cube(10.0), &[1.0, 2.0], Some(&cancel)).unwrap_err();
        assert!(matches!(err, SlicerError::Cancelled));
    }

    #[test]
    fn slice_with_progress_streams_stages_and_cancels() {
        let mesh = TriangleMesh::cube(16.0);
        let settings = SliceSettings::default();
        let cancel = AtomicBool::new(false);
        let stages = std::sync::Mutex::new(Vec::new());
        let res = slice_with_progress(&mesh, &settings, None, &cancel, &|p| {
            stages.lock().unwrap().push(p.stage);
        })
        .unwrap();
        assert!(!res.layers.is_empty());
        let seen = stages.into_inner().unwrap();
        assert!(seen.contains(&SliceStage::Contours));
        assert!(seen.contains(&SliceStage::Perimeters));
        assert!(seen.contains(&SliceStage::Infill));
        assert!(seen.contains(&SliceStage::Complete));

        // Cancel mid-slice from the first Perimeters callback.
        let mid_cancel = AtomicBool::new(false);
        let err = slice_with_progress(&mesh, &settings, None, &mid_cancel, &|p| {
            if p.stage == SliceStage::Perimeters {
                mid_cancel.store(true, Ordering::Relaxed);
            }
        })
        .unwrap_err();
        assert!(matches!(err, SlicerError::Cancelled));
    }

    #[test]
    fn precise_outer_wall_and_prime_volume_affect_toolpaths() {
        let mesh = TriangleMesh::cube(16.0);
        let s_off = SliceSettings {
            wall_loops: 2,
            precise_outer_wall: false,
            ..SliceSettings::default()
        };
        let mut s_on = s_off.clone();
        s_on.precise_outer_wall = true;
        let r_off = slice_mesh(&mesh, &s_off).unwrap();
        let r_on = slice_mesh(&mesh, &s_on).unwrap();
        let mid_off = &r_off.layers[r_off.layers.len() / 2];
        let mid_on = &r_on.layers[r_on.layers.len() / 2];
        let len_off = polyline_len_mm(&mid_off.inner_walls);
        let len_on = polyline_len_mm(&mid_on.inner_walls);
        assert!(
            len_on < len_off,
            "precise_outer_wall pushes inner wall inward: on={len_on:.3} off={len_off:.3}"
        );

        let p_low = SliceSettings {
            enable_prime_tower: true,
            filament_count: 2,
            wall_filament: 1,
            sparse_infill_filament: 2,
            prime_tower_width_mm: 30.0,
            filament_prime_volume: 25.0,
            ..SliceSettings::default()
        };
        let mut p_high = p_low.clone();
        p_high.filament_prime_volume = 120.0;
        let mut layers_low = slice_mesh(&mesh, &p_low).unwrap();
        let mut layers_high = slice_mesh(&mesh, &p_high).unwrap();
        let tl_low = polyline_len_mm(&layers_low.layers[1].prime_tower);
        let tl_high = polyline_len_mm(&layers_high.layers[1].prime_tower);
        assert!(
            tl_high > tl_low,
            "larger filament_prime_volume should increase prime tower hatch length: high={tl_high:.1} low={tl_low:.1}"
        );
        let _ = (&mut layers_low, &mut layers_high);
    }

    #[test]
    fn triangle_selector_subdivision_separates_vertical_paint_bands() {
        // Vertical triangle spanning Z=0..20mm split on all 3 sides (code 0x3):
        //   child 0: [a(z=0), mab(z=0), mca(z=10)]  -> F1 ("4")
        //   child 1: [mab(z=0), b(z=0), mbc(z=10)]  -> F1 ("4")
        //   child 2: [mbc(z=10), c(z=20), mca(z=10)] -> F2 ("8") (upper Z=10..20 only)
        //   child 3: [mab(z=0), mbc(z=10), mca(z=10)] -> F1 ("4")
        // Deserialized right-to-left (root, child3, child2, child1, child0): "44843".
        let tri = [
            glam::Vec3::new(0.0, 0.0, 0.0),
            glam::Vec3::new(10.0, 0.0, 0.0),
            glam::Vec3::new(5.0, 0.0, 20.0),
        ];
        let mut facets = Vec::new();
        let mut distinct = std::collections::BTreeSet::new();
        expand_bambu_paint_triangle(tri, "44843", 1, &mut facets, &mut distinct);
        assert_eq!(facets.len(), 4);
        let low = slice_plane::slice_colored_facets(&facets, 2.0);
        let high = slice_plane::slice_colored_facets(&facets, 15.0);
        assert!(!low.is_empty() && low.iter().all(|s| s.2 == 1));
        assert!(!high.is_empty() && high.iter().all(|s| s.2 == 2));
    }
}
