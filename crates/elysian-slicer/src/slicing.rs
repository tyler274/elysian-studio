//! Object layering as a pure function of height + first-layer height.
//!
//! Matches Bambu `generate_object_layers` (`Slicing.cpp`) and PrusaSlicer 3.0
//! `Slic3r::Biz::Algorithms::LayerHeight::generate_object_layers`: each layer is
//! a `[bottom_z, print_z]` slab (`Domain::LayerZRange`). Contours are taken at
//! mid-slab `slice_z`; G-code / preview use `print_z` (top of the slab).
//!
//! Bambu `precise_z_height` redistributes the last five slabs so `print_z`
//! lands on the object top. PrusaSlicer 3.0 leaves a FIXME for that align.
//! With a raft, the first object slab uses `layer_height` (the bed first-print
//! height is the raft flange). Raft layers and the G-code Z lift are applied
//! after contours exist. `filament_shrink` scales XY before contours (C++
//! `slice_volumes`); Z layering is unscaled.

use elysian_config::SliceSettings;
use elysian_geom::TriangleMesh;

use crate::SlicerError;

/// Slic3r / PrusaSlicer `Domain::EPSILON`.
const EPSILON: f64 = 1e-4;

/// One object layer before contours exist (C++ `new_layers` input).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayerSpec {
    pub index: usize,
    /// Bottom of the slab (`LayerZRange::bottom_z`), object-relative until
    /// [`layer_plan`] adds the mesh AABB `zmin`.
    pub bottom_z_mm: f64,
    /// Mid-slab plane used for triangle–plane intersection (`Layer::slice_z`).
    pub slice_z_mm: f64,
    /// Top of the slab; nozzle Z after the layer (`Layer::print_z`).
    pub print_z_mm: f64,
    /// Slab thickness (`Layer::height`).
    pub height_mm: f64,
}

impl LayerSpec {
    pub fn from_range(index: usize, bottom_z_mm: f64, print_z_mm: f64) -> Self {
        let height_mm = print_z_mm - bottom_z_mm;
        Self {
            index,
            bottom_z_mm,
            slice_z_mm: 0.5 * (bottom_z_mm + print_z_mm),
            print_z_mm,
            height_mm,
        }
    }
}

/// One control point on a variable/adaptive layer-height profile (object-relative Z).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayerHeightKnot {
    pub z_mm: f64,
    pub height_mm: f64,
}

/// Piecewise-linear variable layer height profile (`LayerHeightSpline` equivalent).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LayerHeightProfile {
    pub knots: Vec<LayerHeightKnot>,
}

impl LayerHeightProfile {
    pub fn uniform(height_mm: f64) -> Self {
        Self {
            knots: vec![LayerHeightKnot {
                z_mm: 0.0,
                height_mm,
            }],
        }
    }

    pub fn from_knots(mut knots: Vec<LayerHeightKnot>) -> Self {
        knots.sort_by(|a, b| a.z_mm.total_cmp(&b.z_mm));
        Self { knots }
    }

    pub fn is_empty(&self) -> bool {
        self.knots.is_empty()
    }

    /// Sample layer height at object-relative `z_mm`, clamped to `[min_h, max_h]`.
    pub fn height_at(&self, z_mm: f64, min_h: f64, max_h: f64, fallback: f64) -> f64 {
        let lo = min_h.max(0.01);
        let hi = max_h.max(lo);
        if self.knots.is_empty() {
            return fallback.clamp(lo, hi);
        }
        if self.knots.len() == 1 || z_mm <= self.knots[0].z_mm {
            return self.knots[0].height_mm.clamp(lo, hi);
        }
        let last = self.knots.last().expect("non-empty");
        if z_mm >= last.z_mm {
            return last.height_mm.clamp(lo, hi);
        }
        let idx = self.knots.partition_point(|k| k.z_mm < z_mm);
        let a = self.knots[idx.saturating_sub(1)];
        let b = self.knots[idx.min(self.knots.len() - 1)];
        let span = b.z_mm - a.z_mm;
        let h = if span <= 1e-9 {
            a.height_mm
        } else {
            let t = ((z_mm - a.z_mm) / span).clamp(0.0, 1.0);
            a.height_mm + (b.height_mm - a.height_mm) * t
        };
        h.clamp(lo, hi)
    }

