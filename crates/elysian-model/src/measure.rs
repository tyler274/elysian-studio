//! Point-to-point & vertex-snapped 3D measurement helpers.

use elysian_geom::TriangleMesh;
use glam::Vec3;

/// Result of measuring between two 3D points on the build plate / model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measurement {
    pub point_a: Vec3,
    pub point_b: Vec3,
    pub distance_mm: f32,
    pub delta: Vec3,
    /// Horizontal distance in the XY plane (`hypot(ΔX, ΔY)`).
    pub horizontal_mm: f32,
    /// Elevation angle from the XY plane in degrees (`-90..=90`).
    pub elevation_deg: f32,
}

impl Measurement {
    pub fn between(point_a: Vec3, point_b: Vec3) -> Self {
        let delta = point_b - point_a;
        let distance_mm = delta.length();
        let horizontal_mm = (delta.x * delta.x + delta.y * delta.y).sqrt();
        let elevation_deg = if distance_mm > 1e-6 {
            delta.z.atan2(horizontal_mm).to_degrees()
        } else {
            0.0
        };
        Self {
            point_a,
            point_b,
            distance_mm,
            delta,
            horizontal_mm,
            elevation_deg,
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "Dist {:.2} mm · ΔX {:.2} · ΔY {:.2} · ΔZ {:.2} mm",
            self.distance_mm, self.delta.x, self.delta.y, self.delta.z
        )
    }
}

/// Snap `point` to the nearest vertex of `mesh` if within `max_snap_mm`.
/// Returns `(snapped_point, did_snap)`.
pub fn snap_to_nearest_vertex(mesh: &TriangleMesh, point: Vec3, max_snap_mm: f32) -> (Vec3, bool) {
    let max_d2 = max_snap_mm.max(0.0) * max_snap_mm.max(0.0);
    let mut best_d2 = max_d2;
    let mut best = None;
    for &v in &mesh.vertices {
        let d2 = v.distance_squared(point);
        if d2 <= best_d2 {
            best_d2 = d2;
            best = Some(v);
        }
    }
    match best {
        Some(v) => (v, true),
        None => (point, false),
    }
}

/// Cast a ray against `mesh` and return the closest world-space intersection point,
/// snapping to a vertex of the hit triangle if within `snap_mm`.
pub fn ray_pick_point(
    mesh: &TriangleMesh,
    origin: Vec3,
    dir: Vec3,
    snap_mm: f32,
) -> Option<(Vec3, bool)> {
    let dir = dir.normalize_or_zero();
    if dir.length_squared() < 1e-12 {
        return None;
    }
    let hit_idx = mesh.pick_triangle(origin, dir)?;
    let [a, b, c] = mesh.triangle(mesh.indices[hit_idx]);
    let t = ray_triangle_t(origin, dir, a, b, c)?;
    let hit = origin + dir * t;
    let snap2 = snap_mm.max(0.0) * snap_mm.max(0.0);
    let mut best = (hit, false);
    let mut best_d2 = snap2;
    for v in [a, b, c] {
        let d2 = v.distance_squared(hit);
        if d2 <= best_d2 {
            best_d2 = d2;
            best = (v, true);
        }
    }
    Some(best)
}

fn ray_triangle_t(origin: Vec3, dir: Vec3, a: Vec3, b: Vec3, c: Vec3) -> Option<f32> {
    let e1 = b - a;
    let e2 = c - a;
    let p = dir.cross(e2);
    let det = e1.dot(p);
    if det.abs() < 1e-8 {
        return None;
    }
    let inv = 1.0 / det;
    let tvec = origin - a;
    let u = tvec.dot(p) * inv;
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = tvec.cross(e1);
    let v = dir.dot(q) * inv;
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let t = e2.dot(q) * inv;
    if t > 1e-5 {
        Some(t)
    } else {
        None
    }
}