    /// Compute a curvature/slope-driven adaptive layer height profile for `mesh`.
    ///
    /// - `quality_speed`: `0.0` = finest detail (biased toward `min_layer_height_mm`),
    ///   `1.0` = fastest (biased toward `max_layer_height_mm`), `0.5` = balanced.
    /// - `smooth_radius_mm`: Gaussian smoothing radius across adjacent Z samples.
    pub fn adaptive_for_mesh(
        mesh: &TriangleMesh,
        settings: &SliceSettings,
        quality_speed: f64,
        smooth_radius_mm: f64,
    ) -> Self {
        let Some(aabb) = mesh.aabb() else {
            return Self::uniform(settings.layer_height_mm);
        };
        let height = f64::from(aabb.max.z - aabb.min.z);
        if height <= EPSILON || mesh.indices.is_empty() {
            return Self::uniform(settings.layer_height_mm);
        }
        let min_h = settings.min_layer_height_mm.max(0.04);
        let max_h = settings.max_layer_height_mm.max(min_h);
        let q = quality_speed.clamp(0.0, 1.0);
        // Step-over error tolerance scales with quality_speed (0.04 mm .. 0.30 mm).
        let delta_err = 0.04 + q * 0.26;
        let bin_mm = min_h.max(0.1);
        let n_bins = ((height / bin_mm).ceil() as usize).clamp(2, 2000);
        let step_z = height / n_bins as f64;
        let z0 = f64::from(aabb.min.z);

        // Track sharpest non-flat surface slope per Z bin (`|n.z|` in `(0.02, 0.995)`).
        let mut raw_heights = vec![max_h; n_bins];
        for tri in &mesh.indices {
            let [a, b, c] = mesh.triangle(*tri);
            let n = (b - a).cross(c - a);
            let len = n.length();
            if len <= 1e-7 {
                continue;
            }
            let nz = f64::from((n.z / len).abs());
            // Pure vertical walls (nz ~ 0) or pure flat horizontal planes (nz ~ 1)
            // don't suffer stair-stepping; sloped faces need finer layers.
            if nz <= 0.02 || nz >= 0.995 {
                continue;
            }
            // Horizontal stair-step width is `h * nz / sqrt(1 - nz^2) = h / tan_slope`.
            // Bound stair-step <= delta_err => h <= delta_err * tan_slope.
            let tan_slope = (1.0 - nz * nz).sqrt() / nz;
            let target_h = (delta_err * tan_slope).clamp(min_h, max_h);
            let t_min = (f64::from(a.z.min(b.z).min(c.z)) - z0).max(0.0);
            let t_max = (f64::from(a.z.max(b.z).max(c.z)) - z0).min(height);
            let b0 = ((t_min / step_z).floor() as usize).min(n_bins - 1);
            let b1 = ((t_max / step_z).ceil() as usize).min(n_bins - 1);
            for slot in &mut raw_heights[b0..=b1] {
                if target_h < *slot {
                    *slot = target_h;
                }
            }
        }

        // Smooth with Gaussian kernel of radius `smooth_radius_mm`.
        let radius_bins = if smooth_radius_mm > 0.0 {
            (smooth_radius_mm / step_z).ceil() as usize
        } else {
            0
        };
        let smoothed = if radius_bins > 0 {
            let sigma = (smooth_radius_mm / step_z).max(0.5);
            let two_s2 = 2.0 * sigma * sigma;
            (0..n_bins)
                .map(|i| {
                    let lo = i.saturating_sub(radius_bins);
                    let hi = (i + radius_bins).min(n_bins - 1);
                    let mut sum = 0.0;
                    let mut wsum = 0.0;
                    for (offset, &raw_h) in raw_heights[lo..=hi].iter().enumerate() {
                        let d = ((lo + offset) as f64) - (i as f64);
                        let w = (-(d * d) / two_s2).exp();
                        sum += raw_h * w;
                        wsum += w;
                    }
                    (sum / wsum.max(1e-9)).clamp(min_h, max_h)
                })
                .collect()
        } else {
            raw_heights
        };

        let knots = smoothed
            .into_iter()
            .enumerate()
            .map(|(i, h)| LayerHeightKnot {
                z_mm: (i as f64 + 0.5) * step_z,
                height_mm: h,
            })
            .collect();
        Self { knots }
    }
}

/// Generate variable-height object layers using a [`LayerHeightProfile`].
pub fn generate_object_layers_with_profile(
    object_height_mm: f64,
    settings: &SliceSettings,
    profile: &LayerHeightProfile,
) -> Vec<LayerSpec> {
    if profile.is_empty() {
        return generate_object_layers(object_height_mm, settings);
    }
    if object_height_mm <= EPSILON {
        return Vec::new();
    }
    let h0 = settings.first_object_layer_height_mm();
    let min_h = settings.min_layer_height_mm.max(0.01);
    let max_h = settings.max_layer_height_mm.max(min_h);
    let fallback = settings.layer_height_mm.clamp(min_h, max_h);

    let mut out = Vec::new();
    let mut print_z = h0;
    out.push(LayerSpec::from_range(0, 0.0, print_z));

    let mut slice_z = print_z + 0.5 * min_h;
    while slice_z < object_height_mm {
        let lo = print_z;
        let height = profile.height_at(lo + 0.5 * min_h, min_h, max_h, fallback);
        slice_z = lo + 0.5 * height;
        if slice_z + EPSILON >= object_height_mm {
            break;
        }
        print_z += height;
        out.push(LayerSpec::from_range(out.len(), lo, print_z));
        slice_z = print_z + 0.5 * min_h;
    }

    if settings.precise_z_height {
        align_last_layers_to_object_height(&mut out, object_height_mm, settings);
    }
    out
}

pub fn layer_plan_with_profile(
    mesh: &TriangleMesh,
    settings: &SliceSettings,
    profile: &LayerHeightProfile,
) -> Result<Vec<LayerSpec>, SlicerError> {
    let aabb = mesh.aabb().ok_or(SlicerError::EmptyBounds)?;
    if mesh.indices.is_empty() {
        return Err(SlicerError::EmptyMesh);
    }
    let height = (aabb.max.z - aabb.min.z) as f64;
    let mut plan = generate_object_layers_with_profile(height, settings, profile);
    let z0 = aabb.min.z as f64;
    if z0.abs() > EPSILON {
        for spec in &mut plan {
            spec.bottom_z_mm += z0;
            spec.slice_z_mm += z0;
            spec.print_z_mm += z0;
        }
    }
    Ok(plan)
}

/// Bottom/top pairs from `generate_object_layers`, plus derived slice_z / height.
pub fn generate_object_layers(object_height_mm: f64, settings: &SliceSettings) -> Vec<LayerSpec> {
    if object_height_mm <= EPSILON {
        return Vec::new();
    }

    let h0 = settings.first_object_layer_height_mm();
    let h = settings.layer_height_mm.max(1e-6);
    // C++ `SlicingParameters`: min layer height is clamped to not exceed `layer_height`.
    let min_h = settings.min_layer_height_mm.max(0.01).min(h);

    let mut out = Vec::new();
    let mut print_z = h0;
    out.push(LayerSpec::from_range(0, 0.0, print_z));

    // C++ probes the next mid-plane against object height before committing a slab.
    let mut slice_z = print_z + 0.5 * min_h;
    while slice_z < object_height_mm {
        let height = h;
        let lo = print_z;
        slice_z = lo + 0.5 * height;
        if slice_z + EPSILON >= object_height_mm {
            break;
        }
        print_z += height;
        out.push(LayerSpec::from_range(out.len(), lo, print_z));
        slice_z = print_z + 0.5 * min_h;
    }

    if settings.precise_z_height {
        align_last_layers_to_object_height(&mut out, object_height_mm, settings);
    }
    out
}

/// Bambu `adjust_layer_series_to_align_object_height`: spread the top gap
/// across the last five slabs, clamped to min/max layer height.
fn align_last_layers_to_object_height(
    plan: &mut [LayerSpec],
    object_height_mm: f64,
    settings: &SliceSettings,
) {
    if plan.len() < 6 {
        return;
    }
    let last_z = plan.last().unwrap().print_z_mm;
    if (last_z - object_height_mm).abs() < EPSILON {
        return;
    }

    let min_h = settings.min_layer_height_mm.max(0.01);
    let max_h = settings.max_layer_height_mm.max(min_h);
    let start = plan.len() - 5;
    let mut heights: Vec<f64> = plan[start..].iter().map(|s| s.height_mm).collect();
    let mut can_adjust = [true; 5];
    let need_taller = last_z < object_height_mm;
    let mut gap = (last_z - object_height_mm).abs();

    let valid_count = |can_adjust: &[bool; 5]| can_adjust.iter().filter(|b| **b).count();

    while gap > EPSILON {
        let n = valid_count(&can_adjust);
        if n == 0 {
            return;
        }
        let delta = gap / n as f64;
        let mut remain = 0.0;
        for i in 0..5 {
            if !can_adjust[i] {
                continue;
            }
            let h = &mut heights[i];
            if need_taller {
                if (*h - max_h).abs() < EPSILON {
                    remain += delta;
                    can_adjust[i] = false;
                    continue;
                }
                if *h + delta > max_h {
                    remain += *h + delta - max_h;
                    *h = max_h;
                    can_adjust[i] = false;
                } else {
                    *h += delta;
                }
            } else if (*h - min_h).abs() < EPSILON {
                remain += delta;
                can_adjust[i] = false;
            } else if *h - delta < min_h {
                remain += min_h + delta - *h;
                *h = min_h;
                can_adjust[i] = false;
            } else {
                *h -= delta;
            }
        }
        gap = remain;
        if gap < EPSILON {
            break;
        }
    }

    let mut z = plan[start].bottom_z_mm;
    for (i, spec) in plan[start..].iter_mut().enumerate() {
        *spec = LayerSpec::from_range(spec.index, z, z + heights[i]);
        z = spec.print_z_mm;
    }
}

pub fn layer_plan(
    mesh: &TriangleMesh,
    settings: &SliceSettings,
) -> Result<Vec<LayerSpec>, SlicerError> {
    let aabb = mesh.aabb().ok_or(SlicerError::EmptyBounds)?;
    if mesh.indices.is_empty() {
        return Err(SlicerError::EmptyMesh);
    }
    let height = (aabb.max.z - aabb.min.z) as f64;
    let mut plan = generate_object_layers(height, settings);
    let z0 = aabb.min.z as f64;
    if z0.abs() > EPSILON {
        for spec in &mut plan {
            spec.bottom_z_mm += z0;
            spec.slice_z_mm += z0;
            spec.print_z_mm += z0;
        }
    }
    Ok(plan)
}

/// Contour sample heights (slice_z) for the CPU/GPU plane pass.
pub fn layer_z_values(
    mesh: &TriangleMesh,
    settings: &SliceSettings,
) -> Result<Vec<f64>, SlicerError> {
    Ok(layer_plan(mesh, settings)?
        .into_iter()
        .map(|s| s.slice_z_mm)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use elysian_config::SliceSettings;

    #[test]
    fn equal_heights_match_midplane_grid() {
        let settings = SliceSettings::default();
        let plan = generate_object_layers(20.0, &settings);
        assert_eq!(plan.len(), 100);
        assert!((plan[0].bottom_z_mm).abs() < 1e-9);
        assert!((plan[0].slice_z_mm - 0.1).abs() < 1e-9);
        assert!((plan[0].print_z_mm - 0.2).abs() < 1e-9);
        assert!((plan[0].height_mm - 0.2).abs() < 1e-9);
        let last = plan.last().unwrap();
        assert!((last.print_z_mm - 20.0).abs() < 1e-9);
        assert!((last.slice_z_mm - 19.9).abs() < 1e-9);
    }

    #[test]
    fn thicker_first_layer_is_fixed_slab() {
        let settings = SliceSettings {
            first_layer_height_mm: 0.3,
            layer_height_mm: 0.2,
            ..SliceSettings::default()
        };
        let plan = generate_object_layers(20.0, &settings);
        assert!((plan[0].height_mm - 0.3).abs() < 1e-9);
        assert!((plan[0].slice_z_mm - 0.15).abs() < 1e-9);
        assert!((plan[0].print_z_mm - 0.3).abs() < 1e-9);
        assert!((plan[1].height_mm - 0.2).abs() < 1e-9);
        assert!((plan[1].print_z_mm - 0.5).abs() < 1e-9);
        let last = plan.last().unwrap();
        // C++ keeps a slab when mid-plane `slice_z` is below the object, so
        // `print_z` can sit a fraction of a layer under the top.
        assert!(last.slice_z_mm < 20.0);
        assert!(last.print_z_mm < 20.0 + last.height_mm);
        assert!(plan.len() < 100);
    }

    #[test]
    fn raft_uses_normal_height_for_first_object_slab() {
        let settings = SliceSettings {
            first_layer_height_mm: 0.28,
            layer_height_mm: 0.2,
            raft_layers: 2,
            ..SliceSettings::default()
        };
        let plan = generate_object_layers(20.0, &settings);
        assert!((plan[0].height_mm - 0.2).abs() < 1e-9);
        assert!((plan[0].print_z_mm - 0.2).abs() < 1e-9);
        assert!((plan[1].print_z_mm - 0.4).abs() < 1e-9);
    }

    #[test]
    fn precise_z_aligns_last_five_slabs() {
        let settings = SliceSettings {
            first_layer_height_mm: 0.3,
            layer_height_mm: 0.2,
            precise_z_height: true,
            ..SliceSettings::default()
        };
        let plan = generate_object_layers(20.0, &settings);
        let last = plan.last().unwrap();
        assert!(
            (last.print_z_mm - 20.0).abs() < EPSILON,
            "print_z={}",
            last.print_z_mm
        );
        for spec in plan.iter().rev().take(5) {
            assert!(spec.height_mm >= settings.min_layer_height_mm - EPSILON);
            assert!(spec.height_mm <= settings.max_layer_height_mm + EPSILON);
        }
    }

    #[test]
    fn profile_sorts_interpolates_and_clamps_heights() {
        let profile = LayerHeightProfile::from_knots(vec![
            LayerHeightKnot {
                z_mm: 10.0,
                height_mm: 0.40,
            },
            LayerHeightKnot {
                z_mm: 0.0,
                height_mm: 0.02,
            },
        ]);
        assert!(!profile.is_empty());
        // Clamped to [0.08, 0.28]
        assert!((profile.height_at(0.0, 0.08, 0.28, 0.20) - 0.08).abs() < 1e-9);
        assert!((profile.height_at(10.0, 0.08, 0.28, 0.20) - 0.28).abs() < 1e-9);
        // Midpoint raw linear interpolation: (0.02 + 0.40) / 2 = 0.21
        assert!((profile.height_at(5.0, 0.08, 0.28, 0.20) - 0.21).abs() < 1e-9);

        let settings = SliceSettings {
            first_layer_height_mm: 0.20,
            layer_height_mm: 0.20,
            min_layer_height_mm: 0.08,
            max_layer_height_mm: 0.28,
            ..SliceSettings::default()
        };
        let plan = generate_object_layers_with_profile(10.0, &settings, &profile);
        assert!(plan.len() > 20);
        // Early layers (after fixed first layer) should be finer than upper layers.
        assert!(
            plan[1].height_mm < plan.last().unwrap().height_mm,
            "expected finer lower layers than upper layers: h1={} h_last={}",
            plan[1].height_mm,
            plan.last().unwrap().height_mm
        );
    }

    #[test]
    fn adaptive_profile_refines_sloped_geometry_more_than_vertical_cube() {
        let settings = SliceSettings {
            min_layer_height_mm: 0.08,
            max_layer_height_mm: 0.28,
            layer_height_mm: 0.20,
            ..SliceSettings::default()
        };
        let cube = TriangleMesh::cube(20.0);
        let cube_prof = LayerHeightProfile::adaptive_for_mesh(&cube, &settings, 0.0, 0.0);
        assert!(cube_prof
            .knots
            .iter()
            .all(|k| (k.height_mm - 0.28).abs() < 1e-6));

        // Build a simple sloped pyramid (45° faces -> nz = 1/sqrt(2)) where adaptive should drop below max_h.
        let pyramid = TriangleMesh {
            vertices: vec![
                glam::Vec3::new(0.0, 0.0, 0.0),
                glam::Vec3::new(20.0, 0.0, 0.0),
                glam::Vec3::new(20.0, 20.0, 0.0),
                glam::Vec3::new(0.0, 20.0, 0.0),
                glam::Vec3::new(10.0, 10.0, 10.0),
            ],
            indices: vec![
                [0, 2, 1],
                [0, 3, 2],
                [0, 1, 4],
                [1, 2, 4],
                [2, 3, 4],
                [3, 0, 4],
            ],
        };
        let pyr_prof = LayerHeightProfile::adaptive_for_mesh(&pyramid, &settings, 0.0, 0.0);
        let min_h = pyr_prof
            .knots
            .iter()
            .map(|k| k.height_mm)
            .fold(f64::INFINITY, f64::min);
        assert!(
            min_h < 0.15,
            "sloped pyramid should refine layer height below 0.15mm, got {min_h}"
        );
    }
}
